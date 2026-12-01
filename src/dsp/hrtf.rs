use std::f32::consts::PI;

use crate::dsp::binaural::{SpatialPos, Spatializer};
use crate::dsp::params::SmoothedParam;

/// 平均的な人間の頭部半径（メートル：8.75 cm）
const HEAD_RADIUS_M: f32 = 0.0875;
/// 室温空気中の音速（m/s）
const SPEED_OF_SOUND_MPS: f32 = 343.0;
/// 音量基準距離（m：この距離で正面ゲインが約 1.0 になる）
const REF_DISTANCE_M: f32 = 0.85;
/// 分数サンプル遅延リングバッファ長（2のべき乗：48kHz時 約2.66ms、最大ITD 0.66ms を十分収容）
const DELAY_LINE_LEN: usize = 128;
const DELAY_LINE_MASK: usize = DELAY_LINE_LEN - 1;
/// Catmull-Rom 3次補間のための最小基準遅延サンプル数
const BASE_DELAY_SAMPLES: f32 = 3.0;

/// 角度を `(-180.0, 180.0]` 度の範囲へ正規化する
#[inline]
pub fn normalize_azimuth_deg(deg: f32) -> f32 {
    if !deg.is_finite() {
        return 0.0;
    }
    let mut a = (deg + 180.0).rem_euclid(360.0) - 180.0;
    if a <= -180.0 {
        a += 360.0;
    }
    a
}

/// 1ブロックあたりの音響ターゲット値
#[derive(Debug, Clone, Copy)]
struct AcousticTargets {
    delay_l_samples: f32,
    delay_r_samples: f32,
    gain_l: f32,
    gain_r: f32,
    lpf_alpha_l: f32,
    lpf_alpha_r: f32,
    proximity_boost: f32,
}

/// 外部 HRIR データ不要・ゼロアロケーションで動作する物理モデル型 3D HRTF バイノーラルレンダラ
///
/// - **ITD (両耳間時間差)**: Woodworth-Schlosberg 球面回折公式 + 4点 Catmull-Rom 分数サンプル遅延補間
/// - **ILD & Near-field 近接効果**: 左右耳への実ユークリッド距離と頭部遮蔽による耳元 15cm のリアルな近接定位
/// - **頭部シャドウイング & 前後ピンナキュー**: 角度・前後・仰角連動ワンポールフィルタ（高速移動時も完全安定）
/// - **Orbit LFO**: 指定角速度（度/秒）での滑らかな自動周回機能
pub struct PhysicalHrtfRenderer {
    sample_rate: f32,
    pos: SpatialPos,
    orbit_phase_deg: f32,
    last_effective_azimuth_deg: f32,

    // 分数サンプル遅延リングバッファ
    delay_buf: [f32; DELAY_LINE_LEN],
    write_idx: usize,

    // クリックノイズ・ドップラー歪み防止スムーザー
    smooth_delay_l: SmoothedParam,
    smooth_delay_r: SmoothedParam,
    smooth_gain_l: SmoothedParam,
    smooth_gain_r: SmoothedParam,
    smooth_alpha_l: SmoothedParam,
    smooth_alpha_r: SmoothedParam,
    smooth_prox: SmoothedParam,

    // フィルタ状態変数
    shadow_state_l: f32,
    shadow_state_r: f32,
    prox_low_state: f32,
    prox_lpf_alpha: f32,
}

