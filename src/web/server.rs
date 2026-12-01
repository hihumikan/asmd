use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use axum::body::Bytes;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{DefaultBodyLimit, Query, State};
use axum::http::StatusCode;
use axum::response::{Html, IntoResponse};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;

use crate::audio::device::list_input_device_names;
use crate::audio::sfx::{SfxClipInfo, SfxController, SfxSlotKind};
use crate::audio::voice::VoiceController;
use crate::dsp::params::{DspParamPatch, DspParamSnapshot, SharedParams, TelemetrySnapshot};

/// 実行ファイル単体で配布できるよう HTML をバイナリ内に埋め込む
const INDEX_HTML: &str = include_str!("../../assets/index.html");

#[derive(Clone)]
struct WebState {
    params: Arc<SharedParams>,
    voice_ctrl: Arc<VoiceController>,
    sfx_ctrl: Arc<SfxController>,
    param_tx: broadcast::Sender<DspParamSnapshot>,
}

#[derive(Serialize)]
struct WsPayload {
    #[serde(rename = "type")]
    msg_type: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    params: Option<DspParamSnapshot>,
    #[serde(skip_serializing_if = "Option::is_none")]
    telemetry: Option<TelemetrySnapshot>,
    #[serde(skip_serializing_if = "Option::is_none")]
    input_devices: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sfx_clips: Option<Vec<SfxClipInfo>>,
}

#[derive(Deserialize)]
struct VoiceDeviceReq {
    device: String,
}

#[derive(Serialize)]
struct ApiActionResp {
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sfx_clips: Option<Vec<SfxClipInfo>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    input_devices: Option<Vec<String>>,
}

#[derive(Deserialize)]
struct SfxPlayReq {
    slot: SfxSlotKind,
    id: String,
    looped: Option<bool>,
}

#[derive(Deserialize)]
struct SfxStopReq {
    slot: SfxSlotKind,
}

#[derive(Deserialize)]
struct SfxUploadQuery {
    name: Option<String>,
}

/// 内蔵 Web ミキサー UI サーバーをバックグラウンド起動する
pub async fn spawn_web_server(
    bind_addr: String,
    params: Arc<SharedParams>,
    voice_ctrl: Arc<VoiceController>,
    sfx_ctrl: Arc<SfxController>,
) -> Result<()> {
    let (param_tx, _) = broadcast::channel::<DspParamSnapshot>(64);
    let app_state = WebState {
        params,
        voice_ctrl,
        sfx_ctrl,
        param_tx,
    };

    let app = Router::new()
        .route("/", get(index_handler))
        .route("/api/state", get(get_state_handler))
        .route("/api/params", post(post_params_handler))
        .route("/api/devices", get(get_devices_handler))
        .route("/api/voice-device", post(post_voice_device_handler))
        .route("/api/sfx", get(get_sfx_handler))
        .route("/api/sfx/rescan", post(post_sfx_rescan_handler))
        .route("/api/sfx/play", post(post_sfx_play_handler))
        .route("/api/sfx/stop", post(post_sfx_stop_handler))
        .route(
            "/api/sfx/upload",
            post(post_sfx_upload_handler).layer(DefaultBodyLimit::max(64 * 1024 * 1024)),
        )
        .route("/ws", get(ws_handler))
        .with_state(app_state);

    let listener = tokio::net::TcpListener::bind(&bind_addr)
        .await
        .with_context(|| {
            format!(
                "Web ミキサーサーバーのポート待受に失敗しました ({})。既に起動中でないか確認してください。",
                bind_addr
            )
        })?;

    tracing::info!("Web ミキサー UI を起動しました -> http://{}", bind_addr);

    tokio::spawn(async move {
        if let Err(e) = axum::serve(listener, app).await {
            tracing::error!("Web サーバーエラー: {e}");
        }
    });

    Ok(())
}

async fn index_handler() -> Html<&'static str> {
    Html(INDEX_HTML)
}

