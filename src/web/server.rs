use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::State;
use axum::response::{Html, IntoResponse};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Serialize;
use tokio::sync::broadcast;

use crate::dsp::params::{DspParamPatch, DspParamSnapshot, SharedParams, TelemetrySnapshot};

/// 実行ファイル単体で配布できるよう HTML をバイナリ内に埋め込む
const INDEX_HTML: &str = include_str!("../../assets/index.html");

#[derive(Clone)]
struct WebState {
    params: Arc<SharedParams>,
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
}

/// 内蔵 Web ミキサー UI サーバーをバックグラウンド起動する
pub async fn spawn_web_server(bind_addr: String, params: Arc<SharedParams>) -> Result<()> {
    let (param_tx, _) = broadcast::channel::<DspParamSnapshot>(32);
    let app_state = WebState { params, param_tx };

    let app = Router::new()
        .route("/", get(index_handler))
        .route("/api/state", get(get_state_handler))
        .route("/api/params", post(post_params_handler))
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
    Json(WsPayload {
        msg_type: "init",
        params: Some(state.params.snapshot_params()),
        telemetry: Some(state.params.consume_telemetry()),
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

async fn ws_handler(
    ws: WebSocketUpgrade,
    State(state): State<WebState>,
) -> impl IntoResponse {
    ws.on_upgrade(move |socket| handle_ws_client(socket, state))
}

async fn handle_ws_client(mut socket: WebSocket, state: WebState) {
    let mut param_rx = state.param_tx.subscribe();

    // 初回接続時に現在の全パラメータ＋テレメトリを送信
    let init_payload = WsPayload {
        msg_type: "init",
        params: Some(state.params.snapshot_params()),
        telemetry: Some(state.params.consume_telemetry()),
    };
    if let Ok(json) = serde_json::to_string(&init_payload) {
        if socket.send(Message::Text(json.into())).await.is_err() {
            return;
        }
    }

    // 約 30fps (33ms) 周期でレベルメーターと遅延メトリクスをプッシュ配信
    let mut ticker = tokio::time::interval(Duration::from_millis(33));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            _ = ticker.tick() => {
                let msg = WsPayload {
                    msg_type: "telemetry",
                    params: None,
                    telemetry: Some(state.params.consume_telemetry()),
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
