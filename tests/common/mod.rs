#![allow(dead_code)]

use axum::extract::State;
use axum::http::header;
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::{SinkExt, StreamExt};
use qq_companion_rs::build_router;
use qq_companion_rs::config::{BridgeConfig, CacheMode};
use qq_companion_rs::service::BridgeService;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tempfile::TempDir;
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message as TungsteniteMsg;

/// 最小合法 1x1 PNG 二进制（67 字节）
pub const MINI_PNG: &[u8] = &[
    0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, b'I', b'H', b'D',
    b'R', 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90,
    0x77, 0x53, 0xDE, 0x00, 0x00, 0x00, 0x0C, b'I', b'D', b'A', b'T', 0x08, 0xD7, 0x63, 0xF8,
    0xCF, 0xC0, 0x00, 0x00, 0x03, 0x01, 0x01, 0x00, 0x18, 0xDD, 0x8D, 0xB0, 0x00, 0x00, 0x00,
    0x00, b'I', b'E', b'N', b'D', 0xAE, 0x42, 0x60, 0x82,
];

#[derive(Clone, Default)]
pub struct MockVcpState {
    requests: Arc<Mutex<Vec<Value>>>,
    next_replies: Arc<Mutex<Vec<String>>>,
    default_reply: Arc<Mutex<String>>,
}

impl MockVcpState {
    pub fn new(default_reply: &str) -> Self {
        Self {
            requests: Arc::new(Mutex::new(Vec::new())),
            next_replies: Arc::new(Mutex::new(Vec::new())),
            default_reply: Arc::new(Mutex::new(default_reply.to_string())),
        }
    }

    pub fn enqueue_reply(&self, reply: &str) {
        self.next_replies.lock().unwrap().push(reply.to_string());
    }

    pub fn call_count(&self) -> usize {
        self.requests.lock().unwrap().len()
    }

    pub fn last_request(&self) -> Option<Value> {
        self.requests.lock().unwrap().last().cloned()
    }

    pub fn all_requests(&self) -> Vec<Value> {
        self.requests.lock().unwrap().clone()
    }
}

/// 在本地随机端口启动任意 Axum 路由并返回绑定地址
pub async fn spawn_http_router(app: Router) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    addr
}

/// 启动兼容 OpenAI `/v1/chat/completions` 的本地 Mock 模型服务端
pub async fn spawn_mock_vcp(state: MockVcpState) -> String {
    let app = Router::new()
        .route(
            "/v1/chat/completions",
            post(
                |State(st): State<MockVcpState>, Json(body): Json<Value>| async move {
                    st.requests.lock().unwrap().push(body);
                    let reply = {
                        let mut q = st.next_replies.lock().unwrap();
                        if !q.is_empty() {
                            q.remove(0)
                        } else {
                            st.default_reply.lock().unwrap().clone()
                        }
                    };
                    Json(json!({
                        "id": "chatcmpl-mock",
                        "choices": [{
                            "index": 0,
                            "message": { "role": "assistant", "content": reply }
                        }],
                        "usage": {
                            "prompt_tokens": 120,
                            "completion_tokens": 25,
                            "prompt_cache_hit_tokens": 96,
                            "prompt_cache_miss_tokens": 24
                        }
                    }))
                },
            ),
        )
        .with_state(state);

    let addr = spawn_http_router(app).await;
    format!("http://{addr}/v1")
}

/// 启动提供最小合法 PNG 测试图片的本地 HTTP 服务
pub async fn spawn_mock_png_server(path: &str) -> String {
    let app = Router::new().route(
        path,
        get(|| async { ([(header::CONTENT_TYPE, "image/png")], MINI_PNG) }),
    );
    let addr = spawn_http_router(app).await;
    format!("http://{addr}{path}")
}

/// 启动提供带不同尾标字节的合法 PNG 测试图片服务（用于区分两张不同截图的 SHA-256 指纹）
#[allow(dead_code)]
pub async fn spawn_mock_png_server_variant(path: &str, tag: &'static [u8]) -> String {
    let mut bytes = MINI_PNG.to_vec();
    bytes.extend_from_slice(tag);
    let app = Router::new().route(
        path,
        get(move || {
            let body = bytes.clone();
            async move { ([(header::CONTENT_TYPE, "image/png")], body) }
        }),
    );
    let addr = spawn_http_router(app).await;
    format!("http://{addr}{path}")
}

