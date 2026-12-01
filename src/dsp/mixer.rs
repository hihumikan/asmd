use std::sync::atomic::Ordering;
use std::sync::Arc;

use crate::audio::sfx::SfxMixerConsumer;
use crate::audio::voice::{VoiceMixerConsumer, VoiceNoiseGate};
use crate::dsp::binaural::{BinauralProcessor, BinauralTargets, SpatialPos};
use crate::dsp::hrtf::PhysicalHrtfRenderer;
use crate::dsp::limiter::StereoPeakLimiter;
use crate::dsp::params::{db_to_linear, SharedParams, SmoothedParam};

/// 48kHz マルチトラック（メインマイク[生2chステレオ or 単一マイク3D HRTF] + 3D Voice + 3D Ambience + 3D SFX）を処理し、
/// 各種メーター・実効角度をロックフリー更新するリアルタイムミキサー
pub struct RealtimeMixer {
    params: Arc<SharedParams>,
    binaural: BinauralProcessor,
    main_hrtf: PhysicalHrtfRenderer,
    main_spatial_mix: SmoothedParam,

    // 第2 トーク用ボイスマイクトラック (3D HRTF)
    voice_cons: Option<VoiceMixerConsumer>,
    voice_gate: VoiceNoiseGate,
    voice_hrtf: PhysicalHrtfRenderer,

    // 環境音 (Ambience) & 効果音 (SFX) 3D トラック
    sfx_cons: Option<SfxMixerConsumer>,
    ambience_hrtf: PhysicalHrtfRenderer,
    sfx_hrtf: PhysicalHrtfRenderer,

    // コールバック内ヒープ再確保を防ぐ事前確保ワークバッファ
    mono_scratch: Vec<f32>,
    spatial_stereo_scratch: Vec<f32>,

    // マスター出力 & ゼロ遅延リミッター
    master_gain: SmoothedParam,
    limiter: StereoPeakLimiter,
    rms_smooth_l: f32,
    rms_smooth_r: f32,
}

impl RealtimeMixer {
    pub fn new_with_aux(
        sample_rate: f32,
        params: Arc<SharedParams>,
        voice_cons: Option<VoiceMixerConsumer>,
        sfx_cons: Option<SfxMixerConsumer>,
    ) -> Self {
        let snap = params.snapshot_params();
        let targets = BinauralTargets {
            gain_db: snap.gain_db,
            mute: snap.mute,
            swap_lr: snap.swap_lr,
            balance: snap.balance,
            width: snap.width,
            hpf_enabled: snap.hpf_enabled,
            hpf_cutoff_hz: snap.hpf_cutoff_hz,
        };

        let main_pos = SpatialPos {
            azimuth_deg: snap.main_azimuth_deg,
            elevation_deg: snap.main_elevation_deg,
            distance_m: snap.main_distance_m,
        };
        let voice_pos = SpatialPos {
            azimuth_deg: snap.voice_azimuth_deg,
            elevation_deg: snap.voice_elevation_deg,
            distance_m: snap.voice_distance_m,
        };
        let amb_pos = SpatialPos {
            azimuth_deg: snap.ambience_azimuth_deg,
            elevation_deg: snap.ambience_elevation_deg,
            distance_m: snap.ambience_distance_m,
        };
        let sfx_pos = SpatialPos {
            azimuth_deg: snap.sfx_azimuth_deg,
            elevation_deg: snap.sfx_elevation_deg,
            distance_m: snap.sfx_distance_m,
        };

        let init_spatial_mix = if snap.main_spatial_enabled { 1.0 } else { 0.0 };

        Self {
            params,
            binaural: BinauralProcessor::new(sample_rate, targets),
            main_hrtf: PhysicalHrtfRenderer::new(sample_rate, main_pos),
            main_spatial_mix: SmoothedParam::new(init_spatial_mix, sample_rate, 15.0),
            voice_cons,
            voice_gate: VoiceNoiseGate::new(sample_rate),
            voice_hrtf: PhysicalHrtfRenderer::new(sample_rate, voice_pos),
            sfx_cons,
            ambience_hrtf: PhysicalHrtfRenderer::new(sample_rate, amb_pos),
            sfx_hrtf: PhysicalHrtfRenderer::new(sample_rate, sfx_pos),
            mono_scratch: vec![0.0_f32; 4096],
            spatial_stereo_scratch: vec![0.0_f32; 4096 * 2],
            master_gain: SmoothedParam::new(db_to_linear(snap.master_gain_db), sample_rate, 12.0),
            limiter: StereoPeakLimiter::new(sample_rate, 80.0),
            rms_smooth_l: 0.0,
            rms_smooth_r: 0.0,
        }
    }

    #[allow(dead_code)]
    pub fn new(sample_rate: f32, params: Arc<SharedParams>) -> Self {
        Self::new_with_aux(sample_rate, params, None, None)
    }

