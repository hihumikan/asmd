use std::collections::HashSet;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use serenity::all::{
    ChannelId, ChannelType, CommandInteraction, CreateCommand, CreateCommandOption,
    CreateInteractionResponse, CreateInteractionResponseMessage, EventHandler, GatewayIntents,
    Guild, GuildId, Interaction, Ready, VoiceState,
};
use serenity::async_trait;
use serenity::Client;
use songbird::driver::{Bitrate, MixMode};
use songbird::events::{Event, EventContext, EventHandler as VoiceEventHandler, TrackEvent};
use songbird::{Config as SongbirdConfig, SerenityInit};

use crate::audio::hub::AudioConsumerHub;
use crate::config::{DiscordConfig, WebConfig};
use crate::discord::stream::create_live_songbird_input;
use crate::dsp::params::SharedParams;

struct TrackErrorLogger;

#[async_trait]
impl VoiceEventHandler for TrackErrorLogger {
    async fn act(&self, ctx: &EventContext<'_>) -> Option<Event> {
        if let EventContext::Track(track_list) = ctx {
            for (state, handle) in track_list.iter() {
                tracing::error!(
                    "音声トラックエラーが発生しました (uuid={}): status={:?}",
                    handle.uuid(),
                    state.playing
                );
            }
        }
        None
    }
}

struct BotHandler {
    hub: Arc<AudioConsumerHub>,
    params: Arc<SharedParams>,
    discord_cfg: DiscordConfig,
    web_cfg: WebConfig,
    registered_guilds: Mutex<HashSet<GuildId>>,
}

impl BotHandler {
    fn build_commands() -> Vec<CreateCommand> {
        let join_cmd = CreateCommand::new("join")
            .description("VCへ参加し、TASCAM バイノーラル音声の低遅延ステレオ配信を開始します")
            .add_option(
                CreateCommandOption::new(
                    serenity::all::CommandOptionType::Channel,
                    "channel",
                    "参加先のボイスチャンネル（省略時はあなたが現在入っているVC）",
                )
                .channel_types(vec![ChannelType::Voice, ChannelType::Stage])
                .required(false),
            );

        let leave_cmd =
            CreateCommand::new("leave").description("配信を停止してボイスチャンネルから退出します");

        let status_cmd = CreateCommand::new("status")
            .description("現在のオーディオ入力・DSP設定・バッファ遅延ステータスを表示します");

        vec![join_cmd, leave_cmd, status_cmd]
    }

    async fn handle_join(&self, ctx: &serenity::all::Context, cmd: &CommandInteraction) -> String {
        let Some(guild_id) = cmd.guild_id else {
            return "このコマンドはサーバー（Guild）内でのみ使用できます。".to_string();
        };

        // 1. オプション指定があればそのVC、なければコマンド実行者が入っているVCを取得
        let explicit_channel: Option<ChannelId> = cmd
            .data
            .options
            .iter()
            .find(|opt| opt.name == "channel")
            .and_then(|opt| opt.value.as_channel_id());

        let target_channel_id = if let Some(ch) = explicit_channel {
            Some(ch)
        } else {
            // GuildRef は !Send のため await 前にスコープを閉じて ChannelId のみ取り出す
            ctx.cache.guild(guild_id).and_then(|guild| {
                guild
                    .voice_states
                    .get(&cmd.user.id)
                    .and_then(|vs| vs.channel_id)
            })
        };

        let Some(channel_id) = target_channel_id else {
            return "先にボイスチャンネルへ入るか、`/join channel:#VC名` で参加先を指定してください。"
                .to_string();
        };

        let Some(manager) = songbird::get(ctx).await else {
            return "内部エラー: Songbird Voice Manager が初期化されていません。".to_string();
        };

        let call_lock = match manager.join(guild_id, channel_id).await {
            Ok(lock) => lock,
            Err(e) => {
                tracing::error!("VC 参加失敗 (guild={}, ch={}): {:?}", guild_id, channel_id, e);
                return format!("ボイスチャンネルへの接続に失敗しました: `{e}`");
            }
        };

        {
            let mut call = call_lock.lock().await;
            if self.discord_cfg.use_max_bitrate {
                call.set_bitrate(Bitrate::Max);
            } else {
                let bps = (self.discord_cfg.bitrate_kbps.clamp(32, 384) * 1000) as i32;
                call.set_bitrate(Bitrate::Bits(bps));
            }

            let live_input = create_live_songbird_input(Arc::clone(&self.hub));
            let track_handle = call.play_only_input(live_input);
            let _ = track_handle.set_volume(1.0);
            let _ = track_handle.add_event(Event::Track(TrackEvent::Error), TrackErrorLogger);
        }

        self.params.vc_connected.store(true, Ordering::Relaxed);
        let telem = self.params.consume_telemetry();
        let bitrate_desc = if self.discord_cfg.use_max_bitrate {
            "チャンネル上限最大 (Bitrate::Max)".to_string()
        } else {
            format!("{} kbps", self.discord_cfg.bitrate_kbps)
        };

        tracing::info!(
            "Discord VC 配信開始: guild={}, channel={}",
            guild_id,
            channel_id
        );

        format!(
            "🎧 **バイノーラル低遅延配信を開始しました！** (<#{channel_id}>)\n\
             ・入力機材: `{}` ({} Hz / {}ch)\n\
             ・モード: **48kHz Stereo / Opus / DAVE E2EE 対応**\n\
             ・ビットレート: `{}`\n\
             ・Web ミキサー UI: `http://{}`",
            telem.device.input_device_name,
            telem.device.device_sample_rate,
            telem.device.device_channels,
            bitrate_desc,
            self.web_cfg.bind_addr
        )
    }