/// 构造阿里云百炼 SystemOne 四维读空气标准响应体
pub fn jev_systemone_response(p_bot: f64, p_peer: f64, p_close: f64, p_hook: f64) -> Value {
    json!({
        "model": "decision-model",
        "request_id": "jev-mock-1",
        "answers": {
            "talking_to_bot": {
                "type": "choice",
                "choice": if p_bot >= 0.5 { "yes" } else { "no" },
                "probabilities": { "yes": p_bot, "no": 1.0 - p_bot }
            },
            "private_peer_chat": {
                "type": "choice",
                "choice": if p_peer >= 0.5 { "yes" } else { "no" },
                "probabilities": { "yes": p_peer, "no": 1.0 - p_peer }
            },
            "closing_ack": {
                "type": "choice",
                "choice": if p_close >= 0.5 { "yes" } else { "no" },
                "probabilities": { "yes": p_close, "no": 1.0 - p_close }
            },
            "open_hook": {
                "type": "choice",
                "choice": if p_hook >= 0.5 { "yes" } else { "no" },
                "probabilities": { "yes": p_hook, "no": 1.0 - p_hook }
            }
        },
        "usage": { "input_tokens": 68 },
        "latency_ms": 48.5
    })
}

/// 启动固定概率响应的 Mock 阿里云百炼 SystemOne 读空气端点
pub async fn spawn_static_jev_systemone(
    p_bot: f64,
    p_peer: f64,
    p_close: f64,
    p_hook: f64,
) -> String {
    let app = Router::new().route(
        "/compatible-mode/v1/systemone",
        post(move |Json(_body): Json<Value>| async move {
            Json(jev_systemone_response(p_bot, p_peer, p_close, p_hook))
        }),
    );
    let addr = spawn_http_router(app).await;
    format!("http://{addr}/compatible-mode/v1/systemone")
}

/// 启动 BridgeService 对应的本地 HTTP/WS 路由并返回监听地址
pub async fn spawn_bridge(svc: BridgeService) -> SocketAddr {
    spawn_http_router(build_router(svc)).await
}

/// 模拟 NapCat OneBot 11 反向 WebSocket 客户端封装
pub struct TestWsClient {
    pub send_tx: mpsc::UnboundedSender<String>,
    pub outbound_rx: mpsc::UnboundedReceiver<Value>,
}

impl TestWsClient {
    pub fn send_event(&self, event: Value) {
        self.send_tx.send(event.to_string()).unwrap();
    }

    pub async fn recv_outbound(&mut self) -> Value {
        tokio::time::timeout(Duration::from_secs(2), self.outbound_rx.recv())
            .await
            .unwrap()
            .unwrap()
    }

    pub fn try_recv_outbound(&mut self) -> Result<Value, mpsc::error::TryRecvError> {
        self.outbound_rx.try_recv()
    }
}

fn attach_ws_loop<F>(
    ws_stream: tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    handler: F,
) -> TestWsClient
where
    F: Fn(&Value) -> (Value, bool) + Send + 'static,
{
    let (mut ws_tx, mut ws_rx) = ws_stream.split();
    let (outbound_tx, outbound_rx) = mpsc::unbounded_channel::<Value>();
    let (ack_tx, mut ack_rx) = mpsc::unbounded_channel::<String>();

    tokio::spawn(async move {
        while let Some(Ok(TungsteniteMsg::Text(txt))) = ws_rx.next().await {
            let v: Value = serde_json::from_str(&txt).unwrap();
            let (ack_data, forward) = handler(&v);
            if let Some(echo) = v.get("echo").and_then(|e| e.as_str()) {
                let ack = json!({
                    "status": "ok",
                    "retcode": 0,
                    "data": ack_data,
                    "echo": echo
                })
                .to_string();
                let _ = ack_tx.send(ack);
            }
            if forward {
                let _ = outbound_tx.send(v);
            }
        }
    });

    let (send_tx, mut send_rx) = mpsc::unbounded_channel::<String>();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                Some(ack) = ack_rx.recv() => {
                    let _ = ws_tx.send(TungsteniteMsg::Text(ack)).await;
                }
                Some(ev) = send_rx.recv() => {
                    let _ = ws_tx.send(TungsteniteMsg::Text(ev)).await;
                }
                else => break,
            }
        }
    });

    TestWsClient {
        send_tx,
        outbound_rx,
    }
}

