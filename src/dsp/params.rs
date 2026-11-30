use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::RwLock;

use serde::{Deserialize, Serialize};

use crate::config::DspInitialConfig;

/// AtomicU32 を用いたロックフリー f32 ラッパー
#[derive(Debug)]
pub struct AtomicF32 {
    bits: AtomicU32,
}

impl AtomicF32 {
    pub fn new(val: f32) -> Self {
        Self {
            bits: AtomicU32::new(val.to_bits()),
        }
    }

    #[inline]
    pub fn load(&self) -> f32 {
        f32::from_bits(self.bits.load(Ordering::Relaxed))
    }

    #[inline]
    pub fn store(&self, val: f32) {
        self.bits.store(val.to_bits(), Ordering::Relaxed);
    }

    /// 現在値と新しい値の大きい方を保持する（ピークメーターホールド用）
    #[inline]
    pub fn update_max(&self, candidate: f32) {
        let mut current = self.bits.load(Ordering::Relaxed);
        loop {
            let cur_f = f32::from_bits(current);
            if candidate <= cur_f {
                break;
            }
            match self.bits.compare_exchange_weak(
                current,
                candidate.to_bits(),
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(actual) => current = actual,
            }
        }
    }

    /// 現在値を読み出してゼロ（または指定値）にリセットする
    #[inline]
    pub fn swap(&self, new_val: f32) -> f32 {
        f32::from_bits(self.bits.swap(new_val.to_bits(), Ordering::Relaxed))
    }
}

/// パラメータ急変時のクリックノイズ（プチ音）を防ぐワンポール指数スムーザー
#[derive(Debug, Clone)]
pub struct SmoothedParam {
    current: f32,
    target: f32,
    coeff: f32,
}

impl SmoothedParam {
    /// `smoothing_ms`: 目標値の約63%へ到達する時定数（ミリ秒）
    pub fn new(initial: f32, sample_rate: f32, smoothing_ms: f32) -> Self {
        let tau_samples = (sample_rate * smoothing_ms * 0.001).max(1.0);
        let coeff = (-1.0 / tau_samples).exp();
        Self {
            current: initial,
            target: initial,
            coeff,
        }
    }

    #[inline]
    pub fn set_target(&mut self, target: f32) {
        self.target = target;
    }

    #[allow(dead_code)]
    #[inline]
    pub fn reset(&mut self, value: f32) {
        self.current = value;
        self.target = value;
    }

    #[inline]
    pub fn next_value(&mut self) -> f32 {
        let diff = self.current - self.target;
        if diff.abs() < 1e-6 {
            self.current = self.target;
        } else {
            self.current = self.target + self.coeff * diff;
        }
        self.current
    }

    #[allow(dead_code)]
    #[inline]
    pub fn current(&self) -> f32 {
        self.current
    }
}

/// Web UI / REST API とやり取りする DSP パラメータのスナップショット
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DspParamSnapshot {
    pub gain_db: f32,
    pub mute: bool,
    pub swap_lr: bool,
    pub balance: f32,
    pub width: f32,
    pub hpf_enabled: bool,
    pub hpf_cutoff_hz: f32,
    pub master_gain_db: f32,
    pub limiter_enabled: bool,
    pub limiter_threshold_db: f32,
}

/// Web UI の部分更新リクエスト（指定されたフィールドのみ更新）
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DspParamPatch {
    pub gain_db: Option<f32>,
    pub mute: Option<bool>,
    pub swap_lr: Option<bool>,
    pub balance: Option<f32>,
    pub width: Option<f32>,
    pub hpf_enabled: Option<bool>,
    pub hpf_cutoff_hz: Option<f32>,
    pub master_gain_db: Option<f32>,
    pub limiter_enabled: Option<bool>,
    pub limiter_threshold_db: Option<f32>,
}