    async fn handle_leave(&self, ctx: &serenity::all::Context, cmd: &CommandInteraction) -> String {
        let Some(guild_id) = cmd.guild_id else {
            return "このコマンドはサーバー内でのみ使用できます。".to_string();
        };

        let Some(manager) = songbird::get(ctx).await else {
            return "Songbird が初期化されていません。".to_string();
        };

        if manager.get(guild_id).is_some() {
            if let Err(e) = manager.remove(guild_id).await {
                return format!("VC からの退出時にエラーが発生しました: `{e}`");
            }
            self.params.vc_connected.store(false, Ordering::Relaxed);
            tracing::info!("Discord VC から退出しました: guild={}", guild_id);
            "ボイスチャンネルから退出しました。".to_string()
        } else {
            "現在ボイスチャンネルに参加していません。".to_string()
        }
    }

    fn handle_status(&self) -> String {
        let p = self.params.snapshot_params();
        let t = self.params.consume_telemetry();
        let vc_state = if t.vc_connected { "配信中 🟢" } else { "待機中 ⚪" };
        let lr_state = if p.main_spatial_enabled {
            format!(
                "🧭 単一マイク 3D HRTF ({:+.0}° / {:.2}m)",
                t.main_effective_az, p.main_distance_m
            )
        } else if p.swap_lr {
            "生2ch 反転 (R⇄L)".to_string()
        } else {
            "生2ch 通常 (L/R)".to_string()
        };
        let voice_desc = if t.voice_connected {
            format!(
                "`{}` ({:+.0}° / {:.2}m / Gate: `{}`)",
                t.voice_device_name,
                t.voice_effective_az,
                p.voice_distance_m,
                if p.voice_gate_enabled { "ON" } else { "OFF" }
            )
        } else {
            "無効（Web UIから選択可）".to_string()
        };
        let amb_desc = if t.ambience_playing {
            format!("再生中 `{}` ({:+.0}° / {:.2}m)", t.active_ambience_id, t.ambience_effective_az, p.ambience_distance_m)
        } else {
            "停止中".to_string()
        };

        format!(
            "📊 **ASMD マルチトラックステータス ({vc_state})**\n\
             ・メインASMR: `{}` (`{}` / {} Hz / {}ch)\n\
             ・ASMR設定: ゲイン `{:+.1} dB` (Mute: `{}`) | L/R `{}` | 幅 `{:.0}%`\n\
             ・3D Voice: {} | 3D 環境音: {}\n\
             ・ローカット HPF: `{}` (`{:.0} Hz`) | マスター: `{:+.1} dB` | リミッター: `{}` (`{:.1} dB`)\n\
             ・送信バッファ残量: `{:.1} ms` (上限 `{:.0} ms` / ドリフト追従 `{}` 回)\n\
             ・360° Web ミキサー: `http://{}`",
            t.device.input_device_name,
            t.device.host_name,
            t.device.device_sample_rate,
            t.device.device_channels,
            p.gain_db,
            p.mute,
            lr_state,
            p.width * 100.0,
            voice_desc,
            amb_desc,
            if p.hpf_enabled { "ON" } else { "OFF" },
            p.hpf_cutoff_hz,
            p.master_gain_db,
            if p.limiter_enabled { "ON" } else { "OFF" },
            p.limiter_threshold_db,
            t.buffer_fill_ms,
            t.max_buffer_ms,
            t.drift_trim_count,
            self.web_cfg.bind_addr
        )
    }
    async fn ensure_guild_commands(&self, ctx: &serenity::all::Context, guild_id: GuildId, guild_name: Option<&str>) {
        {
            let Ok(mut set) = self.registered_guilds.lock() else {
                return;
            };
            if !set.insert(guild_id) {
                return;
            }
        }

        let label = guild_name
            .map(|n| format!("{} ({})", n, guild_id))
            .unwrap_or_else(|| guild_id.to_string());

        match guild_id.set_commands(&ctx.http, Self::build_commands()).await {
            Ok(_) => {
                tracing::info!("スラッシュコマンド (/join, /leave, /status) を登録しました: サーバー {}", label);
            }
            Err(e) => {
                let app_id = ctx.cache.current_user().id;
                tracing::warn!(
                    "サーバー {} へのスラッシュコマンド登録に失敗しました: {}\n\
                     👉 スコープ `applications.commands` が不足している可能性があります。以下の URL から再招待してください:\n\
                     https://discord.com/oauth2/authorize?client_id={}&permissions=36700160&scope=bot%20applications.commands",
                    label,
                    e,
                    app_id
                );
            }
        }
    }
}