impl PhysicalHrtfRenderer {
    pub fn new(sample_rate: f32, initial_pos: SpatialPos) -> Self {
        let sr = sample_rate.max(8_000.0);
        let init_targets = Self::compute_targets(sr, initial_pos);
        let smooth_ms = 18.0;
        let prox_alpha = Self::cutoff_to_alpha(sr, 240.0);

        Self {
            sample_rate: sr,
            pos: initial_pos,
            orbit_phase_deg: 0.0,
            last_effective_azimuth_deg: normalize_azimuth_deg(initial_pos.azimuth_deg),
            delay_buf: [0.0; DELAY_LINE_LEN],
            write_idx: 0,
            smooth_delay_l: SmoothedParam::new(init_targets.delay_l_samples, sr, smooth_ms),
            smooth_delay_r: SmoothedParam::new(init_targets.delay_r_samples, sr, smooth_ms),
            smooth_gain_l: SmoothedParam::new(init_targets.gain_l, sr, smooth_ms),
            smooth_gain_r: SmoothedParam::new(init_targets.gain_r, sr, smooth_ms),
            smooth_alpha_l: SmoothedParam::new(init_targets.lpf_alpha_l, sr, smooth_ms),
            smooth_alpha_r: SmoothedParam::new(init_targets.lpf_alpha_r, sr, smooth_ms),
            smooth_prox: SmoothedParam::new(init_targets.proximity_boost, sr, smooth_ms),
            shadow_state_l: 0.0,
            shadow_state_r: 0.0,
            prox_low_state: 0.0,
            prox_lpf_alpha: prox_alpha,
        }
    }

    /// 直近ブロックにおける実効水平角（Orbit 回転込み、-180〜+180度）を返す
    #[inline]
    pub fn effective_azimuth_deg(&self) -> f32 {
        self.last_effective_azimuth_deg
    }

    #[inline]
    fn cutoff_to_alpha(sample_rate: f32, cutoff_hz: f32) -> f32 {
        let fc = cutoff_hz.clamp(200.0, sample_rate * 0.46);
        1.0 - (-2.0 * PI * fc / sample_rate).exp()
    }

    fn compute_targets(sample_rate: f32, pos: SpatialPos) -> AcousticTargets {
        let az_deg = normalize_azimuth_deg(pos.azimuth_deg);
        let el_deg = pos.elevation_deg.clamp(-90.0, 90.0);
        let dist_m = pos.distance_m.clamp(0.15, 10.0);

        let az = az_deg.to_radians();
        let el = el_deg.to_radians();

        let cos_el = el.cos();
        let sin_el = el.sin();
        let sin_az = az.sin();
        let cos_az = az.cos();

        // 頭部中心を原点とした音源の 3D 座標 (+X: 右耳方向, +Y: 正面, +Z: 頭頂方向)
        let src_x = dist_m * sin_az * cos_el;
        let src_y = dist_m * cos_az * cos_el;
        let src_z = dist_m * sin_el;

        // 左右の耳座標 (-a, 0, 0) / (+a, 0, 0) までのユークリッド距離
        let dx_l = src_x + HEAD_RADIUS_M;
        let dx_r = src_x - HEAD_RADIUS_M;
        let dist_l = (dx_l * dx_l + src_y * src_y + src_z * src_z)
            .sqrt()
            .max(0.045);
        let dist_r = (dx_r * dx_r + src_y * src_y + src_z * src_z)
            .sqrt()
            .max(0.045);

        // 1. Woodworth-Schlosberg 球面回折モデルによる ITD（両耳間時間差）
        let lateral_sin = (sin_az * cos_el).clamp(-1.0, 1.0);
        let lateral_angle = lateral_sin.asin();
        let abs_lat = lateral_angle.abs();
        let itd_sec = (HEAD_RADIUS_M / SPEED_OF_SOUND_MPS) * (abs_lat + abs_lat.sin());
        let max_extra = (DELAY_LINE_LEN as f32) - BASE_DELAY_SAMPLES - 4.0;
        let extra_samples = (itd_sec * sample_rate).clamp(0.0, max_extra);

        let (delay_l_samples, delay_r_samples) = if lateral_angle >= 0.0 {
            // 右側にある音源：右耳に先に到達し、左耳が遅れる
            (BASE_DELAY_SAMPLES + extra_samples, BASE_DELAY_SAMPLES)
        } else {
            // 左側にある音源：左耳に先に到達し、右耳が遅れる
            (BASE_DELAY_SAMPLES, BASE_DELAY_SAMPLES + extra_samples)
        };

        // 2. 距離減衰 & 耳元近接 ILD (Near-field Acoustic Shadow)
        let base_att_l = (REF_DISTANCE_M / dist_l).powf(0.72).min(2.4);
        let base_att_r = (REF_DISTANCE_M / dist_r).powf(0.72).min(2.4);

        // 耳への入射方向 (-1.0 = 真裏の影側, +1.0 = 耳の正面)
        let facing_r = lateral_sin;
        let facing_l = -lateral_sin;

        // 耳元 0.5m 以内では頭部の物理的遮蔽により反対側耳との音量差（近接ILD）が大きく広がる
        let near_factor = ((0.55 - dist_m) / 0.40).clamp(0.0, 1.0);
        let contra_r = (-facing_r).max(0.0);
        let contra_l = (-facing_l).max(0.0);

        let shadow_amp_l = (0.76 + 0.24 * facing_l) * (1.0 - 0.58 * near_factor * contra_l);
        let shadow_amp_r = (0.76 + 0.24 * facing_r) * (1.0 - 0.58 * near_factor * contra_r);

        let gain_l = (base_att_l * shadow_amp_l).clamp(0.0, 3.0);
        let gain_r = (base_att_r * shadow_amp_r).clamp(0.0, 3.0);

        // 3. 頭部シャドウイング LPF & 前後・仰角ピンナ（耳介）フィルタリング
        let backness = (-cos_az * cos_el).max(0.0); // 真後ろで 1.0
        let elevation_tint = 1.0 + 0.12 * sin_el; // 上方はわずかに明るく、下方は落ち着く

        let ear_cutoff = |facing: f32| -> f32 {
            // 音源側の耳は最大 19kHz までフル帯域通過、影側の耳は角度に応じて 1.5kHz まで滑らかに減衰
            let norm = (facing + 1.0) * 0.5; // 0.0 (反対側) 〜 1.0 (耳側)
            let head_fc = 1_500.0 * (19_000.0_f32 / 1_500.0).powf(norm.powf(0.75));
            // 背後にある場合は耳介の遮蔽により高域がロールオフ（前後識別の重要手がかり）
            let pinna_factor = (1.0 - 0.58 * backness) * elevation_tint;
            (head_fc * pinna_factor).clamp(900.0, 20_000.0)
        };

        let lpf_alpha_l = Self::cutoff_to_alpha(sample_rate, ear_cutoff(facing_l));
        let lpf_alpha_r = Self::cutoff_to_alpha(sample_rate, ear_cutoff(facing_r));

        // 4. 耳元ささやき近接ローシェルフ（0.4m 以内で低域の温かみを付加）
        let proximity_boost = near_factor * 0.55;

        AcousticTargets {
            delay_l_samples,
            delay_r_samples,
            gain_l,
            gain_r,
            lpf_alpha_l,
            lpf_alpha_r,
            proximity_boost,
        }
    }

