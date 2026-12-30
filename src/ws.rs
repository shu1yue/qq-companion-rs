use crate::models::Scene;
use crate::util::lock_unpoisoned;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use thiserror::Error;
use tokio::sync::{mpsc, oneshot};
use uuid::Uuid;

#[derive(Debug, Error)]
pub enum WsDispatchError {
    #[error("NapCat WebSocket 当前不在线")]
    NotConnected,
    #[error("发送 WebSocket 帧失败或队列已满")]
    ChannelClosed,
    #[error("等待回执期间 WebSocket 连接已断开")]
    ConnectionDropped,
    #[error("等待 NapCat 发送回执超时")]
    AckTimeout,
    #[error("NapCat 返回调用失败 (status={status}, retcode={retcode})")]
    OneBotRejected { status: String, retcode: i64 },
}

#[derive(Debug, Clone)]
pub struct ActionAck {
    pub status: String,
    pub retcode: i64,
    pub message_id: Option<String>,
    pub data: Option<Value>,
}

struct ActiveConnection {
    conn_id: u64,
    tx: mpsc::Sender<String>,
    kick_tx: Option<oneshot::Sender<()>>,
}

type PendingAckMap = Arc<Mutex<HashMap<String, (u64, oneshot::Sender<ActionAck>)>>>;

#[derive(Clone)]
pub struct WsHub {
    connected: Arc<AtomicBool>,
    last_seen_ts: Arc<AtomicI64>,
    sender_slot: Arc<Mutex<Option<ActiveConnection>>>,
    conn_seq: Arc<Mutex<u64>>,
    pending_acks: PendingAckMap,
}

impl Default for WsHub {
    fn default() -> Self {
        Self::new()
    }
}