async fn get_state_handler(State(state): State<WebState>) -> impl IntoResponse {
    let devices = tokio::task::spawn_blocking(list_input_device_names)
        .await
        .unwrap_or_default();

    Json(WsPayload {
        msg_type: "init",
        params: Some(state.params.snapshot_params()),
        telemetry: Some(state.params.consume_telemetry()),
        input_devices: Some(devices),
        sfx_clips: Some(state.sfx_ctrl.list_clips()),
    })
}

async fn post_params_handler(
    State(state): State<WebState>,
    Json(patch): Json<DspParamPatch>,
) -> impl IntoResponse {
    state.params.apply_patch(&patch);
    let updated = state.params.snapshot_params();
    let _ = state.param_tx.send(updated.clone());
    Json(updated)
}

async fn get_devices_handler() -> impl IntoResponse {
    let devices = tokio::task::spawn_blocking(list_input_device_names)
        .await
        .unwrap_or_default();
    Json(ApiActionResp {
        ok: true,
        message: None,
        sfx_clips: None,
        input_devices: Some(devices),
    })
}

async fn post_voice_device_handler(
    State(state): State<WebState>,
    Json(req): Json<VoiceDeviceReq>,
) -> impl IntoResponse {
    let vc = Arc::clone(&state.voice_ctrl);
    let target = req.device.clone();
    let res = tokio::task::spawn_blocking(move || vc.switch_device(&target)).await;

    match res {
        Ok(Ok(Some(active))) => (
            StatusCode::OK,
            Json(ApiActionResp {
                ok: true,
                message: Some(format!("トーク用マイクを接続しました: {active}")),
                sfx_clips: None,
                input_devices: None,
            }),
        ),
        Ok(Ok(None)) => (
            StatusCode::OK,
            Json(ApiActionResp {
                ok: true,
                message: Some("トーク用マイクを無効化しました".to_string()),
                sfx_clips: None,
                input_devices: None,
            }),
        ),
        Ok(Err(e)) => (
            StatusCode::BAD_REQUEST,
            Json(ApiActionResp {
                ok: false,
                message: Some(e.to_string()),
                sfx_clips: None,
                input_devices: None,
            }),
        ),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ApiActionResp {
                ok: false,
                message: Some(format!("内部タスクエラー: {e}")),
                sfx_clips: None,
                input_devices: None,
            }),
        ),
    }
}

async fn get_sfx_handler(State(state): State<WebState>) -> impl IntoResponse {
    Json(ApiActionResp {
        ok: true,
        message: None,
        sfx_clips: Some(state.sfx_ctrl.list_clips()),
        input_devices: None,
    })
}

async fn post_sfx_rescan_handler(State(state): State<WebState>) -> impl IntoResponse {
    let sc = Arc::clone(&state.sfx_ctrl);
    match tokio::task::spawn_blocking(move || sc.rescan_directory()).await {
        Ok(Ok(clips)) => (
            StatusCode::OK,
            Json(ApiActionResp {
                ok: true,
                message: Some(format!("{} 件の音源を読み込みました", clips.len())),
                sfx_clips: Some(clips),
                input_devices: None,
            }),
        ),
        Ok(Err(e)) => (
            StatusCode::BAD_REQUEST,
            Json(ApiActionResp {
                ok: false,
                message: Some(e.to_string()),
                sfx_clips: None,
                input_devices: None,
            }),
        ),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ApiActionResp {
                ok: false,
                message: Some(format!("内部エラー: {e}")),
                sfx_clips: None,
                input_devices: None,
            }),
        ),
    }
}

async fn post_sfx_play_handler(
    State(state): State<WebState>,
    Json(req): Json<SfxPlayReq>,
) -> impl IntoResponse {
    match state.sfx_ctrl.play(req.slot, &req.id, req.looped) {
        Ok(()) => (
            StatusCode::OK,
            Json(ApiActionResp {
                ok: true,
                message: None,
                sfx_clips: None,
                input_devices: None,
            }),
        ),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(ApiActionResp {
                ok: false,
                message: Some(e.to_string()),
                sfx_clips: None,
                input_devices: None,
            }),
        ),
    }
}