    /// Orbit 自動周回位相を進めつつ、モノラル入力を 3D バイノーラル化して既存のインターリーブステレオバッファへ加算ミックスする
    pub fn process_mono_add_with_orbit(
        &mut self,
        mono: &[f32],
        out_interleaved: &mut [f32],
        base_pos: SpatialPos,
        orbit_deg_per_sec: f32,
        track_gain_lin: f32,
    ) {
        let frames = mono.len().min(out_interleaved.len() / 2);
        if frames == 0 {
            return;
        }

        let effective_az = if orbit_deg_per_sec.abs() > 0.05 {
            let delta_deg = orbit_deg_per_sec * (frames as f32 / self.sample_rate);
            self.orbit_phase_deg = normalize_azimuth_deg(self.orbit_phase_deg + delta_deg);
            normalize_azimuth_deg(base_pos.azimuth_deg + self.orbit_phase_deg)
        } else {
            self.orbit_phase_deg = 0.0;
            normalize_azimuth_deg(base_pos.azimuth_deg)
        };

        self.last_effective_azimuth_deg = effective_az;
        let effective_pos = SpatialPos {
            azimuth_deg: effective_az,
            elevation_deg: base_pos.elevation_deg,
            distance_m: base_pos.distance_m,
        };
        self.pos = effective_pos;

        let targets = Self::compute_targets(self.sample_rate, effective_pos);
        self.smooth_delay_l.set_target(targets.delay_l_samples);
        self.smooth_delay_r.set_target(targets.delay_r_samples);
        self.smooth_gain_l
            .set_target(targets.gain_l * track_gain_lin);
        self.smooth_gain_r
            .set_target(targets.gain_r * track_gain_lin);
        self.smooth_alpha_l.set_target(targets.lpf_alpha_l);
        self.smooth_alpha_r.set_target(targets.lpf_alpha_r);
        self.smooth_prox.set_target(targets.proximity_boost);

        for i in 0..frames {
            let x = if mono[i].is_finite() { mono[i] } else { 0.0 };

            // 近接ローシェルフ強調（耳元での温かい息遣い再現）
            self.prox_low_state += self.prox_lpf_alpha * (x - self.prox_low_state);
            let prox_amt = self.smooth_prox.next_value();
            let shaped_in = x + self.prox_low_state * prox_amt;

            // 遅延ラインへ書き込み
            self.delay_buf[self.write_idx] = shaped_in;

            // 左右の分数サンプル遅延読み出し（Catmull-Rom 3次補間）
            let dl = self.smooth_delay_l.next_value();
            let dr = self.smooth_delay_r.next_value();
            let delayed_l = self.read_fractional_delay(dl);
            let delayed_r = self.read_fractional_delay(dr);

            // 頭部シャドウイング & ピンナ 1次ローパスフィルタ
            let al = self.smooth_alpha_l.next_value();
            let ar = self.smooth_alpha_r.next_value();
            self.shadow_state_l += al * (delayed_l - self.shadow_state_l);
            self.shadow_state_r += ar * (delayed_r - self.shadow_state_r);

            if !self.shadow_state_l.is_finite() || !self.shadow_state_r.is_finite() {
                self.shadow_state_l = 0.0;
                self.shadow_state_r = 0.0;
                self.prox_low_state = 0.0;
            }

            let gl = self.smooth_gain_l.next_value();
            let gr = self.smooth_gain_r.next_value();

            out_interleaved[i * 2] += self.shadow_state_l * gl;
            out_interleaved[i * 2 + 1] += self.shadow_state_r * gr;

            self.write_idx = (self.write_idx + 1) & DELAY_LINE_MASK;
        }
    }

