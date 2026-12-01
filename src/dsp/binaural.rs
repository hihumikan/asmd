use std::f32::consts::PI;

use serde::{Deserialize, Serialize};

use crate::dsp::params::{db_to_linear, SmoothedParam};

/// HRTF 3D空間定位の極座標パラメータ
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SpatialPos {
    /// 水平角（度：0=正面, +90=右耳, -90=左耳, ±180=真後ろ）
    pub azimuth_deg: f32,
    /// 仰角（度：-90=真下, 0=水平, +90=真上）
    pub elevation_deg: f32,
    /// 距離（メートル：0.15=耳元極近接 〜 10.0=遠方）
    pub distance_m: f32,
}

impl Default for SpatialPos {
    fn default() -> Self {
        Self {
            azimuth_deg: 0.0,
            elevation_deg: 0.0,
            distance_m: 1.0,
        }
    }
}

/// モノラル音源（トーク用ボイス・効果音・環境音）をバイノーラル化する共通トレイト（Phase 3 実測HRIR切替とも共通）
#[allow(dead_code)]
pub trait Spatializer: Send {
    fn set_position(&mut self, pos: SpatialPos);
    fn process_mono_to_stereo(&mut self, mono: &[f32], out_interleaved: &mut [f32]);
}

/// 2次バターワース・ハイパスフィルタ（空調ノイズ・吹かれ・DCオフセット除去用）
#[derive(Debug, Clone)]
pub struct StereoBiquadHpf {
    sample_rate: f32,
    cutoff_hz: f32,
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

impl StereoBiquadHpf {
    pub fn new(sample_rate: f32, cutoff_hz: f32) -> Self {
        let mut hpf = Self {
            sample_rate,
            cutoff_hz: 0.0,
            b0: 1.0,
            b1: 0.0,
            b2: 0.0,
            a1: 0.0,
            a2: 0.0,
            z1_l: 0.0,
            z2_l: 0.0,
            z1_r: 0.0,
            z2_r: 0.0,
        };
        hpf.set_cutoff(cutoff_hz);
        hpf
    }

    pub fn set_cutoff(&mut self, cutoff_hz: f32) {
        let clamped = cutoff_hz.clamp(15.0, 500.0);
        if (clamped - self.cutoff_hz).abs() < 0.05 {
            return;
        }
        self.cutoff_hz = clamped;
        let fc = (clamped / self.sample_rate).clamp(0.0002, 0.45);
        let k = (PI * fc).tan();
        let k2 = k * k;
        let sqrt2 = std::f32::consts::SQRT_2;
        let norm = 1.0 / (1.0 + sqrt2 * k + k2);

        self.b0 = norm;
        self.b1 = -2.0 * norm;
        self.b2 = norm;
        self.a1 = 2.0 * (k2 - 1.0) * norm;
        self.a2 = (1.0 - sqrt2 * k + k2) * norm;
    }

    #[inline]
    pub fn process_frame(&mut self, l: f32, r: f32) -> (f32, f32) {
        let out_l = self.b0 * l + self.z1_l;
        self.z1_l = self.b1 * l - self.a1 * out_l + self.z2_l;
        self.z2_l = self.b2 * l - self.a2 * out_l;

        let out_r = self.b0 * r + self.z1_r;
        self.z1_r = self.b1 * r - self.a1 * out_r + self.z2_r;
        self.z2_r = self.b2 * r - self.a2 * out_r;

        // 万が一の非正規化数・NaN 保護
        if !out_l.is_finite() || !out_r.is_finite() {
            self.z1_l = 0.0;
            self.z2_l = 0.0;
            self.z1_r = 0.0;
            self.z2_r = 0.0;
            return (0.0, 0.0);
        }

        (out_l, out_r)
    }
}

/// TASCAM DR-07X 等のバイノーラルステレオ入力に対するリアルタイム調整プロセッサ
pub struct BinauralProcessor {
    hpf: StereoBiquadHpf,
    gain_lin: SmoothedParam,
    mute_gate: SmoothedParam,
    swap_mix: SmoothedParam,
    balance: SmoothedParam,
    width: SmoothedParam,
    hpf_mix: SmoothedParam,
}

/// 1ブロック分のバイノーラル処理ターゲット設定
#[derive(Debug, Clone, Copy)]
pub struct BinauralTargets {
    pub gain_db: f32,
    pub mute: bool,
    pub swap_lr: bool,
    pub balance: f32,
    pub width: f32,
    pub hpf_enabled: bool,
    pub hpf_cutoff_hz: f32,
}

impl BinauralProcessor {
    pub fn new(sample_rate: f32, init: BinauralTargets) -> Self {
        let smoothing_ms = 12.0;
        Self {
            hpf: StereoBiquadHpf::new(sample_rate, init.hpf_cutoff_hz),
            gain_lin: SmoothedParam::new(db_to_linear(init.gain_db), sample_rate, smoothing_ms),
            mute_gate: SmoothedParam::new(
                if init.mute { 0.0 } else { 1.0 },
                sample_rate,
                smoothing_ms,
            ),
            swap_mix: SmoothedParam::new(
                if init.swap_lr { 1.0 } else { 0.0 },
                sample_rate,
                smoothing_ms,
            ),
            balance: SmoothedParam::new(init.balance.clamp(-1.0, 1.0), sample_rate, smoothing_ms),
            width: SmoothedParam::new(init.width.clamp(0.0, 2.0), sample_rate, smoothing_ms),
            hpf_mix: SmoothedParam::new(
                if init.hpf_enabled { 1.0 } else { 0.0 },
                sample_rate,
                smoothing_ms,
            ),
        }
    }