impl WsHub {
    pub fn new() -> Self {
        Self {
            connected: Arc::new(AtomicBool::new(false)),
            last_seen_ts: Arc::new(AtomicI64::new(0)),
            sender_slot: Arc::new(Mutex::new(None)),
            conn_seq: Arc::new(Mutex::new(0)),
            pending_acks: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// 注册新的 NapCat 反向 WS 连接；若存在旧幽灵连接，立刻触发旧连接退出信号并快速释放未完成回执。
    pub fn register_connection(
        &self,
        tx: mpsc::Sender<String>,
        now_ts: i64,
    ) -> (u64, oneshot::Receiver<()>) {
        let mut seq_guard = lock_unpoisoned(&self.conn_seq);
        *seq_guard += 1;
        let conn_id = *seq_guard;
        drop(seq_guard);

        let (kick_tx, kick_rx) = oneshot::channel();
        let old = {
            let mut slot = lock_unpoisoned(&self.sender_slot);
            let prev = slot.replace(ActiveConnection {
                conn_id,
                tx,
                kick_tx: Some(kick_tx),
            });
            self.connected.store(true, Ordering::SeqCst);
            self.last_seen_ts.store(now_ts, Ordering::SeqCst);
            prev
        };
        if let Some(mut prev_conn) = old {
            if let Some(prev_kick) = prev_conn.kick_tx.take() {
                let _ = prev_kick.send(());
            }
            self.drain_pending_acks_for_conn(prev_conn.conn_id);
        }
        (conn_id, kick_rx)
    }

    pub fn unregister_connection(&self, conn_id: u64) {
        {
            let mut slot = lock_unpoisoned(&self.sender_slot);
            if matches!(slot.as_ref(), Some(active) if active.conn_id == conn_id) {
                *slot = None;
                self.connected.store(false, Ordering::SeqCst);
            }
        }
        // 无论是否已被新连接踢下线，均彻底清理该 conn_id 残留的 pending_acks，避免调用方白等满 ack_timeout
        self.drain_pending_acks_for_conn(conn_id);
    }

    fn drain_pending_acks_for_conn(&self, conn_id: u64) {
        let mut pending = lock_unpoisoned(&self.pending_acks);
        pending.retain(|_, (cid, _)| *cid != conn_id);
    }

    pub fn touch_heartbeat(&self, now_ts: i64) {
        self.last_seen_ts.store(now_ts, Ordering::SeqCst);
    }

    pub fn is_connected(&self) -> bool {
        self.connected.load(Ordering::SeqCst)
    }

    pub fn last_seen_ts(&self) -> i64 {
        self.last_seen_ts.load(Ordering::SeqCst)
    }

    pub fn resolve_echo(
        &self,
        echo: &str,
        status: String,
        retcode: i64,
        message_id: Option<String>,
        data: Option<Value>,
    ) {
        let tx = lock_unpoisoned(&self.pending_acks).remove(echo);
        if let Some((_, waiter)) = tx {
            let _ = waiter.send(ActionAck {
                status,
                retcode,
                message_id,
                data,
            });
        }
    }

    pub async fn call_action(
        &self,
        action: &str,
        params: Value,
        ack_timeout: Duration,
    ) -> Result<ActionAck, WsDispatchError> {
        let echo = format!("bridge-{}", Uuid::new_v4());
        let (ack_tx, ack_rx) = oneshot::channel();
        // 按固定锁序 sender_slot -> pending_acks 原子登记，消除切链瞬间的 TOCTOU 窗口
        let tx = {
            let slot = lock_unpoisoned(&self.sender_slot);
            let active = slot.as_ref().ok_or(WsDispatchError::NotConnected)?;
            lock_unpoisoned(&self.pending_acks).insert(echo.clone(), (active.conn_id, ack_tx));
            active.tx.clone()
        };

        let frame = json!({
            "action": action,
            "params": params,
            "echo": echo,
        });

        let send_res = tokio::time::timeout(Duration::from_secs(2), tx.send(frame.to_string())).await;
        if !matches!(send_res, Ok(Ok(()))) {
            lock_unpoisoned(&self.pending_acks).remove(&echo);
            return Err(WsDispatchError::ChannelClosed);
        }

        match tokio::time::timeout(ack_timeout, ack_rx).await {
            Ok(Ok(ack)) => {
                if ack.status == "ok" || ack.retcode == 0 {
                    Ok(ack)
                } else {
                    Err(WsDispatchError::OneBotRejected {
                        status: ack.status,
                        retcode: ack.retcode,
                    })
                }
            }
            Ok(Err(_)) => {
                lock_unpoisoned(&self.pending_acks).remove(&echo);
                Err(WsDispatchError::ConnectionDropped)
            }
            Err(_) => {
                lock_unpoisoned(&self.pending_acks).remove(&echo);
                Err(WsDispatchError::AckTimeout)
            }
        }
    }

    pub async fn send_text_message(
        &self,
        scene: Scene,
        target_id: &str,
        text: &str,
        ack_timeout: Duration,
    ) -> Result<Option<String>, WsDispatchError> {
        self.send_text_message_with_reply(scene, target_id, text, None, ack_timeout)
            .await
    }

    pub async fn send_text_message_with_reply(
        &self,
        scene: Scene,
        target_id: &str,
        text: &str,
        reply_to_msg_id: Option<&str>,
        ack_timeout: Duration,
    ) -> Result<Option<String>, WsDispatchError> {
        let id_val = parse_numeric_or_str(target_id);
        let mut segments = Vec::with_capacity(2);
        if scene == Scene::Group {
            if let Some(rid) = reply_to_msg_id.map(str::trim).filter(|s| !s.is_empty()) {
                segments.push(json!({ "type": "reply", "data": { "id": rid } }));
            }
        }
        segments.push(json!({ "type": "text", "data": { "text": text } }));
        let (action, params) = match scene {
            Scene::Private => (
                "send_private_msg",
                json!({
                    "user_id": id_val,
                    "message": segments
                }),
            ),
            Scene::Group => (
                "send_group_msg",
                json!({
                    "group_id": id_val,
                    "message": segments
                }),
            ),
        };
        let ack = self.call_action(action, params, ack_timeout).await?;
        Ok(ack.message_id)
    }

    pub async fn send_record_message(
        &self,
        scene: Scene,
        target_id: &str,
        file_uri: &str,
        ack_timeout: Duration,
    ) -> Result<Option<String>, WsDispatchError> {
        let id_val = parse_numeric_or_str(target_id);
        let (action, params) = match scene {
            Scene::Private => (
                "send_private_msg",
                json!({
                    "user_id": id_val,
                    "message": [
                        { "type": "record", "data": { "file": file_uri } }
                    ]
                }),
            ),
            Scene::Group => (
                "send_group_msg",
                json!({
                    "group_id": id_val,
                    "message": [
                        { "type": "record", "data": { "file": file_uri } }
                    ]
                }),
            ),
        };
        let ack = self.call_action(action, params, ack_timeout).await?;
        Ok(ack.message_id)
    }

    pub async fn send_image_message(
        &self,
        scene: Scene,
        target_id: &str,
        file_uri: &str,
        ack_timeout: Duration,
    ) -> Result<Option<String>, WsDispatchError> {
        let id_val = parse_numeric_or_str(target_id);
        let (action, params) = match scene {
            Scene::Private => (
                "send_private_msg",
                json!({
                    "user_id": id_val,
                    "message": [
                        { "type": "image", "data": { "file": file_uri } }
                    ]
                }),
            ),
            Scene::Group => (
                "send_group_msg",
                json!({
                    "group_id": id_val,
                    "message": [
                        { "type": "image", "data": { "file": file_uri } }
                    ]
                }),
            ),
        };
        let ack = self.call_action(action, params, ack_timeout).await?;
        Ok(ack.message_id)
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn send_forward_message(
        &self,
        scene: Scene,
        target_id: &str,
        bot_qq: &str,
        bot_name: &str,
        nodes: &[String],
        preview_line: &str,
        ack_timeout: Duration,
    ) -> Result<Option<String>, WsDispatchError> {
        let id_val = parse_numeric_or_str(target_id);
        let forward_nodes: Vec<Value> = nodes
            .iter()
            .filter(|s| !s.trim().is_empty())
            .map(|chunk| {
                json!({
                    "type": "node",
                    "data": {
                        "user_id": bot_qq,
                        "nickname": bot_name,
                        "content": [
                            { "type": "text", "data": { "text": chunk } }
                        ]
                    }
                })
            })
            .collect();

        let summary = format!("共 {} 条，点击展开查看完整内容", forward_nodes.len());
        let prompt = format!("[聊天记录] {preview_line}");
        let news = json!([{ "text": format!("{bot_name}: {preview_line}") }]);

        let (action, params) = match scene {
            Scene::Private => (
                "send_private_forward_msg",
                json!({
                    "user_id": id_val,
                    "messages": forward_nodes,
                    "source": format!("{bot_name}的详细回复"),
                    "summary": summary,
                    "prompt": prompt,
                    "news": news,
                }),
            ),
            Scene::Group => (
                "send_group_forward_msg",
                json!({
                    "group_id": id_val,
                    "messages": forward_nodes,
                    "source": format!("{bot_name}的详细回复"),
                    "summary": summary,
                    "prompt": prompt,
                    "news": news,
                }),
            ),
        };

        let ack = self.call_action(action, params, ack_timeout).await?;
        Ok(ack.message_id)
    }

    pub async fn get_image_info(
        &self,
        file: &str,
        ack_timeout: Duration,
    ) -> Result<Option<Value>, WsDispatchError> {
        let ack = self
            .call_action("get_image", json!({ "file": file }), ack_timeout)
            .await?;
        Ok(ack.data)
    }

    /// OneBot 11 `get_msg` 兜底查询：当群友引用了早于内存缓冲的历史消息时，直接向 NapCat 拉取原消息文本与图片。
    pub async fn get_msg(
        &self,
        message_id: &str,
        ack_timeout: Duration,
    ) -> Result<Option<Value>, WsDispatchError> {
        let id_val = match message_id.parse::<i64>() {
            Ok(num) => json!(num),
            Err(_) => json!(message_id),
        };
        let ack = self
            .call_action("get_msg", json!({ "message_id": id_val }), ack_timeout)
            .await?;
        Ok(ack.data)
    }

    pub async fn fetch_ptt_text(
        &self,
        message_id: &str,
        ack_timeout: Duration,
    ) -> Result<Option<String>, WsDispatchError> {
        let id_val = match message_id.parse::<i64>() {
            Ok(num) => json!(num),
            Err(_) => json!(message_id),
        };
        let ack = self
            .call_action("fetch_ptt_text", json!({ "message_id": id_val }), ack_timeout)
            .await?;
        Ok(ack
            .data
            .as_ref()
            .and_then(|d| d.get("text"))
            .and_then(|t| t.as_str())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty()))
    }

    /// OneBot 11 `get_record`：让 NapCat 将 QQ 语音条（AMR/SILK）转码为 mp3/wav 并直接返回 base64 原声，
    /// 供原生音频模型（Omni）做听歌识曲、外语/方言听辨与语气识别；硬顶限制 <= 7 MB base64 防内存膨胀。
    pub async fn get_record_base64(
        &self,
        file: &str,
        out_format: &str,
        ack_timeout: Duration,
    ) -> Result<Option<String>, WsDispatchError> {
        const MAX_RECORD_BASE64_BYTES: usize = 7 * 1024 * 1024;
        let ack = self
            .call_action(
                "get_record",
                json!({ "file": file, "out_format": out_format }),
                ack_timeout,
            )
            .await?;
        let raw_b64 = ack
            .data
            .as_ref()
            .and_then(|d| d.get("base64"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let Some(b64) = raw_b64 else {
            return Ok(None);
        };
        if b64.len() > MAX_RECORD_BASE64_BYTES {
            return Err(WsDispatchError::OneBotRejected {
                status: format!("record_too_large:{}B", b64.len()),
                retcode: -1,
            });
        }
        Ok(Some(b64.to_string()))
    }

    pub async fn fetch_forward_nodes(
        &self,
        forward_id: &str,
        ack_timeout: Duration,
    ) -> Result<Option<Vec<Value>>, WsDispatchError> {
        let ack = self
            .call_action(
                "get_forward_msg",
                json!({ "message_id": forward_id, "id": forward_id }),
                ack_timeout,
            )
            .await?;
        Ok(ack
            .data
            .as_ref()
            .and_then(|d| {
                d.get("messages")
                    .or_else(|| d.get("message"))
                    .and_then(|m| m.as_array())
            })
            .cloned()
            .filter(|arr| !arr.is_empty()))
    }
}

fn parse_numeric_or_str(target_id: &str) -> Value {
    match target_id.parse::<u64>() {
        Ok(num) => json!(num),
        Err(_) => json!(target_id),
    }
}
