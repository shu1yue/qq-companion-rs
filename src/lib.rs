pub mod buffer;
pub mod config;
pub mod formatter;
pub mod image_gen;
pub mod jev;
pub mod media;
pub mod models;
pub mod net;
pub mod normalizer;
pub mod policy;
pub mod prompts;
pub mod service;
pub mod store;
pub mod tts;
pub mod util;
pub mod vcp;
pub mod video;
pub mod web_search;
pub mod ws;

use crate::service::BridgeService;
use axum::extract::ws::{Message as WsMessage, WebSocket, WebSocketUpgrade};
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;
use tracing::{info, warn};

const WS_OUTBOUND_QUEUE_CAPACITY: usize = 256;
const WS_MAX_MESSAGE_BYTES: usize = 4 * 1024 * 1024;
const WS_MAX_FRAME_BYTES: usize = 2 * 1024 * 1024;

#[derive(Debug, Deserialize, Default)]
pub struct AuthQuery {
    pub access_token: Option<String>,
}

pub fn build_router(svc: BridgeService) -> Router {
    let ws_path = svc.cfg.onebot_ws_path.clone();
    Router::new()
        .route(&ws_path, get(onebot_ws_handler))
        .route("/healthz", get(healthz_handler))
        .route("/metrics", get(metrics_handler))
        .with_state(svc)
}

fn verify_token(headers: &HeaderMap, query: &AuthQuery, expected: &str) -> bool {
    if let Some(auth_val) = headers.get("authorization").and_then(|v| v.to_str().ok()) {
        let trimmed = auth_val.trim();
        for prefix in ["Bearer ", "bearer ", "Token ", "token "] {
            if let Some(tok) = trimmed.strip_prefix(prefix) {
                return constant_time_eq(tok.trim().as_bytes(), expected.as_bytes());
            }
        }
    }
    if let Some(q_tok) = query.access_token.as_deref() {
        return constant_time_eq(q_tok.trim().as_bytes(), expected.as_bytes());
    }
    false
}

/// 先做固定 32 字节 SHA-256 摘要再常时间按位比对，杜绝长度旁路时序泄露。
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let da = Sha256::digest(a);
    let db = Sha256::digest(b);
    let mut diff = 0u8;
    for (&x, &y) in da.iter().zip(db.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

async fn onebot_ws_handler(
    ws: WebSocketUpgrade,
    headers: HeaderMap,
    Query(query): Query<AuthQuery>,
    State(svc): State<BridgeService>,
) -> Response {
    if !verify_token(&headers, &query, &svc.cfg.onebot_token) {
        warn!("拦截到未授权的 OneBot WebSocket 接入请求");
        return (StatusCode::UNAUTHORIZED, "Unauthorized OneBot token").into_response();
    }

    ws.max_message_size(WS_MAX_MESSAGE_BYTES)
        .max_frame_size(WS_MAX_FRAME_BYTES)
        .on_upgrade(move |socket| handle_ws_connection(socket, svc))
}

async fn handle_ws_connection(socket: WebSocket, svc: BridgeService) {
    let (mut ws_sink, mut ws_stream) = socket.split();
    let (tx, mut rx) = mpsc::channel::<String>(WS_OUTBOUND_QUEUE_CAPACITY);

    let (conn_id, mut kicked_rx) = svc.ws_hub.register_connection(tx, svc.now_ts());
    info!(conn_id = conn_id, "NapCat OneBot 反向 WebSocket 已建立连接");

    let mut send_task = tokio::spawn(async move {
        while let Some(outbound_json) = rx.recv().await {
            if ws_sink.send(WsMessage::Text(outbound_json)).await.is_err() {
                break;
            }
        }
    });

    let mut shutdown_rx = svc.subscribe_shutdown();
    loop {
        if *shutdown_rx.borrow() {
            break;
        }
        let next_frame = tokio::select! {
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    info!(conn_id = conn_id, "收到停机广播，主动关闭 NapCat WebSocket 连接");
                    break;
                }
                continue;
            }
            _ = &mut kicked_rx => {
                info!(conn_id = conn_id, "检测到新连接接管，立刻回收旧 NapCat WebSocket 连接");
                break;
            }
            _ = &mut send_task => {
                warn!(conn_id = conn_id, "WebSocket 写端已退出，主动关闭半死连接");
                break;
            }
            res = tokio::time::timeout(std::time::Duration::from_secs(120), ws_stream.next()) => res,
        };
        let Ok(Some(Ok(frame))) = next_frame else {
            break;
        };
        match frame {
            WsMessage::Text(txt) => svc.handle_raw_ws_frame(txt.to_string()),
            WsMessage::Binary(bin) => {
                if let Ok(txt) = String::from_utf8(bin.to_vec()) {
                    svc.handle_raw_ws_frame(txt);
                }
            }
            WsMessage::Ping(_) | WsMessage::Pong(_) => {
                svc.ws_hub.touch_heartbeat(svc.now_ts());
            }
            WsMessage::Close(_) => break,
        }
    }

    svc.ws_hub.unregister_connection(conn_id);
    send_task.abort();
    info!(conn_id = conn_id, "NapCat OneBot WebSocket 连接已断开，等待自动重连");
}

async fn healthz_handler(State(svc): State<BridgeService>) -> impl IntoResponse {
    let now = svc.now_ts();
    let last_seen = svc.ws_hub.last_seen_ts();
    let fresh = svc.ws_hub.is_connected() && (last_seen <= 0 || now - last_seen <= 120);
    Json(json!({
        "status": "ok",
        "version": env!("CARGO_PKG_VERSION"),
        "napcat_ws_connected": fresh,
        "napcat_last_seen_ts": last_seen,
    }))
}

async fn metrics_handler(
    headers: HeaderMap,
    Query(query): Query<AuthQuery>,
    State(svc): State<BridgeService>,
) -> Response {
    if !verify_token(&headers, &query, &svc.cfg.onebot_token) {
        return (StatusCode::UNAUTHORIZED, "Unauthorized").into_response();
    }
    match svc.store.metrics_snapshot(svc.now_ts()) {
        Ok(snap) => Json(snap).into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": err.to_string() })),
        )
            .into_response(),
    }
}