async fn post_sfx_stop_handler(
    State(state): State<WebState>,
    Json(req): Json<SfxStopReq>,
) -> impl IntoResponse {
    state.sfx_ctrl.stop(req.slot);
    Json(ApiActionResp {
        ok: true,
        message: None,
        sfx_clips: None,
        input_devices: None,
    })
}

async fn post_sfx_upload_handler(
    State(state): State<WebState>,
    Query(query): Query<SfxUploadQuery>,
    body: Bytes,
) -> impl IntoResponse {
    let file_name = query
        .name
        .unwrap_or_else(|| "uploaded_sound.wav".to_string());
    let sc = Arc::clone(&state.sfx_ctrl);
    let raw_vec = body.to_vec();

    match tokio::task::spawn_blocking(move || {
        let info = sc.import_uploaded_bytes(&file_name, raw_vec)?;
        Ok::<_, anyhow::Error>((info, sc.list_clips()))
    })
    .await
    {
        Ok(Ok((info, all_clips))) => (
            StatusCode::OK,
            Json(ApiActionResp {
                ok: true,
                message: Some(format!(
                    "音源 '{}' ({:.1}秒) を追加しました",
                    info.name, info.duration_sec
                )),
                sfx_clips: Some(all_clips),
                input_devices: None,
            }),
        ),
        Ok(Err(e)) => (
            StatusCode::BAD_REQUEST,
            Json(ApiActionResp {
                ok: false,
                message: Some(e.to_string()),
                sfx_clips: None,
                input_devices: None,
            }),
        ),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ApiActionResp {
                ok: false,
                message: Some(format!("内部エラー: {e}")),
                sfx_clips: None,
                input_devices: None,
            }),
        ),
    }
}

async fn ws_handler(ws: WebSocketUpgrade, State(state): State<WebState>) -> impl IntoResponse {
    ws.on_upgrade(move |socket| handle_ws_client(socket, state))
}

async fn handle_ws_client(mut socket: WebSocket, state: WebState) {
    let mut param_rx = state.param_tx.subscribe();

    let devices = tokio::task::spawn_blocking(list_input_device_names)
        .await
        .unwrap_or_default();

    // 初回接続時に現在の全パラメータ＋テレメトリ＋デバイス一覧＋SFX一覧を送信
    let init_payload = WsPayload {
        msg_type: "init",
        params: Some(state.params.snapshot_params()),
        telemetry: Some(state.params.consume_telemetry()),
        input_devices: Some(devices),
        sfx_clips: Some(state.sfx_ctrl.list_clips()),
    };
    if let Ok(json) = serde_json::to_string(&init_payload) {
        if socket.send(Message::Text(json.into())).await.is_err() {
            return;
        }
    }

    // 約 30fps (33ms) 周期でレベルメーター・3D実効角度・遅延メトリクスをプッシュ配信
    let mut ticker = tokio::time::interval(Duration::from_millis(33));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            _ = ticker.tick() => {
                let msg = WsPayload {
                    msg_type: "telemetry",
                    params: None,
                    telemetry: Some(state.params.consume_telemetry()),
                    input_devices: None,
                    sfx_clips: None,
                };
                if let Ok(json) = serde_json::to_string(&msg) {
                    if socket.send(Message::Text(json.into())).await.is_err() {
                        break;
                    }
                }
            }
            Ok(updated_params) = param_rx.recv() => {
                let msg = WsPayload {
                    msg_type: "params",
                    params: Some(updated_params),
                    telemetry: None,
                    input_devices: None,
                    sfx_clips: None,
                };
                if let Ok(json) = serde_json::to_string(&msg) {
                    if socket.send(Message::Text(json.into())).await.is_err() {
                        break;
                    }
                }
            }
            incoming = socket.recv() => {
                match incoming {
                    Some(Ok(Message::Text(txt))) => {
                        let raw: &str = &txt;
                        if let Ok(patch) = serde_json::from_str::<DspParamPatch>(raw) {
                            state.params.apply_patch(&patch);
                            let snap = state.params.snapshot_params();
                            let _ = state.param_tx.send(snap);
                        }
                    }
                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => {
                        break;
                    }
                    _ => {}
                }
            }
        }
    }
}