/// 通过 `?access_token=` 连接测试 OneBot WS，并自动回执递增 `message_id` 的 echo ack
pub async fn connect_test_ws(addr: SocketAddr, token: &str, start_msg_id: i64) -> TestWsClient {
    let ws_url = format!("ws://{addr}/onebot/v11/ws?access_token={token}");
    let (ws_stream, _) = connect_async(&ws_url).await.unwrap();
    let id_gen = Arc::new(AtomicI64::new(start_msg_id));
    attach_ws_loop(ws_stream, move |_| {
        let mid = id_gen.fetch_add(1, Ordering::SeqCst);
        (json!({ "message_id": mid }), true)
    })
}

/// 通过 `Authorization: Bearer <token>` 请求头连接测试 OneBot WS
pub async fn connect_test_ws_bearer(
    addr: SocketAddr,
    token: &str,
    start_msg_id: i64,
) -> TestWsClient {
    let url = format!("ws://{addr}/onebot/v11/ws");
    let mut req = url.into_client_request().unwrap();
    req.headers_mut()
        .insert("Authorization", format!("Bearer {token}").parse().unwrap());
    let (ws_stream, _) = connect_async(req)
        .await
        .expect("合法 Token 应成功建立 WS");
    let id_gen = Arc::new(AtomicI64::new(start_msg_id));
    attach_ws_loop(ws_stream, move |_| {
        let mid = id_gen.fetch_add(1, Ordering::SeqCst);
        (json!({ "message_id": mid }), true)
    })
}

/// 连接测试 OneBot WS，并由调用方自定义动作回执 `data` 及是否透传到 `outbound_rx`
pub async fn connect_test_ws_with_handler<F>(
    addr: SocketAddr,
    token: &str,
    handler: F,
) -> TestWsClient
where
    F: Fn(&Value) -> (Value, bool) + Send + 'static,
{
    let ws_url = format!("ws://{addr}/onebot/v11/ws?access_token={token}");
    let (ws_stream, _) = connect_async(&ws_url).await.unwrap();
    attach_ws_loop(ws_stream, handler)
}

