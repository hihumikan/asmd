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
    /// 入力デバイス名の部分一致指定（空文字列なら TASCAM デバイスを優先自動選択）
    pub input_device: String,
    /// ローカル試聴（loopback）モードの出力デバイス名（空文字列なら既定の再生デバイス）
    pub output_device: String,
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
            output_device: String::new(),
            left_channel: 0,
            right_channel: 1,
            preferred_sample_rate: 48_000,
            buffer_frames: 160,
            max_stream_buffer_ms: 60.0,
        }
    }
}

/// 起動時のバイノーラル DSP 初期パラメータ
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct DspInitialConfig {
    pub gain_db: f32,
    pub swap_lr: bool,
    pub balance: f32,
    pub width: f32,
    pub hpf_enabled: bool,
    pub hpf_cutoff_hz: f32,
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