    #[inline]
    fn read_fractional_delay(&self, delay_samples: f32) -> f32 {
        let clamped = delay_samples.clamp(1.0, (DELAY_LINE_LEN - 3) as f32);
        let int_part = clamped.floor() as usize;
        let frac = clamped - (int_part as f32);

        // write_idx が最新サンプル (t = 0)
        // p1 が int_part サンプル前、p2 が int_part + 1 サンプル前
        let idx0 = (self.write_idx + DELAY_LINE_LEN - (int_part - 1)) & DELAY_LINE_MASK;
        let idx1 = (self.write_idx + DELAY_LINE_LEN - int_part) & DELAY_LINE_MASK;
        let idx2 = (self.write_idx + DELAY_LINE_LEN - (int_part + 1)) & DELAY_LINE_MASK;
        let idx3 = (self.write_idx + DELAY_LINE_LEN - (int_part + 2)) & DELAY_LINE_MASK;

        let y0 = self.delay_buf[idx0];
        let y1 = self.delay_buf[idx1];
        let y2 = self.delay_buf[idx2];
        let y3 = self.delay_buf[idx3];

        let a0 = -0.5 * y0 + 1.5 * y1 - 1.5 * y2 + 0.5 * y3;
        let a1 = y0 - 2.5 * y1 + 2.0 * y2 - 0.5 * y3;
        let a2 = -0.5 * y0 + 0.5 * y2;
        let a3 = y1;

        ((a0 * frac + a1) * frac + a2) * frac + a3
    }
}

impl Spatializer for PhysicalHrtfRenderer {
    fn set_position(&mut self, pos: SpatialPos) {
        self.pos = pos;
    }

