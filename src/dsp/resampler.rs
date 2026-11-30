use std::f32::consts::PI;

/// ダウンサンプリング時の折り返し雑音を防ぐ 2次バターワース・ローパスフィルタ
#[derive(Debug, Clone)]
struct BiquadLpf {
    b0: f32,
    b1: f32,
    b2: f32,
    a1: f32,
    a2: f32,
    z1_l: f32,
    z2_l: f32,
    z1_r: f32,
    z2_r: f32,
}

impl BiquadLpf {
    fn new(sample_rate: f32, cutoff_hz: f32) -> Self {
        let fc = (cutoff_hz / sample_rate).clamp(0.001, 0.49);
        let k = (PI * fc).tan();
        let k2 = k * k;
        let sqrt2 = std::f32::consts::SQRT_2;
        let norm = 1.0 / (1.0 + sqrt2 * k + k2);
        let b0 = k2 * norm;
        let b1 = 2.0 * b0;
        let b2 = b0;
        let a1 = 2.0 * (k2 - 1.0) * norm;
        let a2 = (1.0 - sqrt2 * k + k2) * norm;

        Self {
            b0,
            b1,
            b2,
            a1,
            a2,
            z1_l: 0.0,
            z2_l: 0.0,
            z1_r: 0.0,
            z2_r: 0.0,
        }
    }

    #[inline]
    fn process_stereo(&mut self, l: f32, r: f32) -> (f32, f32) {
        let out_l = self.b0 * l + self.z1_l;
        self.z1_l = self.b1 * l - self.a1 * out_l + self.z2_l;
        self.z2_l = self.b2 * l - self.a2 * out_l;

        let out_r = self.b0 * r + self.z1_r;
        self.z1_r = self.b1 * r - self.a1 * out_r + self.z2_r;
        self.z2_r = self.b2 * r - self.a2 * out_r;

        (out_l, out_r)
    }
}

/// 極低遅延・ゼロアロケーションのステレオストリーミングリサンプラ
///
/// - 入力が 48kHz の場合は完全パススルー（遅延 0 サンプル）
/// - 44.1kHz / 96kHz 等の場合は 4点 Catmull-Rom 3次エルミート補間（遅延 2 サンプル = 約0.04ms）で 48kHz へ変換
pub struct StereoResampler {
    in_rate: u32,
    out_rate: u32,
    /// 分母を `out_rate` とした整数分子位相（浮動小数点の累積丸め誤差を完全にゼロにする）
    phase_num: i64,
    hist_l: [f32; 4],
    hist_r: [f32; 4],
    anti_alias: Option<BiquadLpf>,
}

impl StereoResampler {
    pub fn new(in_rate: u32, out_rate: u32) -> Self {
        assert!(in_rate > 0 && out_rate > 0, "サンプルレートは正の整数である必要があります");
        // 96kHz -> 48kHz 等のダウンサンプリング時はナイキスト周波数以下にアンチエイリアスLPFを挿入
        let anti_alias = if in_rate > out_rate {
            Some(BiquadLpf::new(in_rate as f32, out_rate as f32 * 0.45))
        } else {
            None
        };

        Self {
            in_rate,
            out_rate,
            phase_num: out_rate as i64, // 初回入力シフト時に phase_num = 0 となって出力開始
            hist_l: [0.0; 4],
            hist_r: [0.0; 4],
            anti_alias,
        }
    }

    #[cfg(test)]
    pub fn is_passthrough(&self) -> bool {
        self.in_rate == self.out_rate
    }