    /// 48kHz インターリーブステレオバッファをインプレース処理し、全トラックを 3D 合成する
    pub fn process_block(&mut self, stereo_interleaved: &mut [f32]) {
        let frames = stereo_interleaved.len() / 2;
        if frames == 0 {
            return;
        }
        if self.mono_scratch.len() < frames {
            self.mono_scratch.resize(frames, 0.0);
        }
        if self.spatial_stereo_scratch.len() < frames * 2 {
            self.spatial_stereo_scratch.resize(frames * 2, 0.0);
        }

        // 1. メイン ASMR 入力ピーク計測
        let mut in_pk_l = 0.0_f32;
        let mut in_pk_r = 0.0_f32;
        for frame in stereo_interleaved.chunks_exact(2) {
            in_pk_l = in_pk_l.max(frame[0].abs());
            in_pk_r = in_pk_r.max(frame[1].abs());
        }
        self.params.input_peak_l.update_max(in_pk_l);
        self.params.input_peak_r.update_max(in_pk_r);

        // 2. メインマイク処理（生2chステレオ処理 ＋ 単一マイク 3D HRTF モード用モノラル抽出）
        let targets = BinauralTargets {
            gain_db: self.params.gain_db.load(),
            mute: self.params.mute.load(Ordering::Relaxed),
            swap_lr: self.params.swap_lr.load(Ordering::Relaxed),
            balance: self.params.balance.load(),
            width: self.params.width.load(),
            hpf_enabled: self.params.hpf_enabled.load(Ordering::Relaxed),
            hpf_cutoff_hz: self.params.hpf_cutoff_hz.load(),
        };
        let main_spatial_on = self.params.main_spatial_enabled.load(Ordering::Relaxed);
        let mono_src_sel = self.params.main_mono_source.load(Ordering::Relaxed);
        self.main_spatial_mix
            .set_target(if main_spatial_on { 1.0 } else { 0.0 });

        let need_main_hrtf = main_spatial_on
            || self.main_spatial_mix.current() > 1e-4
            || self.params.main_orbit_speed.load().abs() > 0.05;

        if need_main_hrtf {
            self.binaural.process_with_mono_tap(
                stereo_interleaved,
                targets,
                mono_src_sel,
                Some(&mut self.mono_scratch[..frames]),
            );

            let main_pos = SpatialPos {
                azimuth_deg: self.params.main_azimuth_deg.load(),
                elevation_deg: self.params.main_elevation_deg.load(),
                distance_m: self.params.main_distance_m.load(),
            };
            let main_orbit = self.params.main_orbit_speed.load();
            let sp_out = &mut self.spatial_stereo_scratch[..frames * 2];
            sp_out.fill(0.0);

            self.main_hrtf.process_mono_add_with_orbit(
                &self.mono_scratch[..frames],
                sp_out,
                main_pos,
                main_orbit,
                1.0,
            );
            self.params
                .main_effective_az
                .store(self.main_hrtf.effective_azimuth_deg());

            // 生2chステレオ波形と単一マイク3D HRTF波形を滑らかにクロスフェード合成
            for i in 0..frames {
                let mix = self.main_spatial_mix.next_value();
                let dry_l = stereo_interleaved[i * 2];
                let dry_r = stereo_interleaved[i * 2 + 1];
                stereo_interleaved[i * 2] = dry_l * (1.0 - mix) + sp_out[i * 2] * mix;
                stereo_interleaved[i * 2 + 1] = dry_r * (1.0 - mix) + sp_out[i * 2 + 1] * mix;
            }
        } else {
            self.binaural
                .process_with_mono_tap(stereo_interleaved, targets, mono_src_sel, None);
        }

        // 3. 第2 トーク用ボイスマイク (ノイズゲート + 3D HRTF 定位ミックス)
        let voice_connected = self.params.voice_connected.load(Ordering::Relaxed);
        let voice_pos = SpatialPos {
            azimuth_deg: self.params.voice_azimuth_deg.load(),
            elevation_deg: self.params.voice_elevation_deg.load(),
            distance_m: self.params.voice_distance_m.load(),
        };
        let voice_orbit = self.params.voice_orbit_speed.load();

        if let Some(vc) = &mut self.voice_cons {
            let mono = &mut self.mono_scratch[..frames];
            vc.pull_mono_samples(mono, voice_connected);

            if voice_connected {
                let gate_on = self.params.voice_gate_enabled.load(Ordering::Relaxed);
                let gate_th = self.params.voice_gate_threshold_db.load();
                let (v_pk, gate_open) = self.voice_gate.process_in_place(mono, gate_on, gate_th);
                self.params.voice_peak.update_max(v_pk);
                self.params.voice_gate_open.store(gate_open, Ordering::Relaxed);

                let v_mute = self.params.voice_mute.load(Ordering::Relaxed);
                let v_gain = if v_mute {
                    0.0
                } else {
                    db_to_linear(self.params.voice_gain_db.load())
                };
                self.voice_hrtf.process_mono_add_with_orbit(
                    mono,
                    stereo_interleaved,
                    voice_pos,
                    voice_orbit,
                    v_gain,
                );
                self.params
                    .voice_effective_az
                    .store(self.voice_hrtf.effective_azimuth_deg());
            } else if voice_orbit.abs() > 0.05 {
                mono.fill(0.0);
                self.voice_hrtf.process_mono_add_with_orbit(
                    mono,
                    stereo_interleaved,
                    voice_pos,
                    voice_orbit,
                    0.0,
                );
                self.params
                    .voice_effective_az
                    .store(self.voice_hrtf.effective_azimuth_deg());
            }
        }

        // 4. 環境音 (Ambience) & 効果音 (SFX) 3D HRTF ミックス
        if let Some(sc) = &mut self.sfx_cons {
            sc.poll_commands();

            // 4-A: Ambience ループスロット
            {
                let mono = &mut self.mono_scratch[..frames];
                let (amb_playing, amb_pk) = sc.render_ambience(mono);
                self.params
                    .ambience_playing
                    .store(amb_playing, Ordering::Relaxed);
                self.params.ambience_peak.update_max(amb_pk);

                let amb_pos = SpatialPos {
                    azimuth_deg: self.params.ambience_azimuth_deg.load(),
                    elevation_deg: self.params.ambience_elevation_deg.load(),
                    distance_m: self.params.ambience_distance_m.load(),
                };
                let amb_orbit = self.params.ambience_orbit_speed.load();

                if amb_playing || amb_orbit.abs() > 0.05 {
                    let amb_mute = self.params.ambience_mute.load(Ordering::Relaxed);
                    let amb_gain = if amb_mute || !amb_playing {
                        0.0
                    } else {
                        db_to_linear(self.params.ambience_gain_db.load())
                    };
                    self.ambience_hrtf.process_mono_add_with_orbit(
                        mono,
                        stereo_interleaved,
                        amb_pos,
                        amb_orbit,
                        amb_gain,
                    );
                    self.params
                        .ambience_effective_az
                        .store(self.ambience_hrtf.effective_azimuth_deg());
                }
            }

            // 4-B: SFX ワンショット／ループスロット
            {
                let mono = &mut self.mono_scratch[..frames];
                let sfx_loop = self.params.sfx_loop.load(Ordering::Relaxed);
                let (sfx_playing, sfx_pk) = sc.render_sfx(mono, sfx_loop);
                self.params
                    .sfx_playing
                    .store(sfx_playing, Ordering::Relaxed);
                self.params.sfx_peak.update_max(sfx_pk);

                let sfx_pos = SpatialPos {
                    azimuth_deg: self.params.sfx_azimuth_deg.load(),
                    elevation_deg: self.params.sfx_elevation_deg.load(),
                    distance_m: self.params.sfx_distance_m.load(),
                };
                let sfx_orbit = self.params.sfx_orbit_speed.load();

                if sfx_playing || sfx_orbit.abs() > 0.05 {
                    let sfx_mute = self.params.sfx_mute.load(Ordering::Relaxed);
                    let sfx_gain = if sfx_mute || !sfx_playing {
                        0.0
                    } else {
                        db_to_linear(self.params.sfx_gain_db.load())
                    };
                    self.sfx_hrtf.process_mono_add_with_orbit(
                        mono,
                        stereo_interleaved,
                        sfx_pos,
                        sfx_orbit,
                        sfx_gain,
                    );
                    self.params
                        .sfx_effective_az
                        .store(self.sfx_hrtf.effective_azimuth_deg());
                }
            }
        }

        // 5. マスターゲイン適用
        self.master_gain
            .set_target(db_to_linear(self.params.master_gain_db.load()));
        for frame in stereo_interleaved.chunks_exact_mut(2) {
            let mg = self.master_gain.next_value();
            frame[0] *= mg;
            frame[1] *= mg;
        }

        // 6. ゼロ遅延セーフティリミッター（全トラック合算後の過大ピークから鼓膜を保護）
        let limiter_enabled = self.params.limiter_enabled.load(Ordering::Relaxed);
        let limiter_thresh = self.params.limiter_threshold_db.load();
        let gr_db =
            self.limiter
                .process_in_place(stereo_interleaved, limiter_enabled, limiter_thresh);
        self.params.limiter_gr_db.update_max(gr_db);

        // 7. 最終出力ピーク & RMS メーター計測
        let mut out_pk_l = 0.0_f32;
        let mut out_pk_r = 0.0_f32;
        let mut sum_sq_l = 0.0_f32;
        let mut sum_sq_r = 0.0_f32;
        let frames_f = (frames.max(1)) as f32;

        for frame in stereo_interleaved.chunks_exact(2) {
            let l = frame[0];
            let r = frame[1];
            out_pk_l = out_pk_l.max(l.abs());
            out_pk_r = out_pk_r.max(r.abs());
            sum_sq_l += l * l;
            sum_sq_r += r * r;
        }

        let block_rms_l = (sum_sq_l / frames_f).sqrt();
        let block_rms_r = (sum_sq_r / frames_f).sqrt();
        self.rms_smooth_l = 0.75 * self.rms_smooth_l + 0.25 * block_rms_l;
        self.rms_smooth_r = 0.75 * self.rms_smooth_r + 0.25 * block_rms_r;

        self.params.output_peak_l.update_max(out_pk_l);
        self.params.output_peak_r.update_max(out_pk_r);
        self.params.output_rms_l.store(self.rms_smooth_l);
        self.params.output_rms_r.store(self.rms_smooth_r);
    }
}
