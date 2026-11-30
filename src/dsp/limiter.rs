use crate::dsp::params::db_to_linear;

/// ゼロ遅延・ステレオリンク方式ピークリミッター
///
/// マイクへの接触音や吹かれなどの突発的な大音量を遅延ゼロで抑制し、
/// 左右同一のゲインリダクションを適用することでバイノーラル定位のズレを防止します。
pub struct StereoPeakLimiter {
    envelope_gain: f32,
    release_coeff: f32,
}

impl StereoPeakLimiter {
    pub fn new(sample_rate: f32, release_ms: f32) -> Self {
        let tau = (sample_rate * release_ms * 0.001).max(1.0);
        Self {
            envelope_gain: 1.0,
            release_coeff: (-1.0 / tau).exp(),
        }
    }

    /// ステレオインターリーブバッファをリミッティングし、最大ゲインリダクション量（正のdB値）を返す
    pub fn process_in_place(&mut self, buf: &mut [f32], enabled: bool, threshold_db: f32) -> f32 {
        if !enabled {
            self.envelope_gain = 1.0;
            for s in buf.iter_mut() {
                if !s.is_finite() {
                    *s = 0.0;
                } else {
                    *s = s.clamp(-1.0, 1.0);
                }
            }
            return 0.0;
        }

        let threshold = db_to_linear(threshold_db.clamp(-24.0, -0.05)).min(0.995);
        let mut min_gain = 1.0_f32;

        for frame in buf.chunks_exact_mut(2) {
            let l = if frame[0].is_finite() { frame[0] } else { 0.0 };
            let r = if frame[1].is_finite() { frame[1] } else { 0.0 };

            let stereo_peak = l.abs().max(r.abs());
            let desired_gain = if stereo_peak > threshold && stereo_peak > 1e-9 {
                threshold / stereo_peak
            } else {
                1.0
            };

            if desired_gain < self.envelope_gain {
                // アタック：遅延ゼロで即座に目標ゲインへ引き下げ（鼓膜保護）
                self.envelope_gain = desired_gain;
            } else {
                // リリース：滑らかに 1.0 へ復帰
                self.envelope_gain =
                    desired_gain + self.release_coeff * (self.envelope_gain - desired_gain);
            }

            min_gain = min_gain.min(self.envelope_gain);
            frame[0] = (l * self.envelope_gain).clamp(-1.0, 1.0);
            frame[1] = (r * self.envelope_gain).clamp(-1.0, 1.0);
        }

        if min_gain < 0.9999 {
            (-20.0 * min_gain.max(1e-6).log10()).max(0.0)
        } else {
            0.0
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_limiter_clamps_plus_12db_and_preserves_stereo_ratio() {
        let mut limiter = StereoPeakLimiter::new(48_000.0, 80.0);
        // +12dB 相当（振幅 4.0 と 2.0、左右比 2:1）の過大入力
        let mut buf = vec![4.0, -2.0, 3.5, -1.75, 4.0, -2.0];
        let gr_db = limiter.process_in_place(&mut buf, true, -1.0);
        let threshold_lin = db_to_linear(-1.0);

        assert!(gr_db > 10.0, "十分なゲインリダクションが発生すること: {gr_db} dB");
        for frame in buf.chunks_exact(2) {
            assert!(frame[0].abs() <= threshold_lin + 1e-5);
            assert!(frame[1].abs() <= threshold_lin + 1e-5);
            // 左右の振幅比 2:1（バイノーラル定位）が完全に保たれていること
            let ratio = frame[0].abs() / frame[1].abs();
            assert!((ratio - 2.0).abs() < 1e-4, "ステレオ比が崩れています: {ratio}");
        }
    }
}