    /// インターリーブされたステレオ入力 (`[L0, R0, L1, R1, ...]`) を `out_rate` に変換して `output` へ書き出す
    pub fn process(&mut self, input_interleaved: &[f32], output: &mut Vec<f32>) {
        output.clear();
        if self.in_rate == self.out_rate {
            output.extend_from_slice(input_interleaved);
            return;
        }

        let in_frames = input_interleaved.len() / 2;
        let estimated_out_frames =
            ((in_frames as u64 * self.out_rate as u64) / self.in_rate as u64) as usize + 4;
        if output.capacity() < estimated_out_frames * 2 {
            output.reserve(estimated_out_frames * 2 - output.len());
        }

        let in_step = self.in_rate as i64;
        let out_step = self.out_rate as i64;
        let inv_out_rate = 1.0_f32 / (self.out_rate as f32);

        for frame in input_interleaved.chunks_exact(2) {
            let (mut l, mut r) = (frame[0], frame[1]);
            if let Some(lpf) = &mut self.anti_alias {
                (l, r) = lpf.process_stereo(l, r);
            }

            // 履歴窓を 1 サンプル進め、基準位相を -out_step (-1.0相当) シフト
            self.hist_l[0] = self.hist_l[1];
            self.hist_l[1] = self.hist_l[2];
            self.hist_l[2] = self.hist_l[3];
            self.hist_l[3] = l;

            self.hist_r[0] = self.hist_r[1];
            self.hist_r[1] = self.hist_r[2];
            self.hist_r[2] = self.hist_r[3];
            self.hist_r[3] = r;

            self.phase_num -= out_step;

            while self.phase_num < out_step {
                let t = (self.phase_num as f32) * inv_out_rate;
                let out_l = catmull_rom(self.hist_l, t);
                let out_r = catmull_rom(self.hist_r, t);
                output.push(out_l);
                output.push(out_r);
                self.phase_num += in_step;
            }
        }
    }
}

#[inline]
fn catmull_rom(y: [f32; 4], t: f32) -> f32 {
    let a0 = -0.5 * y[0] + 1.5 * y[1] - 1.5 * y[2] + 0.5 * y[3];
    let a1 = y[0] - 2.5 * y[1] + 2.0 * y[2] - 0.5 * y[3];
    let a2 = -0.5 * y[0] + 0.5 * y[2];
    let a3 = y[1];
    ((a0 * t + a1) * t + a2) * t + a3
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_passthrough_48k() {
        let mut rs = StereoResampler::new(48_000, 48_000);
        assert!(rs.is_passthrough());
        let input = vec![0.1, -0.1, 0.5, -0.5, 0.9, -0.9];
        let mut out = Vec::new();
        rs.process(&input, &mut out);
        assert_eq!(input, out);
    }

    #[test]
    fn test_upsample_44100_to_48000_exact_ratio_and_sine_fidelity() {
        let mut rs = StereoResampler::new(44_100, 48_000);
        // 1秒分（44,100 フレーム）の 1kHz ステレオ正弦波を入力
        let mut input = Vec::with_capacity(44_100 * 2);
        for n in 0..44_100 {
            let phase = 2.0 * PI * 1000.0 * (n as f32 / 44_100.0);
            input.push(phase.sin() * 0.8);
            input.push(phase.cos() * 0.5);
        }

        let mut out = Vec::new();
        // ストリーミングを模擬して 441 フレーム（10ms）ずつ分割投入
        let mut total_out_frames = 0usize;
        let mut max_l = 0.0_f32;
        let mut max_r = 0.0_f32;

        for chunk in input.chunks(441 * 2) {
            rs.process(chunk, &mut out);
            total_out_frames += out.len() / 2;
            for f in out.chunks_exact(2).skip(10) {
                max_l = max_l.max(f[0].abs());
                max_r = max_r.max(f[1].abs());
            }
        }

        // 1秒あたり厳密に 48,000 フレーム生成されること
        assert_eq!(total_out_frames, 48_000);
        // 正弦波振幅が劣化せず維持されていること
        assert!((max_l - 0.8).abs() < 0.01, "max_l = {max_l}");
        assert!((max_r - 0.5).abs() < 0.01, "max_r = {max_r}");
    }

    #[test]
    fn test_downsample_96000_to_48000_ratio() {
        let mut rs = StereoResampler::new(96_000, 48_000);
        let input = vec![0.25_f32; 9_600 * 2];
        let mut out = Vec::new();
        rs.process(&input, &mut out);
        assert_eq!(out.len() / 2, 4_800);
    }
}