    /// インターリーブされたステレオバッファ (`[L0, R0, L1, R1, ...]`) をインプレース処理する
    #[allow(dead_code)]
    pub fn process_in_place(&mut self, buf: &mut [f32], targets: BinauralTargets) {
        self.process_with_mono_tap(buf, targets, 0, None);
    }

    /// ステレオ調整をインプレース実行しつつ、単一マイク 3D HRTF モード用に
    /// HPF・入力ゲイン・ミュート適用後のクリーンなモノラル信号を `mono_out` へ抽出する。
    /// `mono_source`: `0` = L+R 平均, `1` = Left(Ch0)単体, `2` = Right(Ch1)単体
    pub fn process_with_mono_tap(
        &mut self,
        buf: &mut [f32],
        targets: BinauralTargets,
        mono_source: u32,
        mut mono_out: Option<&mut [f32]>,
    ) {
        self.hpf.set_cutoff(targets.hpf_cutoff_hz);
        self.gain_lin.set_target(db_to_linear(targets.gain_db));
        self.mute_gate.set_target(if targets.mute { 0.0 } else { 1.0 });
        self.swap_mix
            .set_target(if targets.swap_lr { 1.0 } else { 0.0 });
        self.balance.set_target(targets.balance.clamp(-1.0, 1.0));
        self.width.set_target(targets.width.clamp(0.0, 2.0));
        self.hpf_mix
            .set_target(if targets.hpf_enabled { 1.0 } else { 0.0 });

        for (idx, frame) in buf.chunks_exact_mut(2).enumerate() {
            let raw_l = frame[0];
            let raw_r = frame[1];

            // 1. ハイパスフィルタ（ON/OFF 切替時もクロスフェードでクリック音防止）
            let (filt_l, filt_r) = self.hpf.process_frame(raw_l, raw_r);
            let hm = self.hpf_mix.next_value();
            let mut l = raw_l + (filt_l - raw_l) * hm;
            let mut r = raw_r + (filt_r - raw_r) * hm;

            // 2. 入力ゲイン & スムーズミュート
            let g = self.gain_lin.next_value() * self.mute_gate.next_value();
            l *= g;
            r *= g;

            // 単一マイク 3D HRTF 用のモノラル信号タップ出力
            if let Some(m_slice) = mono_out.as_deref_mut() {
                if idx < m_slice.len() {
                    m_slice[idx] = match mono_source {
                        1 => l,
                        2 => r,
                        _ => 0.5 * (l + r),
                    };
                }
            }

            // 3. L/R スムーズクロスフェード反転（DR-07X A-B / X-Y 向き補正）
            let sw = self.swap_mix.next_value();
            let swapped_l = l + (r - l) * sw;
            let swapped_r = r + (l - r) * sw;
            l = swapped_l;
            r = swapped_r;

            // 4. Mid-Side ステレオ幅調整（width=0.0: モノラル, 1.0: 原音, 2.0: ワイド）
            let w = self.width.next_value();
            let mid = 0.5 * (l + r);
            let side = 0.5 * (l - r) * w;
            l = mid + side;
            r = mid - side;

            // 5. ステレオイメージを保った左右バランス調整
            let bal = self.balance.next_value();
            let (bal_l, bal_r) = if bal < 0.0 {
                (1.0, 1.0 + bal)
            } else {
                (1.0 - bal, 1.0)
            };

            frame[0] = l * bal_l;
            frame[1] = r * bal_r;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_targets() -> BinauralTargets {
        BinauralTargets {
            gain_db: 0.0,
            mute: false,
            swap_lr: false,
            balance: 0.0,
            width: 1.0,
            hpf_enabled: false,
            hpf_cutoff_hz: 40.0,
        }
    }

    #[test]
    fn test_unity_passthrough_and_swap_lr() {
        let mut t = base_targets();
        let mut proc = BinauralProcessor::new(48_000.0, t);

        // 原音一致（width=1.0, swap_lr=false, hpf=false）
        let mut buf = vec![0.8, -0.3, 0.4, 0.1];
        let orig = buf.clone();
        proc.process_in_place(&mut buf, t);
        for (a, b) in buf.iter().zip(orig.iter()) {
            assert!((a - b).abs() < 1e-6);
        }

        // L/R 反転（初期値から swap_lr = true の場合）
        t.swap_lr = true;
        let mut proc_swap = BinauralProcessor::new(48_000.0, t);
        let mut buf2 = orig.clone();
        proc_swap.process_in_place(&mut buf2, t);
        assert!((buf2[0] - orig[1]).abs() < 1e-6);
        assert!((buf2[1] - orig[0]).abs() < 1e-6);
        assert!((buf2[2] - orig[3]).abs() < 1e-6);
        assert!((buf2[3] - orig[2]).abs() < 1e-6);
    }

    #[test]
    fn test_stereo_width_mono_and_wide() {
        let mut t = base_targets();
        t.width = 0.0;
        let mut proc_mono = BinauralProcessor::new(48_000.0, t);
        let mut buf = vec![0.8, 0.2, -0.6, 0.4];
        proc_mono.process_in_place(&mut buf, t);
        // width = 0.0 のとき L == R == (L+R)/2
        assert!((buf[0] - 0.5).abs() < 1e-6);
        assert!((buf[1] - 0.5).abs() < 1e-6);
        assert!((buf[2] - (-0.1)).abs() < 1e-6);
        assert!((buf[3] - (-0.1)).abs() < 1e-6);
    }

    #[test]
    fn test_balance_hard_left_and_right() {
        let mut t = base_targets();
        t.balance = -1.0;
        let mut proc_left = BinauralProcessor::new(48_000.0, t);
        let mut buf_l = vec![0.7, 0.7];
        proc_left.process_in_place(&mut buf_l, t);
        assert!((buf_l[0] - 0.7).abs() < 1e-6);
        assert!(buf_l[1].abs() < 1e-6);

        t.balance = 1.0;
        let mut proc_right = BinauralProcessor::new(48_000.0, t);
        let mut buf_r = vec![0.7, 0.7];
        proc_right.process_in_place(&mut buf_r, t);
        assert!(buf_r[0].abs() < 1e-6);
        assert!((buf_r[1] - 0.7).abs() < 1e-6);
    }

    #[test]
    fn test_parameter_jump_is_click_free() {
        let mut t = base_targets();
        let mut proc = BinauralProcessor::new(48_000.0, t);

        // 定常DCに近い緩やかな信号上でいきなり swap_lr と mute を切り替えても隣接サンプル差が滑らかであること
        let mut buf = vec![0.8_f32; 960 * 2];
        for f in buf.chunks_exact_mut(2) {
            f[0] = 0.8;
            f[1] = -0.8;
        }
        t.swap_lr = true;
        proc.process_in_place(&mut buf, t);

        let mut prev_l = 0.8_f32;
        for f in buf.chunks_exact(2) {
            let jump = (f[0] - prev_l).abs();
            // 1サンプルあたり最大変化量が急峻なステップ（1.6）ではなく十分小さいこと
            assert!(jump < 0.02, "不連続ジャンプを検出: {jump}");
            prev_l = f[0];
        }
    }
}