/// 起動後に確定するデバイス構成情報（非オーディオスレッド参照用）
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct DeviceStatusInfo {
    pub host_name: String,
    pub input_device_name: String,
    pub device_sample_rate: u32,
    pub device_channels: u16,
    pub buffer_frames: Option<u32>,
    pub mode: String,
}

/// Web UI へリアルタイム配信するメーター＆遅延テレメトリ
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TelemetrySnapshot {
    pub input_peak_l: f32,
    pub input_peak_r: f32,
    pub output_peak_l: f32,
    pub output_peak_r: f32,
    pub output_rms_l: f32,
    pub output_rms_r: f32,
    pub limiter_gr_db: f32,
    pub buffer_fill_ms: f32,
    pub max_buffer_ms: f32,
    pub underrun_count: u64,
    pub drift_trim_count: u64,
    pub vc_connected: bool,
    pub device: DeviceStatusInfo,
}

/// オーディオスレッドと Web UI / Discord Bot 間でロックフリー共有される状態
pub struct SharedParams {
    // --- ASMR トラックパラメータ ---
    pub gain_db: AtomicF32,
    pub mute: AtomicBool,
    pub swap_lr: AtomicBool,
    pub balance: AtomicF32,
    pub width: AtomicF32,
    pub hpf_enabled: AtomicBool,
    pub hpf_cutoff_hz: AtomicF32,

    // --- マスターパラメータ ---
    pub master_gain_db: AtomicF32,
    pub limiter_enabled: AtomicBool,
    pub limiter_threshold_db: AtomicF32,

    // --- リアルタイムメーター（オーディオスレッド → UI） ---
    pub input_peak_l: AtomicF32,
    pub input_peak_r: AtomicF32,
    pub output_peak_l: AtomicF32,
    pub output_peak_r: AtomicF32,
    pub output_rms_l: AtomicF32,
    pub output_rms_r: AtomicF32,
    pub limiter_gr_db: AtomicF32,

    // --- ストリーム遅延・健全性テレメトリ ---
    pub buffer_fill_ms: AtomicF32,
    pub max_buffer_ms: AtomicF32,
    pub underrun_count: AtomicU64,
    pub drift_trim_count: AtomicU64,
    pub vc_connected: AtomicBool,

    // --- 静的デバイス情報（起動時のみ書き込み、オーディオスレッドからは触らない） ---
    pub device_info: RwLock<DeviceStatusInfo>,
}

impl SharedParams {
    pub fn from_config(cfg: &DspInitialConfig, max_buffer_ms: f32) -> Self {
        Self {
            gain_db: AtomicF32::new(cfg.gain_db.clamp(-24.0, 24.0)),
            mute: AtomicBool::new(false),
            swap_lr: AtomicBool::new(cfg.swap_lr),
            balance: AtomicF32::new(cfg.balance.clamp(-1.0, 1.0)),
            width: AtomicF32::new(cfg.width.clamp(0.0, 2.0)),
            hpf_enabled: AtomicBool::new(cfg.hpf_enabled),
            hpf_cutoff_hz: AtomicF32::new(cfg.hpf_cutoff_hz.clamp(20.0, 300.0)),
            master_gain_db: AtomicF32::new(cfg.master_gain_db.clamp(-24.0, 12.0)),
            limiter_enabled: AtomicBool::new(cfg.limiter_enabled),
            limiter_threshold_db: AtomicF32::new(cfg.limiter_threshold_db.clamp(-18.0, -0.1)),
            input_peak_l: AtomicF32::new(0.0),
            input_peak_r: AtomicF32::new(0.0),
            output_peak_l: AtomicF32::new(0.0),
            output_peak_r: AtomicF32::new(0.0),
            output_rms_l: AtomicF32::new(0.0),
            output_rms_r: AtomicF32::new(0.0),
            limiter_gr_db: AtomicF32::new(0.0),
            buffer_fill_ms: AtomicF32::new(0.0),
            max_buffer_ms: AtomicF32::new(max_buffer_ms),
            underrun_count: AtomicU64::new(0),
            drift_trim_count: AtomicU64::new(0),
            vc_connected: AtomicBool::new(false),
            device_info: RwLock::new(DeviceStatusInfo::default()),
        }
    }