    fn process_mono_to_stereo(&mut self, mono: &[f32], out_interleaved: &mut [f32]) {
        let frames = mono.len().min(out_interleaved.len() / 2);
        out_interleaved[..frames * 2].fill(0.0);
        self.process_mono_add_with_orbit(mono, out_interleaved, self.pos, 0.0, 1.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_right_ear_near_field_produces_strong_ild_and_leading_right_itd() {
        let pos_right_near = SpatialPos {
            azimuth_deg: 90.0,
            elevation_deg: 0.0,
            distance_m: 0.18,
        };
        let mut hrtf = PhysicalHrtfRenderer::new(48_000.0, pos_right_near);

        // インパルス＋バースト信号を入力して到達タイミングとエネルギー差を検証
        let mut mono = vec![0.0_f32; 480];
        for (i, s) in mono.iter_mut().enumerate().take(200).skip(10) {
            *s = ((i as f32) * 0.25).sin() * 0.5;
        }

        let mut stereo = vec![0.0_f32; 480 * 2];
        hrtf.process_mono_to_stereo(&mono, &mut stereo);

        let mut energy_l = 0.0_f32;
        let mut energy_r = 0.0_f32;
        let mut first_onset_l = None;
        let mut first_onset_r = None;

        for (frame_idx, f) in stereo.chunks_exact(2).enumerate() {
            energy_l += f[0] * f[0];
            energy_r += f[1] * f[1];
            if first_onset_l.is_none() && f[0].abs() > 0.01 {
                first_onset_l = Some(frame_idx);
            }
            if first_onset_r.is_none() && f[1].abs() > 0.01 {
                first_onset_r = Some(frame_idx);
            }
        }

        assert!(
            energy_r > energy_l * 8.0,
            "右耳近接時は右チャンネルのエネルギーが左より十分大きいこと (L={energy_l}, R={energy_r})"
        );
        assert!(
            first_onset_r.unwrap() < first_onset_l.unwrap(),
            "右側音源では右耳への到達サンプルが左耳より早いこと (onset_r={:?}, onset_l={:?})",
            first_onset_r,
            first_onset_l
        );
    }

    #[test]
    fn test_front_vs_back_pinna_high_frequency_cue() {
        // 8kHz 高域正弦波で正面(0°)と真後ろ(180°)の出力エネルギーを比較し、背後でピンナ減衰が効くことを確認
        let sr = 48_000.0;
        let mut mono = Vec::with_capacity(960);
        for n in 0..960 {
            mono.push((2.0 * PI * 8_000.0 * (n as f32) / sr).sin() * 0.5);
        }

        let mut front = PhysicalHrtfRenderer::new(
            sr,
            SpatialPos {
                azimuth_deg: 0.0,
                elevation_deg: 0.0,
                distance_m: 1.0,
            },
        );
        let mut back = PhysicalHrtfRenderer::new(
            sr,
            SpatialPos {
                azimuth_deg: 180.0,
                elevation_deg: 0.0,
                distance_m: 1.0,
            },
        );

        let mut out_front = vec![0.0_f32; 960 * 2];
        let mut out_back = vec![0.0_f32; 960 * 2];
        front.process_mono_to_stereo(&mono, &mut out_front);
        back.process_mono_to_stereo(&mono, &mut out_back);

        let rms_front: f32 = out_front.iter().skip(200).map(|v| v * v).sum();
        let rms_back: f32 = out_back.iter().skip(200).map(|v| v * v).sum();

        assert!(
            rms_front > rms_back * 1.5,
            "8kHz 高域では正面の方が真後ろより明瞭（エネルギー大）であること (front={rms_front}, back={rms_back})"
        );
    }

    #[test]
    fn test_orbit_lfo_advances_angle_smoothly() {
        let mut hrtf = PhysicalHrtfRenderer::new(48_000.0, SpatialPos::default());
        let mono = vec![0.2_f32; 24_000]; // 0.5秒分
        let mut stereo = vec![0.0_f32; 24_000 * 2];

        // 90 deg/s で 0.5秒進めると実効角度が +45° になること
        hrtf.process_mono_add_with_orbit(&mono, &mut stereo, SpatialPos::default(), 90.0, 1.0);
        assert!(
            (hrtf.effective_azimuth_deg() - 45.0).abs() < 0.5,
            "expected ~45 deg, got {}",
            hrtf.effective_azimuth_deg()
        );
    }
}
