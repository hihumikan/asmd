use std::sync::atomic::Ordering;
use std::sync::Arc;

use crate::dsp::binaural::{BinauralProcessor, BinauralTargets};
use crate::dsp::limiter::StereoPeakLimiter;
use crate::dsp::params::{db_to_linear, SharedParams, SmoothedParam};

/// 48kHz ステレオストリームを処理し、メーター値を SharedParams へ反映するリアルタイムミキサー
pub struct RealtimeMixer {
    params: Arc<SharedParams>,
    binaural: BinauralProcessor,
    master_gain: SmoothedParam,
    limiter: StereoPeakLimiter,
    rms_smooth_l: f32,
    rms_smooth_r: f32,
}

impl RealtimeMixer {
    pub fn new(sample_rate: f32, params: Arc<SharedParams>) -> Self {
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

        Self {
            params,
            binaural: BinauralProcessor::new(sample_rate, targets),
            master_gain: SmoothedParam::new(db_to_linear(snap.master_gain_db), sample_rate, 12.0),
            limiter: StereoPeakLimiter::new(sample_rate, 80.0),
            rms_smooth_l: 0.0,
            rms_smooth_r: 0.0,
        }
    }

    /// 48kHz インターリーブステレオバッファをインプレース処理し、各種メーターをロックフリー更新する
    pub fn process_block(&mut self, stereo_interleaved: &mut [f32]) {
        if stereo_interleaved.is_empty() {
            return;
        }

        // 1. 入力ピーク計測
        let mut in_pk_l = 0.0_f32;
        let mut in_pk_r = 0.0_f32;
        for frame in stereo_interleaved.chunks_exact(2) {
            in_pk_l = in_pk_l.max(frame[0].abs());
            in_pk_r = in_pk_r.max(frame[1].abs());
        }
        self.params.input_peak_l.update_max(in_pk_l);
        self.params.input_peak_r.update_max(in_pk_r);

        // 2. ASMR バイノーラル DSP 処理
        let targets = BinauralTargets {
            gain_db: self.params.gain_db.load(),
            mute: self.params.mute.load(Ordering::Relaxed),
            swap_lr: self.params.swap_lr.load(Ordering::Relaxed),
            balance: self.params.balance.load(),
            width: self.params.width.load(),
            hpf_enabled: self.params.hpf_enabled.load(Ordering::Relaxed),
            hpf_cutoff_hz: self.params.hpf_cutoff_hz.load(),
        };
        self.binaural.process_in_place(stereo_interleaved, targets);

        // 3. マスターゲイン適用
        self.master_gain
            .set_target(db_to_linear(self.params.master_gain_db.load()));
        for frame in stereo_interleaved.chunks_exact_mut(2) {
            let mg = self.master_gain.next_value();
            frame[0] *= mg;
            frame[1] *= mg;
        }

        // 4. ゼロ遅延セーフティリミッター
        let limiter_enabled = self.params.limiter_enabled.load(Ordering::Relaxed);
        let limiter_thresh = self.params.limiter_threshold_db.load();
        let gr_db =
            self.limiter
                .process_in_place(stereo_interleaved, limiter_enabled, limiter_thresh);
        self.params.limiter_gr_db.update_max(gr_db);

        // 5. 出力ピーク & RMS メーター計測
        let mut out_pk_l = 0.0_f32;
        let mut out_pk_r = 0.0_f32;
        let mut sum_sq_l = 0.0_f32;
        let mut sum_sq_r = 0.0_f32;
        let frames = (stereo_interleaved.len() / 2).max(1) as f32;

        for frame in stereo_interleaved.chunks_exact(2) {
            let l = frame[0];
            let r = frame[1];
            out_pk_l = out_pk_l.max(l.abs());
            out_pk_r = out_pk_r.max(r.abs());
            sum_sq_l += l * l;
            sum_sq_r += r * r;
        }

        let block_rms_l = (sum_sq_l / frames).sqrt();
        let block_rms_r = (sum_sq_r / frames).sqrt();
        // 見やすいメーター応答のための軽量スムージング
        self.rms_smooth_l = 0.75 * self.rms_smooth_l + 0.25 * block_rms_l;
        self.rms_smooth_r = 0.75 * self.rms_smooth_r + 0.25 * block_rms_r;

        self.params.output_peak_l.update_max(out_pk_l);
        self.params.output_peak_r.update_max(out_pk_r);
        self.params.output_rms_l.store(self.rms_smooth_l);
        self.params.output_rms_r.store(self.rms_smooth_r);
    }
}
