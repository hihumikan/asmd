mod audio;
mod config;
mod discord;
mod dsp;
mod web;

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{bail, Result};
use clap::{Parser, Subcommand};
use tracing_subscriber::EnvFilter;

use crate::audio::capture::start_capture_engine;
use crate::audio::device::print_audio_devices;
use crate::audio::loopback::start_loopback_output;
use crate::config::AppConfig;
use crate::discord::bot::run_discord_bot;
use crate::dsp::params::SharedParams;
use crate::web::server::spawn_web_server;

#[derive(Parser, Debug)]
#[command(
    name = "asmd",
    version,
    about = "TASCAM DR-07X 対応 360° HRTF & 低遅延バイノーラル ASMR Discord Voice Bot"
)]
struct Cli {
    /// 設定ファイル (TOML) のパス
    #[arg(short, long, global = true, default_value = "config.toml")]
    config: PathBuf,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// 接続されているマイク／オーディオインターフェース一覧と 48kHz 対応状況を診断します
    Devices,

    /// Discord Bot + 3D マルチトラックオーディオエンジン + Web ミキサー UI を起動します（デフォルト動作）
    Run {
        /// メイン ASMR 入力デバイス名の部分一致指定（例: "DR-07X"）
        #[arg(short, long)]
        device: Option<String>,

        /// 第2トーク用ボイスマイク名の部分一致指定（省略時は Web UI からいつでも選択可能）
        #[arg(long)]
        voice_device: Option<String>,

        /// Discord Bot トークン（省略時は .env または環境変数 DISCORD_TOKEN を参照）
        #[arg(long, env = "DISCORD_TOKEN", hide_env_values = true)]
        token: Option<String>,

        /// Web ミキサー UI の待受アドレス（例: 127.0.0.1:8765）
        #[arg(long)]
        web_bind: Option<String>,
    },

    /// Discord を介さず、マイク入力 → 3D HRTF & バイノーラルDSP → ヘッドホン出力でローカル試聴します
    Loopback {
        /// メイン ASMR 入力デバイス名の部分一致指定（例: "DR-07X"）
        #[arg(short, long)]
        device: Option<String>,

        /// 第2トーク用ボイスマイク名の部分一致指定（省略時は Web UI から選択可能）
        #[arg(long)]
        voice_device: Option<String>,

        /// 試聴用ヘッドホン出力デバイス名の部分一致指定（省略時は Windows 既定の再生デバイス）
        #[arg(short, long)]
        output_device: Option<String>,

        /// Web ミキサー UI の待受アドレス（例: 127.0.0.1:8765）
        #[arg(long)]
        web_bind: Option<String>,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    let _ = dotenvy::dotenv();

    let env_filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("asmd=info,songbird=warn,serenity=warn"));
    tracing_subscriber::fmt()
        .with_env_filter(env_filter)
        .with_target(false)
        .init();

    let cli = Cli::parse();
    let mut cfg = AppConfig::load_or_default(&cli.config)?;

    match cli.command {
        Some(Commands::Devices) => {
            print_audio_devices()?;
        }
        Some(Commands::Loopback {
            device,
            voice_device,
            output_device,
            web_bind,
        }) => {
            if let Some(d) = device {
                cfg.audio.input_device = d;
            }
            if let Some(vd) = voice_device {
                cfg.audio.voice_device = vd;
            }
            if let Some(o) = output_device {
                cfg.audio.output_device = o;
            }
            if let Some(w) = web_bind {
                cfg.web.bind_addr = w;
            }
            run_loopback_mode(cfg).await?;
        }
        Some(Commands::Run {
            device,
            voice_device,
            token,
            web_bind,
        }) => {
            if let Some(d) = device {
                cfg.audio.input_device = d;
            }
            if let Some(vd) = voice_device {
                cfg.audio.voice_device = vd;
            }
            if let Some(w) = web_bind {
                cfg.web.bind_addr = w;
            }
            run_bot_mode(cfg, token).await?;
        }
        None => {
            let env_token = std::env::var("DISCORD_TOKEN").ok();
            run_bot_mode(cfg, env_token).await?;
        }
    }

    Ok(())
}

async fn run_loopback_mode(cfg: AppConfig) -> Result<()> {
    let params = Arc::new(SharedParams::from_config(
        &cfg.dsp,
        cfg.audio.max_stream_buffer_ms,
    ));

    let session = start_capture_engine(
        cfg.audio.clone(),
        "loopback".to_string(),
        Arc::clone(&params),
    )?;

    let _loopback_guard = start_loopback_output(cfg.audio.output_device.clone(), Arc::clone(&session.hub))?;

    spawn_web_server(
        cfg.web.bind_addr.clone(),
        Arc::clone(&params),
        Arc::clone(&session.voice_ctrl),
        Arc::clone(&session.sfx_ctrl),
    )
    .await?;

    tracing::info!("============================================================");
    tracing::info!("🎧 ローカル試聴 (Loopback + 360° HRTF) モード稼働中！");
    tracing::info!(
        "🌐 ブラウザで http://{} を開くと 360° レーダー & ミキサーを操作できます",
        cfg.web.bind_addr
    );
    tracing::info!("⚠️ スピーカーから音を出すとハウリングするため、必ずヘッドホン／イヤホンをご使用ください");
    tracing::info!("終了するには Ctrl+C を押してください");
    tracing::info!("============================================================");

    tokio::signal::ctrl_c().await?;
    tracing::info!("ローカル試聴モードを終了します...");
    Ok(())
}

async fn run_bot_mode(cfg: AppConfig, token_opt: Option<String>) -> Result<()> {
    let token = token_opt
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty() && t != "your_discord_bot_token_here");

    let Some(valid_token) = token else {
        bail!(
            "DISCORD_TOKEN が設定されていません。\n\
             1) `.env.example` を `.env` にコピーし、Discord Developer Portal で取得した Bot トークンを設定してください。\n\
             2) Discord に繋ぐ前に TASCAM DR-07X や 360° HRTF の試聴テストを行う場合は:\n\
                - デバイス一覧確認: `asmd.exe devices`\n\
                - ヘッドホンローカル試聴: `asmd.exe loopback`"
        );
    };

    let params = Arc::new(SharedParams::from_config(
        &cfg.dsp,
        cfg.audio.max_stream_buffer_ms,
    ));

    let session = start_capture_engine(
        cfg.audio.clone(),
        "discord".to_string(),
        Arc::clone(&params),
    )?;

    spawn_web_server(
        cfg.web.bind_addr.clone(),
        Arc::clone(&params),
        Arc::clone(&session.voice_ctrl),
        Arc::clone(&session.sfx_ctrl),
    )
    .await?;

    tracing::info!("============================================================");
    tracing::info!("🚀 ASMD Phase 2 起動完了 — Discord VC で `/join` を実行すると配信開始します");
    tracing::info!(
        "🌐 360° 空間レーダー & Web ミキサー UI: http://{}",
        cfg.web.bind_addr
    );
    tracing::info!("============================================================");

    run_discord_bot(
        valid_token,
        cfg.discord,
        cfg.web,
        Arc::clone(&session.hub),
        params,
    )
    .await?;
    Ok(())
}
