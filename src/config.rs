use std::fs;
use std::path::Path;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

/// TASCAM 製品を自動優先検出するためのキーワード一覧（DR-07X 最優先）
pub const TASCAM_PRIORITY_KEYWORDS: &[&str] = &[
    "DR-07X",
    "DR-05X",
    "DR-40X",
    "DR-22WL",
    "DR-44WL",
    "Portacapture",
    "US-2x2",
    "US-4x4",
    "US-1x2",
    "TASCAM",
    "TEAC",
];

/// アプリケーション全体の設定構造体
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct AppConfig {
    pub audio: AudioConfig,
    pub dsp: DspInitialConfig,
    pub discord: DiscordConfig,
    pub web: WebConfig,
}

/// オーディオ入出力に関する設定
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AudioConfig {
    /// メインバイノーラル入力デバイス名の部分一致指定（空文字列なら TASCAM デバイスを優先自動選択）
    pub input_device: String,
    /// 第2トーク用ボイスマイク入力デバイス名の部分一致指定（空文字列なら起動時は無効、Web UIから動的選択可）
    pub voice_device: String,
    /// ローカル試聴（loopback）モードの出力デバイス名（空文字列なら既定の再生デバイス）
    pub output_device: String,
    /// 効果音・環境音ファイルを読み込むフォルダパス
    pub sfx_dir: String,
    /// 左耳に対応する入力チャンネル番号（0始まり）
    pub left_channel: usize,
    /// 右耳に対応する入力チャンネル番号（0始まり）
    pub right_channel: usize,
    /// 希望するサンプルレート（Discord ネイティブの 48000 Hz 推奨）
    pub preferred_sample_rate: u32,
    /// 希望するコールバックバッファサイズ（フレーム数）
    pub buffer_frames: u32,
    /// Discord 送信リングバッファの上限（ms）。超過時は自動で最新位置へクロスフェード追従
    pub max_stream_buffer_ms: f32,
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            input_device: String::new(),
            voice_device: String::new(),
            output_device: String::new(),
            sfx_dir: "sfx".to_string(),
            left_channel: 0,
            right_channel: 1,
            preferred_sample_rate: 48_000,
            buffer_frames: 160,
            max_stream_buffer_ms: 60.0,
        }
    }
}

/// 起動時のバイノーラル & 3D マルチトラック DSP 初期パラメータ
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct DspInitialConfig {
    // --- メイン ASMR バイノーラル / 単一マイク 3D HRTF 切替 ---
    pub gain_db: f32,
    pub swap_lr: bool,
    pub balance: f32,
    pub width: f32,
    pub hpf_enabled: bool,
    pub hpf_cutoff_hz: f32,
    /// true のときメインマイク(TASCAM/1ch)を単一音源として 360° HRTF レーダーで 3D 定位する
    pub main_spatial_enabled: bool,
    /// 単一マイク化時のチャンネル選択 (0 = L+R合成, 1 = Leftのみ, 2 = Rightのみ)
    pub main_mono_source: u32,
    pub main_azimuth_deg: f32,
    pub main_elevation_deg: f32,
    pub main_distance_m: f32,
    pub main_orbit_speed: f32,

    // --- 第2 トーク用ボイストラック (3D HRTF) ---
    pub voice_gain_db: f32,
    pub voice_mute: bool,
    pub voice_gate_enabled: bool,
    pub voice_gate_threshold_db: f32,
    pub voice_azimuth_deg: f32,
    pub voice_elevation_deg: f32,
    pub voice_distance_m: f32,
    pub voice_orbit_speed: f32,

    // --- 環境音 (Ambience) 3D トラック ---
    pub ambience_gain_db: f32,
    pub ambience_mute: bool,
    pub ambience_azimuth_deg: f32,
    pub ambience_elevation_deg: f32,
    pub ambience_distance_m: f32,
    pub ambience_orbit_speed: f32,

    // --- 効果音 (SFX) 3D トラック ---
    pub sfx_gain_db: f32,
    pub sfx_mute: bool,
    pub sfx_loop: bool,
    pub sfx_azimuth_deg: f32,
    pub sfx_elevation_deg: f32,
    pub sfx_distance_m: f32,
    pub sfx_orbit_speed: f32,

    // --- マスター出力 & 耳保護リミッター ---
    pub master_gain_db: f32,
    pub limiter_enabled: bool,
    pub limiter_threshold_db: f32,
}

impl Default for DspInitialConfig {
    fn default() -> Self {
        Self {
            gain_db: 0.0,
            swap_lr: false,
            balance: 0.0,
            width: 1.0,
            hpf_enabled: true,
            hpf_cutoff_hz: 40.0,
            main_spatial_enabled: false,
            main_mono_source: 0,
            main_azimuth_deg: 0.0,
            main_elevation_deg: 0.0,
            main_distance_m: 0.35,
            main_orbit_speed: 0.0,

            voice_gain_db: 0.0,
            voice_mute: false,
            voice_gate_enabled: true,
            voice_gate_threshold_db: -42.0,
            voice_azimuth_deg: 0.0,
            voice_elevation_deg: 0.0,
            voice_distance_m: 0.85,
            voice_orbit_speed: 0.0,

            ambience_gain_db: -6.0,
            ambience_mute: false,
            ambience_azimuth_deg: -45.0,
            ambience_elevation_deg: 15.0,
            ambience_distance_m: 1.6,
            ambience_orbit_speed: 0.0,

            sfx_gain_db: -3.0,
            sfx_mute: false,
            sfx_loop: false,
            sfx_azimuth_deg: 60.0,
            sfx_elevation_deg: 0.0,
            sfx_distance_m: 0.45,
            sfx_orbit_speed: 0.0,

            master_gain_db: 0.0,
            limiter_enabled: true,
            limiter_threshold_db: -1.0,
        }
    }
}

/// Discord Voice 配信に関する設定
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct DiscordConfig {
    /// チャンネル上限まで最大ビットレート（Bitrate::Max）を使用するか
    pub use_max_bitrate: bool,
    /// 固定指定する場合のビットレート（kbps: 64〜384）
    pub bitrate_kbps: u32,
}

impl Default for DiscordConfig {
    fn default() -> Self {
        Self {
            use_max_bitrate: true,
            bitrate_kbps: 256,
        }
    }
}

/// 内蔵 Web ミキサーサーバーに関する設定
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct WebConfig {
    /// 待受アドレス（例: "127.0.0.1:8765"）
    pub bind_addr: String,
}

impl Default for WebConfig {
    fn default() -> Self {
        Self {
            bind_addr: "127.0.0.1:8765".to_string(),
        }
    }
}

impl AppConfig {
    /// 指定されたパスの設定ファイルを読み込む。存在しない場合はデフォルト設定を返す。
    pub fn load_or_default(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = fs::read_to_string(path)
            .with_context(|| format!("設定ファイルの読み込みに失敗しました: {}", path.display()))?;
        let cfg: Self = toml::from_str(&raw)
            .with_context(|| format!("設定ファイルの TOML 解析に失敗しました: {}", path.display()))?;
        Ok(cfg)
    }
}
