use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::RwLock;

use serde::{Deserialize, Serialize};

use crate::config::DspInitialConfig;
use crate::dsp::hrtf::normalize_azimuth_deg;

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

/// Web UI / REST API とやり取りする全 DSP パラメータのスナップショット
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DspParamSnapshot {
    // メイン ASMR バイノーラル / 単一マイク 3D HRTF 切替
    pub gain_db: f32,
    pub mute: bool,
    pub swap_lr: bool,
    pub balance: f32,
    pub width: f32,
    pub hpf_enabled: bool,
    pub hpf_cutoff_hz: f32,
    pub main_spatial_enabled: bool,
    pub main_mono_source: u32,
    pub main_azimuth_deg: f32,
    pub main_elevation_deg: f32,
    pub main_distance_m: f32,
    pub main_orbit_speed: f32,

    // 第2 トーク用ボイスマイクトラック (3D HRTF)
    pub voice_gain_db: f32,
    pub voice_mute: bool,
    pub voice_gate_enabled: bool,
    pub voice_gate_threshold_db: f32,
    pub voice_azimuth_deg: f32,
    pub voice_elevation_deg: f32,
    pub voice_distance_m: f32,
    pub voice_orbit_speed: f32,

    // 環境音 (Ambience) 3D トラック
    pub ambience_gain_db: f32,
    pub ambience_mute: bool,
    pub ambience_azimuth_deg: f32,
    pub ambience_elevation_deg: f32,
    pub ambience_distance_m: f32,
    pub ambience_orbit_speed: f32,

    // 効果音 (SFX) 3D トラック
    pub sfx_gain_db: f32,
    pub sfx_mute: bool,
    pub sfx_loop: bool,
    pub sfx_azimuth_deg: f32,
    pub sfx_elevation_deg: f32,
    pub sfx_distance_m: f32,
    pub sfx_orbit_speed: f32,

    // マスター & 耳保護リミッター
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
    pub main_spatial_enabled: Option<bool>,
    pub main_mono_source: Option<u32>,
    pub main_azimuth_deg: Option<f32>,
    pub main_elevation_deg: Option<f32>,
    pub main_distance_m: Option<f32>,
    pub main_orbit_speed: Option<f32>,

    pub voice_gain_db: Option<f32>,
    pub voice_mute: Option<bool>,
    pub voice_gate_enabled: Option<bool>,
    pub voice_gate_threshold_db: Option<f32>,
    pub voice_azimuth_deg: Option<f32>,
    pub voice_elevation_deg: Option<f32>,
    pub voice_distance_m: Option<f32>,
    pub voice_orbit_speed: Option<f32>,

    pub ambience_gain_db: Option<f32>,
    pub ambience_mute: Option<bool>,
    pub ambience_azimuth_deg: Option<f32>,
    pub ambience_elevation_deg: Option<f32>,
    pub ambience_distance_m: Option<f32>,
    pub ambience_orbit_speed: Option<f32>,

    pub sfx_gain_db: Option<f32>,
    pub sfx_mute: Option<bool>,
    pub sfx_loop: Option<bool>,
    pub sfx_azimuth_deg: Option<f32>,
    pub sfx_elevation_deg: Option<f32>,
    pub sfx_distance_m: Option<f32>,
    pub sfx_orbit_speed: Option<f32>,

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

/// Web UI へリアルタイム配信するメーター・3D実効座標・遅延テレメトリ
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TelemetrySnapshot {
    pub input_peak_l: f32,
    pub input_peak_r: f32,
    pub output_peak_l: f32,
    pub output_peak_r: f32,
    pub output_rms_l: f32,
    pub output_rms_r: f32,
    pub limiter_gr_db: f32,
    pub main_effective_az: f32,

    // 第2ボイスマイク & SFX リアルタイム状態
    pub voice_connected: bool,
    pub voice_device_name: String,
    pub voice_peak: f32,
    pub voice_gate_open: bool,
    pub voice_effective_az: f32,

    pub ambience_playing: bool,
    pub active_ambience_id: String,
    pub ambience_peak: f32,
    pub ambience_effective_az: f32,

    pub sfx_playing: bool,
    pub active_sfx_id: String,
    pub sfx_peak: f32,
    pub sfx_effective_az: f32,

    pub buffer_fill_ms: f32,
    pub max_buffer_ms: f32,
    pub underrun_count: u64,
    pub drift_trim_count: u64,
    pub vc_connected: bool,
    pub device: DeviceStatusInfo,
}

/// オーディオスレッドと Web UI / Discord Bot 間でロックフリー共有される状態
pub struct SharedParams {
    // --- ASMR メインバイノーラル / 単一マイク 3D HRTF パラメータ ---
    pub gain_db: AtomicF32,
    pub mute: AtomicBool,
    pub swap_lr: AtomicBool,
    pub balance: AtomicF32,
    pub width: AtomicF32,
    pub hpf_enabled: AtomicBool,
    pub hpf_cutoff_hz: AtomicF32,
    pub main_spatial_enabled: AtomicBool,
    pub main_mono_source: AtomicU32,
    pub main_azimuth_deg: AtomicF32,
    pub main_elevation_deg: AtomicF32,
    pub main_distance_m: AtomicF32,
    pub main_orbit_speed: AtomicF32,

    // --- 第2 トーク用ボイスマイクトラック (3D HRTF) ---
    pub voice_connected: AtomicBool,
    pub voice_gain_db: AtomicF32,
    pub voice_mute: AtomicBool,
    pub voice_gate_enabled: AtomicBool,
    pub voice_gate_threshold_db: AtomicF32,
    pub voice_azimuth_deg: AtomicF32,
    pub voice_elevation_deg: AtomicF32,
    pub voice_distance_m: AtomicF32,
    pub voice_orbit_speed: AtomicF32,

    // --- 環境音 (Ambience) 3D トラック ---
    pub ambience_gain_db: AtomicF32,
    pub ambience_mute: AtomicBool,
    pub ambience_azimuth_deg: AtomicF32,
    pub ambience_elevation_deg: AtomicF32,
    pub ambience_distance_m: AtomicF32,
    pub ambience_orbit_speed: AtomicF32,

    // --- 効果音 (SFX) 3D トラック ---
    pub sfx_gain_db: AtomicF32,
    pub sfx_mute: AtomicBool,
    pub sfx_loop: AtomicBool,
    pub sfx_azimuth_deg: AtomicF32,
    pub sfx_elevation_deg: AtomicF32,
    pub sfx_distance_m: AtomicF32,
    pub sfx_orbit_speed: AtomicF32,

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
    pub main_effective_az: AtomicF32,

    pub voice_peak: AtomicF32,
    pub voice_gate_open: AtomicBool,
    pub voice_effective_az: AtomicF32,

    pub ambience_playing: AtomicBool,
    pub ambience_peak: AtomicF32,
    pub ambience_effective_az: AtomicF32,

    pub sfx_playing: AtomicBool,
    pub sfx_peak: AtomicF32,
    pub sfx_effective_az: AtomicF32,

    // --- ストリーム遅延・健全性テレメトリ ---
    pub buffer_fill_ms: AtomicF32,
    pub max_buffer_ms: AtomicF32,
    pub underrun_count: AtomicU64,
    pub drift_trim_count: AtomicU64,
    pub vc_connected: AtomicBool,

    // --- 非オーディオスレッド参照用の状態情報 ---
    pub device_info: RwLock<DeviceStatusInfo>,
    pub voice_device_name: RwLock<String>,
    pub active_ambience_id: RwLock<String>,
    pub active_sfx_id: RwLock<String>,
}

impl SharedParams {
    pub fn from_config(cfg: &DspInitialConfig, max_buffer_ms: f32) -> Self {
        let m_az = normalize_azimuth_deg(cfg.main_azimuth_deg);
        let v_az = normalize_azimuth_deg(cfg.voice_azimuth_deg);
        let a_az = normalize_azimuth_deg(cfg.ambience_azimuth_deg);
        let s_az = normalize_azimuth_deg(cfg.sfx_azimuth_deg);

        Self {
            gain_db: AtomicF32::new(cfg.gain_db.clamp(-24.0, 24.0)),
            mute: AtomicBool::new(false),
            swap_lr: AtomicBool::new(cfg.swap_lr),
            balance: AtomicF32::new(cfg.balance.clamp(-1.0, 1.0)),
            width: AtomicF32::new(cfg.width.clamp(0.0, 2.0)),
            hpf_enabled: AtomicBool::new(cfg.hpf_enabled),
            hpf_cutoff_hz: AtomicF32::new(cfg.hpf_cutoff_hz.clamp(20.0, 300.0)),
            main_spatial_enabled: AtomicBool::new(cfg.main_spatial_enabled),
            main_mono_source: AtomicU32::new(cfg.main_mono_source.min(2)),
            main_azimuth_deg: AtomicF32::new(m_az),
            main_elevation_deg: AtomicF32::new(cfg.main_elevation_deg.clamp(-90.0, 90.0)),
            main_distance_m: AtomicF32::new(cfg.main_distance_m.clamp(0.15, 10.0)),
            main_orbit_speed: AtomicF32::new(cfg.main_orbit_speed.clamp(-180.0, 180.0)),

            voice_connected: AtomicBool::new(false),
            voice_gain_db: AtomicF32::new(cfg.voice_gain_db.clamp(-24.0, 24.0)),
            voice_mute: AtomicBool::new(cfg.voice_mute),
            voice_gate_enabled: AtomicBool::new(cfg.voice_gate_enabled),
            voice_gate_threshold_db: AtomicF32::new(
                cfg.voice_gate_threshold_db.clamp(-65.0, -10.0),
            ),
            voice_azimuth_deg: AtomicF32::new(v_az),
            voice_elevation_deg: AtomicF32::new(cfg.voice_elevation_deg.clamp(-90.0, 90.0)),
            voice_distance_m: AtomicF32::new(cfg.voice_distance_m.clamp(0.15, 10.0)),
            voice_orbit_speed: AtomicF32::new(cfg.voice_orbit_speed.clamp(-180.0, 180.0)),

            ambience_gain_db: AtomicF32::new(cfg.ambience_gain_db.clamp(-36.0, 18.0)),
            ambience_mute: AtomicBool::new(cfg.ambience_mute),
            ambience_azimuth_deg: AtomicF32::new(a_az),
            ambience_elevation_deg: AtomicF32::new(cfg.ambience_elevation_deg.clamp(-90.0, 90.0)),
            ambience_distance_m: AtomicF32::new(cfg.ambience_distance_m.clamp(0.15, 10.0)),
            ambience_orbit_speed: AtomicF32::new(cfg.ambience_orbit_speed.clamp(-180.0, 180.0)),

            sfx_gain_db: AtomicF32::new(cfg.sfx_gain_db.clamp(-36.0, 18.0)),
            sfx_mute: AtomicBool::new(cfg.sfx_mute),
            sfx_loop: AtomicBool::new(cfg.sfx_loop),
            sfx_azimuth_deg: AtomicF32::new(s_az),
            sfx_elevation_deg: AtomicF32::new(cfg.sfx_elevation_deg.clamp(-90.0, 90.0)),
            sfx_distance_m: AtomicF32::new(cfg.sfx_distance_m.clamp(0.15, 10.0)),
            sfx_orbit_speed: AtomicF32::new(cfg.sfx_orbit_speed.clamp(-180.0, 180.0)),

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
            main_effective_az: AtomicF32::new(m_az),

            voice_peak: AtomicF32::new(0.0),
            voice_gate_open: AtomicBool::new(false),
            voice_effective_az: AtomicF32::new(v_az),

            ambience_playing: AtomicBool::new(false),
            ambience_peak: AtomicF32::new(0.0),
            ambience_effective_az: AtomicF32::new(a_az),

            sfx_playing: AtomicBool::new(false),
            sfx_peak: AtomicF32::new(0.0),
            sfx_effective_az: AtomicF32::new(s_az),

            buffer_fill_ms: AtomicF32::new(0.0),
            max_buffer_ms: AtomicF32::new(max_buffer_ms),
            underrun_count: AtomicU64::new(0),
            drift_trim_count: AtomicU64::new(0),
            vc_connected: AtomicBool::new(false),

            device_info: RwLock::new(DeviceStatusInfo::default()),
            voice_device_name: RwLock::new(String::new()),
            active_ambience_id: RwLock::new(String::new()),
            active_sfx_id: RwLock::new(String::new()),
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
            main_spatial_enabled: self.main_spatial_enabled.load(Ordering::Relaxed),
            main_mono_source: self.main_mono_source.load(Ordering::Relaxed),
            main_azimuth_deg: self.main_azimuth_deg.load(),
            main_elevation_deg: self.main_elevation_deg.load(),
            main_distance_m: self.main_distance_m.load(),
            main_orbit_speed: self.main_orbit_speed.load(),

            voice_gain_db: self.voice_gain_db.load(),
            voice_mute: self.voice_mute.load(Ordering::Relaxed),
            voice_gate_enabled: self.voice_gate_enabled.load(Ordering::Relaxed),
            voice_gate_threshold_db: self.voice_gate_threshold_db.load(),
            voice_azimuth_deg: self.voice_azimuth_deg.load(),
            voice_elevation_deg: self.voice_elevation_deg.load(),
            voice_distance_m: self.voice_distance_m.load(),
            voice_orbit_speed: self.voice_orbit_speed.load(),

            ambience_gain_db: self.ambience_gain_db.load(),
            ambience_mute: self.ambience_mute.load(Ordering::Relaxed),
            ambience_azimuth_deg: self.ambience_azimuth_deg.load(),
            ambience_elevation_deg: self.ambience_elevation_deg.load(),
            ambience_distance_m: self.ambience_distance_m.load(),
            ambience_orbit_speed: self.ambience_orbit_speed.load(),

            sfx_gain_db: self.sfx_gain_db.load(),
            sfx_mute: self.sfx_mute.load(Ordering::Relaxed),
            sfx_loop: self.sfx_loop.load(Ordering::Relaxed),
            sfx_azimuth_deg: self.sfx_azimuth_deg.load(),
            sfx_elevation_deg: self.sfx_elevation_deg.load(),
            sfx_distance_m: self.sfx_distance_m.load(),
            sfx_orbit_speed: self.sfx_orbit_speed.load(),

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
        if let Some(v) = patch.main_spatial_enabled {
            self.main_spatial_enabled.store(v, Ordering::Relaxed);
        }
        if let Some(v) = patch.main_mono_source {
            self.main_mono_source.store(v.min(2), Ordering::Relaxed);
        }
        if let Some(v) = patch.main_azimuth_deg {
            let az = normalize_azimuth_deg(v);
            self.main_azimuth_deg.store(az);
            if self.main_orbit_speed.load().abs() <= 0.05 {
                self.main_effective_az.store(az);
            }
        }
        if let Some(v) = patch.main_elevation_deg {
            self.main_elevation_deg.store(v.clamp(-90.0, 90.0));
        }
        if let Some(v) = patch.main_distance_m {
            self.main_distance_m.store(v.clamp(0.15, 10.0));
        }
        if let Some(v) = patch.main_orbit_speed {
            self.main_orbit_speed.store(v.clamp(-180.0, 180.0));
        }

        if let Some(v) = patch.voice_gain_db {
            self.voice_gain_db.store(v.clamp(-24.0, 24.0));
        }
        if let Some(v) = patch.voice_mute {
            self.voice_mute.store(v, Ordering::Relaxed);
        }
        if let Some(v) = patch.voice_gate_enabled {
            self.voice_gate_enabled.store(v, Ordering::Relaxed);
        }
        if let Some(v) = patch.voice_gate_threshold_db {
            self.voice_gate_threshold_db.store(v.clamp(-65.0, -10.0));
        }
        if let Some(v) = patch.voice_azimuth_deg {
            let az = normalize_azimuth_deg(v);
            self.voice_azimuth_deg.store(az);
            if self.voice_orbit_speed.load().abs() <= 0.05 {
                self.voice_effective_az.store(az);
            }
        }
        if let Some(v) = patch.voice_elevation_deg {
            self.voice_elevation_deg.store(v.clamp(-90.0, 90.0));
        }
        if let Some(v) = patch.voice_distance_m {
            self.voice_distance_m.store(v.clamp(0.15, 10.0));
        }
        if let Some(v) = patch.voice_orbit_speed {
            self.voice_orbit_speed.store(v.clamp(-180.0, 180.0));
        }

        if let Some(v) = patch.ambience_gain_db {
            self.ambience_gain_db.store(v.clamp(-36.0, 18.0));
        }
        if let Some(v) = patch.ambience_mute {
            self.ambience_mute.store(v, Ordering::Relaxed);
        }
        if let Some(v) = patch.ambience_azimuth_deg {
            let az = normalize_azimuth_deg(v);
            self.ambience_azimuth_deg.store(az);
            if self.ambience_orbit_speed.load().abs() <= 0.05 {
                self.ambience_effective_az.store(az);
            }
        }
        if let Some(v) = patch.ambience_elevation_deg {
            self.ambience_elevation_deg.store(v.clamp(-90.0, 90.0));
        }
        if let Some(v) = patch.ambience_distance_m {
            self.ambience_distance_m.store(v.clamp(0.15, 10.0));
        }
        if let Some(v) = patch.ambience_orbit_speed {
            self.ambience_orbit_speed.store(v.clamp(-180.0, 180.0));
        }

        if let Some(v) = patch.sfx_gain_db {
            self.sfx_gain_db.store(v.clamp(-36.0, 18.0));
        }
        if let Some(v) = patch.sfx_mute {
            self.sfx_mute.store(v, Ordering::Relaxed);
        }
        if let Some(v) = patch.sfx_loop {
            self.sfx_loop.store(v, Ordering::Relaxed);
        }
        if let Some(v) = patch.sfx_azimuth_deg {
            let az = normalize_azimuth_deg(v);
            self.sfx_azimuth_deg.store(az);
            if self.sfx_orbit_speed.load().abs() <= 0.05 {
                self.sfx_effective_az.store(az);
            }
        }
        if let Some(v) = patch.sfx_elevation_deg {
            self.sfx_elevation_deg.store(v.clamp(-90.0, 90.0));
        }
        if let Some(v) = patch.sfx_distance_m {
            self.sfx_distance_m.store(v.clamp(0.15, 10.0));
        }
        if let Some(v) = patch.sfx_orbit_speed {
            self.sfx_orbit_speed.store(v.clamp(-180.0, 180.0));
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

    /// ピークホールド値を読み出しつつリセットしてテレメトリを生成
    pub fn consume_telemetry(&self) -> TelemetrySnapshot {
        let device = self
            .device_info
            .read()
            .map(|g| g.clone())
            .unwrap_or_default();
        let voice_device_name = self
            .voice_device_name
            .read()
            .map(|g| g.clone())
            .unwrap_or_default();
        let active_ambience_id = self
            .active_ambience_id
            .read()
            .map(|g| g.clone())
            .unwrap_or_default();
        let active_sfx_id = self
            .active_sfx_id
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
            main_effective_az: self.main_effective_az.load(),

            voice_connected: self.voice_connected.load(Ordering::Relaxed),
            voice_device_name,
            voice_peak: self.voice_peak.swap(0.0),
            voice_gate_open: self.voice_gate_open.load(Ordering::Relaxed),
            voice_effective_az: self.voice_effective_az.load(),

            ambience_playing: self.ambience_playing.load(Ordering::Relaxed),
            active_ambience_id,
            ambience_peak: self.ambience_peak.swap(0.0),
            ambience_effective_az: self.ambience_effective_az.load(),

            sfx_playing: self.sfx_playing.load(Ordering::Relaxed),
            active_sfx_id,
            sfx_peak: self.sfx_peak.swap(0.0),
            sfx_effective_az: self.sfx_effective_az.load(),

            buffer_fill_ms: self.buffer_fill_ms.load(),
            max_buffer_ms: self.max_buffer_ms.load(),
            underrun_count: self.underrun_count.load(Ordering::Relaxed),
            drift_trim_count: self.drift_trim_count.load(Ordering::Relaxed),
            vc_connected: self.vc_connected.load(Ordering::Relaxed),
            device,
        }
    }

    pub fn set_device_info(&self, info: DeviceStatusInfo) {
        // 1ch モノラルマイクが接続された場合は自動的に単一マイク 3D HRTF モードを有効化
        if info.device_channels == 1 {
            self.main_spatial_enabled.store(true, Ordering::Relaxed);
        }
        if let Ok(mut guard) = self.device_info.write() {
            *guard = info;
        }
    }

    pub fn set_voice_device_status(&self, connected: bool, name: String) {
        self.voice_connected.store(connected, Ordering::Release);
        if !connected {
            self.voice_peak.store(0.0);
            self.voice_gate_open.store(false, Ordering::Relaxed);
        }
        if let Ok(mut guard) = self.voice_device_name.write() {
            *guard = name;
        }
    }

    pub fn set_active_ambience_id(&self, id: String) {
        if let Ok(mut guard) = self.active_ambience_id.write() {
            *guard = id;
        }
    }

    pub fn set_active_sfx_id(&self, id: String) {
        if let Ok(mut guard) = self.active_sfx_id.write() {
            *guard = id;
        }
    }
}

/// dB 値をリニア倍率へ変換
#[inline]
pub fn db_to_linear(db: f32) -> f32 {
    10.0_f32.powf(db * 0.05)
}