pub fn make_test_config(tmp: &TempDir, priv_url: String, grp_url: String) -> BridgeConfig {
    let priv_prompt = tmp.path().join("private_persona.md");
    let grp_prompt = tmp.path().join("group_persona.md");
    let grp_rules = tmp.path().join("group_rules.md");
    std::fs::write(&priv_prompt, "私聊人设初始版").unwrap();
    std::fs::write(&grp_prompt, "群聊人设初始版").unwrap();
    std::fs::write(&grp_rules, "群聊规则：不需要说话时只回 <NO_REPLY>").unwrap();

    let cfg = BridgeConfig {
        bind_addr: "127.0.0.1:0".to_string(),
        onebot_ws_path: "/onebot/v11/ws".to_string(),
        onebot_token: "super-secret-token-2026".to_string(),

        bot_qq: "10001".to_string(),
        bot_aliases: vec!["猫猫".to_string(), "小伴侣".to_string()],
        owner_qq: "88888".to_string(),
        allowed_group_ids: HashSet::from(["70001".to_string()]),
        mention_only_group_ids: HashSet::new(),
        blocked_bot_qq: HashSet::from(["99999".to_string()]),
        peer_bot_qq: HashSet::from(["77777".to_string()]),

        vcp_private_base_url: priv_url,
        vcp_private_api_key: "priv-key".to_string(),
        vcp_private_agent: "priv-agent".to_string(),

        vcp_group_base_url: grp_url,
        vcp_group_api_key: "grp-key".to_string(),
        vcp_group_agent: "grp-agent".to_string(),
        vcp_group_casual_agent: "grp-casual-flash".to_string(),
        vcp_vision_agent: "vision-flash-agent".to_string(),
        enable_long_term_memory: false,
        memory_distill_batch_size: 25,
        memory_distill_model: String::new(),
        memory_distill_min_interval_secs: 900,
        memory_max_recall_notes: 4,
        group_window_min: 10,
        group_window_max: 20,
        bot_self_memory_min: 10,
        bot_self_memory_max: 20,
        private_window_min: 16,
        private_window_max: 28,
        episode_active_hours: 72,
        episode_min_keep: 30,
        cache_mode: CacheMode::Implicit,

        jev_endpoint:
            "https://trial.cn-beijing.maas.aliyuncs.com/compatible-mode/v1/systemone".to_string(),
        jev_api_key: String::new(),
        jev_model: "decision-model".to_string(),
        jev_google_endpoint: String::new(),
        jev_google_proxy_secret: String::new(),
        jev_google_api_key: String::new(),
        jev_google_model: "gemini-decision-1".to_string(),

        private_persona_file: priv_prompt,
        group_persona_file: grp_prompt,
        group_rules_file: grp_rules,

        random_reply_rate: 0.05,
        min_random_text_chars: 2,
        random_reply_cooldown_seconds: 900,
        random_reply_daily_limit: 2,
        enable_dynamic_sleep: false,
        stamina_max: 10,
        stamina_refill_secs: 1440,
        overheat_window_secs: 1800,
        overheat_chime_threshold: 5,
        light_sleep_min_secs: 1500,
        light_sleep_max_secs: 2400,

        private_daily_limit: 5,
        group_daily_limit: 4,
        group_random_soft_stop_calls: 0,
        model_call_daily_limit: 10,

        user_cooldown_seconds: 20,
        private_cooldown_seconds: 0,
        group_followup_window_seconds: 0,
        group_followup_max_turns: 3,
        group_followup_cooldown_seconds: 3,
        group_followup_probs: vec![0.60, 0.30, 0.10],
        group_burst_cooldown_seconds: 45,
        group_debounce_ms: 0,
        private_debounce_ms: 0,
        group_context_messages: 10,
        model_context_messages: 8,
        message_ttl_seconds: 60,

        global_concurrency: 2,
        model_timeout_seconds: 5,
        casual_thinking_budget: 0,
        max_reply_segments: 2,
        max_segment_chars: 40,
        forward_fold_chars: 0,
        group_random_max_chars: 80,
        banned_cliches: vec![
            "这个我认".to_string(),
            "这话我收下".to_string(),
            "综上所述".to_string(),
        ],

        enable_image: false,
        enable_video: false,
        vcp_omni_agent: "qwen3.8-omni-flash".to_string(),
        video_max_bytes: 36_700_160,
        video_max_duration_secs: 3600,
        video_daily_limit: 30,
        dashscope_uploads_endpoint: "https://dashscope.aliyuncs.com/api/v1/uploads".to_string(),
        enable_asr: false,
        enable_tts: false,
        tts_endpoint:
            "https://dashscope.aliyuncs.com/api/v1/services/audio/tts/SpeechSynthesizer"
                .to_string(),
        tts_model: "qwen-audio-3.1-tts-plus".to_string(),
        tts_voice_id: "qwen-tts-vd-test-voice".to_string(),
        tts_max_chars: 90,
        tts_daily_limit: 25,
        tts_cooldown_seconds: 120,
        enable_image_gen: false,
        image_gen_endpoint: "https://dashscope.aliyuncs.com/api/v1/services/aigc/multimodal-generation/generation".to_string(),
        image_gen_model: "qwen-image-3.5".to_string(),
        image_gen_default_size: "1024*1024".to_string(),
        image_gen_daily_limit: 10,
        image_gen_cooldown_seconds: 180,
        enable_web_search: true,
        serper_api_key: String::new(),
        serper_endpoint: "https://google.serper.dev/search".to_string(),
        serpapi_api_key: String::new(),
        serpapi_endpoint: "https://serpapi.com/search.json".to_string(),
        anysearch_enabled: false,
        anysearch_endpoint: "https://api.anysearch.com/v1/search".to_string(),
        anysearch_api_key: String::new(),
        anysearch_timeout_ms: 4500,
        tavily_api_key: String::new(),
        tavily_endpoint: "https://api.tavily.com/search".to_string(),
        tavily_extract_endpoint: "https://api.tavily.com/extract".to_string(),
        enable_web_fetch: true,
        web_fetch_max_chars: 3000,
        image_max_bytes: 10_485_760,
        max_images_per_message: 4,
        media_concurrency: 2,
        allow_local_fetch_for_tests: true,

        data_dir: tmp.path().join("data"),
        timezone_offset_hours: 8,
    };
    cfg.validate().unwrap();
    cfg
}