    /// 現在の設定値スナップショットを取得
    pub fn snapshot_params(&self) -> DspParamSnapshot {
        DspParamSnapshot {
            gain_db: self.gain_db.load(),
            mute: self.mute.load(Ordering::Relaxed),
            swap_lr: self.swap_lr.load(Ordering::Relaxed),
            balance: self.balance.load(),
            width: self.width.load(),
            hpf_enabled: self.hpf_enabled.load(Ordering::Relaxed),
            hpf_cutoff_hz: self.hpf_cutoff_hz.load(),
            master_gain_db: self.master_gain_db.load(),
            limiter_enabled: self.limiter_enabled.load(Ordering::Relaxed),
            limiter_threshold_db: self.limiter_threshold_db.load(),
        }
    }

    /// パラメータを安全範囲にクランプして更新
    pub fn apply_patch(&self, patch: &DspParamPatch) {
        if let Some(v) = patch.gain_db {
            self.gain_db.store(v.clamp(-24.0, 24.0));
        }
        if let Some(v) = patch.mute {
            self.mute.store(v, Ordering::Relaxed);
        }
        if let Some(v) = patch.swap_lr {
            self.swap_lr.store(v, Ordering::Relaxed);
        }
        if let Some(v) = patch.balance {
            self.balance.store(v.clamp(-1.0, 1.0));
        }
        if let Some(v) = patch.width {
            self.width.store(v.clamp(0.0, 2.0));
        }
        if let Some(v) = patch.hpf_enabled {
            self.hpf_enabled.store(v, Ordering::Relaxed);
        }
        if let Some(v) = patch.hpf_cutoff_hz {
            self.hpf_cutoff_hz.store(v.clamp(20.0, 300.0));
        }
        if let Some(v) = patch.master_gain_db {
            self.master_gain_db.store(v.clamp(-24.0, 12.0));
        }
        if let Some(v) = patch.limiter_enabled {
            self.limiter_enabled.store(v, Ordering::Relaxed);
        }
        if let Some(v) = patch.limiter_threshold_db {
            self.limiter_threshold_db.store(v.clamp(-18.0, -0.1));
        }
    }

    /// ピークホールド値を読み出しつつ減衰リセットしてテレメトリを生成
    pub fn consume_telemetry(&self) -> TelemetrySnapshot {
        let device = self
            .device_info
            .read()
            .map(|g| g.clone())
            .unwrap_or_default();

        TelemetrySnapshot {
            input_peak_l: self.input_peak_l.swap(0.0),
            input_peak_r: self.input_peak_r.swap(0.0),
            output_peak_l: self.output_peak_l.swap(0.0),
            output_peak_r: self.output_peak_r.swap(0.0),
            output_rms_l: self.output_rms_l.load(),
            output_rms_r: self.output_rms_r.load(),
            limiter_gr_db: self.limiter_gr_db.swap(0.0),
            buffer_fill_ms: self.buffer_fill_ms.load(),
            max_buffer_ms: self.max_buffer_ms.load(),
            underrun_count: self.underrun_count.load(Ordering::Relaxed),
            drift_trim_count: self.drift_trim_count.load(Ordering::Relaxed),
            vc_connected: self.vc_connected.load(Ordering::Relaxed),
            device,
        }
    }

    pub fn set_device_info(&self, info: DeviceStatusInfo) {
        if let Ok(mut guard) = self.device_info.write() {
            *guard = info;
        }
    }
}

/// dB 値をリニア倍率へ変換
#[inline]
pub fn db_to_linear(db: f32) -> f32 {
    10.0_f32.powf(db * 0.05)
}