#[async_trait]
impl EventHandler for BotHandler {
    async fn ready(&self, ctx: serenity::all::Context, ready: Ready) {
        let invite_url = format!(
            "https://discord.com/oauth2/authorize?client_id={}&permissions=36700160&scope=bot%20applications.commands",
            ready.user.id
        );
        tracing::info!(
            "Discord Bot ログイン完了: {} ({} サーバーに参加中)",
            ready.user.name,
            ready.guilds.len()
        );
        if ready.guilds.is_empty() {
            tracing::info!("サーバー未参加です。招待 URL: {}", invite_url);
        }

        for guild_status in &ready.guilds {
            self.ensure_guild_commands(&ctx, guild_status.id, None).await;
        }
    }

    async fn guild_create(&self, ctx: serenity::all::Context, guild: Guild, _is_new: Option<bool>) {
        // 起動後に新しく招待されたサーバーやキャッシュ完了サーバーにも確実にスラッシュコマンドを登録
        self.ensure_guild_commands(&ctx, guild.id, Some(&guild.name)).await;
    }

    async fn voice_state_update(
        &self,
        ctx: serenity::all::Context,
        old: Option<VoiceState>,
        new: VoiceState,
    ) {
        // Bot 自身が VC から切断・キックされた場合にステータスフラグを同期
        let bot_id = ctx.cache.current_user().id;
        if new.user_id == bot_id && new.channel_id.is_none() && old.is_some() {
            self.params.vc_connected.store(false, Ordering::Relaxed);
            if let Some(gid) = new.guild_id {
                if let Some(manager) = songbird::get(&ctx).await {
                    let _ = manager.remove(gid).await;
                }
            }
            tracing::info!("Bot がボイスチャンネルから切断されました");
        }
    }

    async fn interaction_create(&self, ctx: serenity::all::Context, interaction: Interaction) {
        let Interaction::Command(cmd) = interaction else {
            return;
        };

        // /join は VC ハンドシェイク（最大数秒）を伴うため先に defer 応答して 3秒タイムアウトを防止
        if cmd.data.name == "join" {
            let _ = cmd.defer(&ctx.http).await;
            let reply_text = self.handle_join(&ctx, &cmd).await;
            let _ = cmd
                .edit_response(
                    &ctx.http,
                    serenity::all::EditInteractionResponse::new().content(reply_text),
                )
                .await;
            return;
        }

        let content = match cmd.data.name.as_str() {
            "leave" => self.handle_leave(&ctx, &cmd).await,
            "status" => self.handle_status(),
            _ => "未対応のコマンドです。".to_string(),
        };

        let msg = CreateInteractionResponseMessage::new().content(content);
        let _ = cmd
            .create_response(&ctx.http, CreateInteractionResponse::Message(msg))
            .await;
    }
}

/// Songbird (MixMode::Stereo + DAVE E2EE) を組み込んだ Discord Bot クライアントを構築・起動する
pub async fn run_discord_bot(
    token: String,
    discord_cfg: DiscordConfig,
    web_cfg: WebConfig,
    hub: Arc<AudioConsumerHub>,
    params: Arc<SharedParams>,
) -> Result<()> {
    let intents = GatewayIntents::GUILDS | GatewayIntents::GUILD_VOICE_STATES;

    // モノラル化を完全防止するため MixMode::Stereo を明示指定
    let songbird_config = SongbirdConfig::default().mix_mode(MixMode::Stereo);

    let handler = BotHandler {
        hub,
        params,
        discord_cfg,
        web_cfg,
        registered_guilds: Mutex::new(HashSet::new()),
    };

    let mut client = Client::builder(token, intents)
        .event_handler(handler)
        .register_songbird_from_config(songbird_config)
        .await
        .context("Discord クライアントの初期化に失敗しました（DISCORD_TOKEN を確認してください）")?;

    tokio::select! {
        res = client.start() => {
            res.context("Discord クライアントがエラーで終了しました")?;
        }
        _ = tokio::signal::ctrl_c() => {
            tracing::info!("Ctrl+C を受信しました。Discord VC をクリーンアップして終了します...");
            client.shard_manager.shutdown_all().await;
        }
    }

    Ok(())
}
