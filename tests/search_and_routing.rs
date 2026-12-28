mod common;

use axum::http::{HeaderMap, StatusCode};
use axum::routing::post;
use axum::{Json, Router};
use common::{
    connect_test_ws, make_test_config, spawn_bridge, spawn_http_router, spawn_mock_png_server,
    spawn_mock_vcp, MockVcpState,
};
use qq_companion_rs::service::BridgeService;
use qq_companion_rs::store::Store;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tempfile::TempDir;

/// 10. 小星 2.0：动静分层路由（水群 V4.1-Flash / 点名满血 V4-Pro）+ 双模看图接力 + 表情包隔离
#[tokio::test]
async fn test_v2_tiered_routing_and_vision_relay() {
    let pic_url = spawn_mock_png_server("/spec.png").await;

    let tmp = TempDir::new().unwrap();
    let priv_vcp = MockVcpState::new("私聊回复");
    let grp_vcp = MockVcpState::new("默认回复");
    let priv_url = spawn_mock_vcp(priv_vcp).await;
    let grp_url = spawn_mock_vcp(grp_vcp.clone()).await;

    let mut cfg = make_test_config(&tmp, priv_url, grp_url);
    cfg.enable_image = true;
    cfg.group_daily_limit = 20;
    cfg.model_call_daily_limit = 40;
    cfg.user_cooldown_seconds = 0;
    cfg.max_segment_chars = 200;

    let store = Store::open(&cfg.data_dir, cfg.timezone_offset_hours).unwrap();
    let fake_now = Arc::new(AtomicI64::new(1_764_100_000));
    let now_clone = fake_now.clone();

    let svc = BridgeService::new(cfg.clone(), store)
        .unwrap()
        .with_test_hooks(
            Arc::new(move || now_clone.load(Ordering::SeqCst)),
            Arc::new(|msg| {
                if msg.platform_message_id == "tier_random" {
                    Some(0.01) // 命中 5% 日常水群插话
                } else {
                    Some(0.99)
                }
            }),
            Duration::from_secs(2),
        );

    let addr = spawn_bridge(svc).await;
    let mut ws = connect_test_ws(addr, &cfg.onebot_token, 9401).await;

    // 1) 日常水群随机插话（GroupRandom）-> 走轻量快嘴档 grp-casual-flash
    grp_vcp.enqueue_reply("这波外卖血赚啊");
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "tier_random", "user_id": 20001, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "阿伟" },
        "message": "刚点了个奶茶老板多送了两份珍珠"
    }));
    let r1 = ws.recv_outbound().await;
    assert_eq!(r1["params"]["message"][0]["data"]["text"], "这波外卖血赚啊");
    assert_eq!(
        grp_vcp.last_request().unwrap()["model"],
        "grp-casual-flash",
        "日常水群随机插话应自动分流至 V4.1-Flash 快嘴档"
    );

    // 2) @点名 + 正经图片（sub_type=0）-> 原生多模态一跳直达旗舰主脑 grp-agent（带原图 data URI）
    fake_now.fetch_add(10, Ordering::SeqCst);
    grp_vcp.enqueue_reply("这份配置单电源 650W 铜牌压 14700KF+5070 明显偏紧，建议直接换 750W 金牌全模组。");

    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "tier_vision_relay", "user_id": 20002, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "小林" },
        "message": [
            { "type": "at", "data": { "qq": "10001" } },
            { "type": "text", "data": { "text": " 帮我看看这张配置单坑不坑" } },
            { "type": "image", "data": { "file": "spec.png", "url": pic_url, "sub_type": 0 } }
        ]
    }));

    let r2 = ws.recv_outbound().await;
    assert!(
        r2["params"]["message"][0]["data"]["text"]
            .as_str()
            .unwrap()
            .contains("750W 金牌"),
        "最终群回复应由原生多模态主脑结合原图产出"
    );

    let reqs = grp_vcp.all_requests();
    assert_eq!(reqs.len(), 2, "应包含 1 次水群 + 1 次原生多模态一跳直出调用");
    assert_eq!(reqs[1]["model"], "grp-agent", "带原图 @点名应一跳直达旗舰主脑");
    assert!(
        reqs[1].to_string().contains("data:image/png;base64,"),
        "原生多模态主脑必须直接携带原始图片 data URI"
    );

    // 3) @点名附带 QQ 动画表情包（sub_type=1）-> 不抓取表情包，直接纯文本回复！
    fake_now.fetch_add(10, Ordering::SeqCst);
    grp_vcp.enqueue_reply("直接改用乐观锁加唯一幂等键最稳妥");
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "tier_sticker_skip", "user_id": 20003, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "林哥" },
        "message": [
            { "type": "at", "data": { "qq": "10001" } },
            { "type": "text", "data": { "text": " 并发扣款怎么防止超扣" } },
            { "type": "image", "data": { "file": "meme.gif", "url": pic_url, "sub_type": 1, "summary": "[动画表情]" } }
        ]
    }));

    let r3 = ws.recv_outbound().await;
    assert!(r3["params"]["message"][0]["data"]["text"]
        .as_str()
        .unwrap()
        .contains("乐观锁"));
    assert_eq!(
        grp_vcp.call_count(),
        3,
        "附带 QQ 动画表情包（sub_type=1）的文字提问绝不触发额外看图调用"
    );
    let last_req = grp_vcp.last_request().unwrap();
    assert!(
        !last_req.to_string().contains("data:image/png;base64,"),
        "表情包 sub_type=1 严禁转为 base64 原图送给主脑"
    );
}

/// 4.18 v2.7.0 百炼 Jev 全语义意图路由验收（零硬编码关键词！由 Jev 直接推送 3.7-plus vs 4-max + 强制联网 + 讨语音）：
/// 1) 群聊日常夸奖（p_fact=0.06, p_max=0.06）-> 留在 qwen3.7-plus + thinking=false + forced_search=false；
/// 2) 群聊中度查事实（多龙带几张含羞苞 p_fact=0.56, p_max=0.10）-> qwen3.7-plus + thinking=false + forced_search=true；
/// 3) 私聊顺前文短追问（我是说claude p_fact=0.84, p_max=0.16）-> Jev 强推 qwen4-max + thinking=true + forced_search=true；
/// 4) 私聊晚安闲聊（p_fact=0.00, p_max=0.00）-> Jev 推送省钱 qwen3.7-plus + thinking=false + forced_search=false；
/// 5) 含蓄讨语音（我想听你亲口夸我一句 p_voice=0.82）-> 即使不含“发语音”字样也触发语音条！
#[tokio::test]
async fn test_v27_jev_semantic_router_drives_model_search_and_voice() {
    let tmp = TempDir::new().unwrap();
    let priv_vcp = MockVcpState::new("ok");
    let grp_vcp = MockVcpState::new("ok");
    let priv_url = spawn_mock_vcp(priv_vcp.clone()).await;
    let grp_url = spawn_mock_vcp(grp_vcp.clone()).await;

    // Mock Jev 语义路由服务（按 state 内容返回实测标定级别的 3 维概率）
    let jev_app = Router::new().route(
        "/systemone",
        post(|Json(body): Json<Value>| async move {
            let state = body["state"].as_str().unwrap_or("");
            let latest = state.lines().last().unwrap_or(state);
            let (pf, pm, pv) = if latest.contains("我是说claude") {
                (0.84, 0.16, 0.01)
            } else if latest.contains("多龙现在带几张含羞苞") {
                (0.56, 0.10, 0.02)
            } else if latest.contains("亲口夸我一句") {
                (0.01, 0.05, 0.82)
            } else {
                (0.03, 0.04, 0.02)
            };
            Json(json!({
                "latency_ms": 62.0,
                "answers": {
                    "needs_fact_check": { "probabilities": { "yes": pf, "no": 1.0 - pf } },
                    "use_flagship_max": { "probabilities": { "yes": pm, "no": 1.0 - pm } },
                    "wants_voice_reply": { "probabilities": { "yes": pv, "no": 1.0 - pv } }
                }
            }))
        }),
    );
    let jev_addr = spawn_http_router(jev_app).await;

    // Mock Qwen-Audio TTS（返回合法 base64 伪 MP3 音频）
    let tts_app = Router::new().route(
        "/api/v1/services/audio/tts/SpeechSynthesizer",
        post(|| async {
            Json(json!({
                "output": {
                    "finish_reason": "stop",
                    "audio": { "url": "", "data": "SUQzBAAAAAAAAAAATU9DS01QMw==" }
                }
            }))
        }),
    );
    let tts_addr = spawn_http_router(tts_app).await;

    let mut cfg = make_test_config(&tmp, priv_url, grp_url);
    cfg.vcp_private_agent = "qwen4-max".to_string();
    cfg.vcp_group_agent = "qwen4-max".to_string();
    cfg.vcp_group_casual_agent = "qwen3.7-plus".to_string();
    cfg.jev_endpoint = format!("http://{jev_addr}/systemone");
    cfg.jev_api_key = "test-jev-key".to_string();
    cfg.enable_web_search = true;
    cfg.enable_tts = true;
    cfg.tts_endpoint = format!("http://{tts_addr}/api/v1/services/audio/tts/SpeechSynthesizer");
    cfg.tts_cooldown_seconds = 600;
    cfg.group_debounce_ms = 0;
    cfg.private_debounce_ms = 0;
    cfg.user_cooldown_seconds = 0;
    cfg.private_daily_limit = 20;
    cfg.group_daily_limit = 20;
    cfg.model_call_daily_limit = 40;

    let store = Store::open(&cfg.data_dir, cfg.timezone_offset_hours).unwrap();
    let fake_now = Arc::new(AtomicI64::new(1_764_700_000));
    let clock = fake_now.clone();
    let svc = BridgeService::new(cfg.clone(), store)
        .unwrap()
        .with_test_hooks(
            Arc::new(move || clock.load(Ordering::SeqCst)),
            Arc::new(|_| Some(0.99)),
            Duration::from_secs(2),
        );

    let addr = spawn_bridge(svc).await;
    let mut ws = connect_test_ws(addr, &cfg.onebot_token, 9951).await;

    // 1) 群聊日常斗嘴 -> Jev 推送 qwen3.7-plus + thinking=false + forced_search=false
    grp_vcp.enqueue_reply("那当然啦");
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v27_g1", "user_id": 88888, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "阿明" },
        "message": [
            { "type": "at", "data": { "qq": "10001" } },
            { "type": "text", "data": { "text": " 星澜确实比鱼强" } }
        ]
    }));
    let _ = ws.recv_outbound().await;
    let g1 = grp_vcp.all_requests()[0].clone();
    assert_eq!(g1["model"], "qwen3.7-plus");
    assert_eq!(g1["enable_thinking"], false);
    assert_eq!(g1["enable_search"], true);
    assert_eq!(g1["search_options"]["forced_search"], false);

    // 2) 群聊中度事实查证（多龙现在带几张含羞苞）-> Jev 推送 qwen3.7-plus + forced_search=true
    fake_now.fetch_add(10, Ordering::SeqCst);
    grp_vcp.enqueue_reply("纯多龙一般带2张含羞苞");
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v27_g2", "user_id": 20002, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "阿杰" },
        "message": [
            { "type": "at", "data": { "qq": "10001" } },
            { "type": "text", "data": { "text": " 多龙现在带几张含羞苞" } }
        ]
    }));
    let _ = ws.recv_outbound().await;
    let g2 = grp_vcp.all_requests()[1].clone();
    assert_eq!(g2["model"], "qwen3.7-plus");
    assert_eq!(g2["enable_thinking"], false);
    assert_eq!(g2["search_options"]["forced_search"], true);

    // 3) 私聊重大事实验证短句（我是说claude）-> Jev 强推 qwen4-max + thinking=true + forced_search=true
    fake_now.fetch_add(10, Ordering::SeqCst);
    priv_vcp.enqueue_reply("是临界线零点比例下界推到67.2%，不是证明猜想本身");
    ws.send_event(json!({
        "post_type": "message", "message_type": "private",
        "message_id": "v27_p1", "user_id": 88888, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "nickname": "阿明" },
        "message": "我是说claude"
    }));
    let _ = ws.recv_outbound().await;
    let p1 = priv_vcp.all_requests()[0].clone();
    assert_eq!(p1["model"], "qwen4-max");
    assert_eq!(p1["enable_thinking"], true);
    assert_eq!(p1["search_options"]["forced_search"], true);

    // 4) 私聊晚安闲聊 -> 保持私聊独立主脑 qwen4-max（与群聊 casual 解耦以保私聊 KV Cache）+ thinking=false + forced_search=false
    fake_now.fetch_add(10, Ordering::SeqCst);
    priv_vcp.enqueue_reply("晚安好梦");
    ws.send_event(json!({
        "post_type": "message", "message_type": "private",
        "message_id": "v27_p2", "user_id": 88888, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "nickname": "阿明" },
        "message": "晚安星澜，我也去睡啦"
    }));
    let _ = ws.recv_outbound().await;
    let p2 = priv_vcp.all_requests()[1].clone();
    assert_eq!(p2["model"], "qwen4-max");
    assert_eq!(p2["enable_thinking"], false);
    assert_eq!(p2["search_options"]["forced_search"], false);

    // 5) 含蓄讨语音（无“发语音”字样）-> Jev 语义识别 wants_voice_reply=0.82 -> 自动发 QQ 语音条！
    fake_now.fetch_add(10, Ordering::SeqCst);
    priv_vcp.enqueue_reply("你今天表现超棒的");
    ws.send_event(json!({
        "post_type": "message", "message_type": "private",
        "message_id": "v27_p3", "user_id": 88888, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "nickname": "阿明" },
        "message": "我想听你亲口夸我一句"
    }));
    let r5 = ws.recv_outbound().await;
    assert_eq!(
        r5["params"]["message"][0]["type"], "record",
        "Jev 识别含蓄讨语音应自动发语音条"
    );
}

#[tokio::test]
async fn test_v28_full_qwen4_max_casual_thinking_and_text_at_peer_guard() {
    let tmp = TempDir::new().unwrap();
    let _priv_vcp = MockVcpState::default();
    let grp_vcp = MockVcpState::default();
    let priv_url = spawn_mock_vcp(_priv_vcp.clone()).await;
    let grp_url = spawn_mock_vcp(grp_vcp.clone()).await;

    let mut cfg = make_test_config(&tmp, priv_url, grp_url);
    cfg.vcp_private_agent = "qwen4-max".to_string();
    cfg.vcp_group_agent = "qwen4-max".to_string();
    cfg.vcp_group_casual_agent = "qwen4-max".to_string();
    cfg.casual_thinking_budget = 384;
    cfg.enable_web_search = true;
    cfg.group_debounce_ms = 0;
    cfg.user_cooldown_seconds = 0;
    cfg.random_reply_rate = 1.0;

    let store = Store::open(&cfg.data_dir, cfg.timezone_offset_hours).unwrap();
    let fake_now = Arc::new(AtomicI64::new(1_764_800_000));
    let clock = fake_now.clone();
    let svc = BridgeService::new(cfg.clone(), store)
        .unwrap()
        .with_test_hooks(
            Arc::new(move || clock.load(Ordering::SeqCst)),
            Arc::new(|_| Some(0.01)),
            Duration::from_secs(2),
        );

    let addr = spawn_bridge(svc).await;
    let mut ws = connect_test_ws(addr, &cfg.onebot_token, 9961).await;

    // 1) 手打纯文本 `@grok 曼联主教练现在是谁`（无真实 QQ at 段）-> 严禁抢答，0 次模型调用！
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v28_text_at_grok", "user_id": 20002, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "阿杰" },
        "message": "@grok 曼联主教练现在是谁"
    }));
    tokio::time::sleep(Duration::from_millis(180)).await;
    assert_eq!(
        grp_vcp.call_count(),
        0,
        "手打纯文本 @grok 应直接拦截让位，绝不抢答"
    );

    // 2) 全量 qwen4-max + CASUAL_THINKING_BUDGET=384 日常闲聊 -> 轻量思考 384 且剥离 [未查看的历史图片]
    fake_now.fetch_add(30, Ordering::SeqCst);
    grp_vcp.enqueue_reply("[未查看的历史图片] 顶着Voyager的ID祝人出差，你这是送行还是送葬啊");
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v28_casual_max", "user_id": 88888, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "Voyager" },
        "message": [
            { "type": "at", "data": { "qq": "10001" } },
            { "type": "text", "data": { "text": " 希望去云南是工作" } }
        ]
    }));
    let r2 = ws.recv_outbound().await;
    assert_eq!(
        r2["params"]["message"][0]["data"]["text"],
        "顶着Voyager的ID祝人出差，你这是送行还是送葬啊"
    );
    let req2 = grp_vcp.all_requests()[0].clone();
    assert_eq!(req2["model"], "qwen4-max");
    assert_eq!(req2["enable_thinking"], true);
    assert_eq!(req2["thinking_budget"], 384);

    // 3) 正经深度对比 -> 自动升级满血 thinking_budget=2048
    fake_now.fetch_add(30, Ordering::SeqCst);
    grp_vcp.enqueue_reply("两者核心差异在架构和缓存定价");
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v28_deep_max", "user_id": 88888, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "Voyager" },
        "message": [
            { "type": "at", "data": { "qq": "10001" } },
            { "type": "text", "data": { "text": " 详细对比一下Qwen4-Max和3.7-Plus的优缺点" } }
        ]
    }));
    let _ = ws.recv_outbound().await;
    let req3 = grp_vcp.all_requests()[1].clone();
    assert_eq!(req3["model"], "qwen4-max");
    assert_eq!(req3["enable_thinking"], true);
    assert_eq!(req3["thinking_budget"], 2048);
}

#[tokio::test]
async fn test_v30_google_gemini_decision_multimodal_and_bailian_fallback() {
    let pic_url = spawn_mock_png_server("/sticker_s1.png").await;
    let rumor_pic_url = common::spawn_mock_png_server_variant("/rumor.png", b"v30_rumor").await;

    // Mock Google Decisions API (checks x-proxy-secret & multimodal input)
    let google_fail = Arc::new(AtomicBool::new(false));
    let google_photo_calls = Arc::new(AtomicUsize::new(0));
    let gf = google_fail.clone();
    let gpc = google_photo_calls.clone();
    let google_app = Router::new().route(
        "/v1beta/decisions",
        post(move |headers: HeaderMap, Json(body): Json<Value>| {
            let gf = gf.clone();
            let gpc = gpc.clone();
            async move {
                if gf.load(Ordering::SeqCst) {
                    return (
                        StatusCode::SERVICE_UNAVAILABLE,
                        Json(json!({"error": "down"})),
                    );
                }
                assert_eq!(
                    headers.get("x-proxy-secret").and_then(|v| v.to_str().ok()),
                    Some("secret-tokyo-123"),
                    "Google 反代请求必须携带 x-proxy-secret"
                );
                assert_eq!(body["model"], "gemini-decision-1");
                let qs = body["questions"].as_object().unwrap();
                if qs.contains_key("is_low_effort_sticker") {
                    let parts = body["input"].as_array().expect("多模态图片应走 input 数组");
                    assert!(parts
                        .iter()
                        .any(|p| p["type"] == "image" && p["mime_type"] == "image/png"));
                    let n = gpc.fetch_add(1, Ordering::SeqCst);
                    if n == 0 {
                        // 第 1 张图：普通水表情包 -> 拦截，0 主脑调用！
                        return (
                            StatusCode::OK,
                            Json(json!({
                                "answers": {
                                    "is_low_effort_sticker": { "probabilities": { "yes": 0.91, "no": 0.09 } },
                                    "worth_group_comment": { "probabilities": { "yes": 0.12, "no": 0.88 } },
                                    "needs_fact_check": { "probabilities": { "yes": 0.02, "no": 0.98 } }
                                }
                            })),
                        );
                    } else {
                        // 第 2 张图：问界 M7 谣言截图 -> 放行并触发深度 max 强搜！
                        return (
                            StatusCode::OK,
                            Json(json!({
                                "answers": {
                                    "is_low_effort_sticker": { "probabilities": { "yes": 0.05, "no": 0.95 } },
                                    "worth_group_comment": { "probabilities": { "yes": 0.92, "no": 0.08 } },
                                    "needs_fact_check": { "probabilities": { "yes": 0.89, "no": 0.11 } }
                                }
                            })),
                        );
                    }
                }
                // 意图路由：故障极其猫是什么梗 -> 强搜 max！
                (
                    StatusCode::OK,
                    Json(json!({
                        "answers": {
                            "needs_fact_check": { "probabilities": { "yes": 0.99, "no": 0.01 } },
                            "use_flagship_max": { "probabilities": { "yes": 0.40, "no": 0.60 } },
                            "wants_voice_reply": { "probabilities": { "yes": 0.02, "no": 0.98 } }
                        }
                    })),
                )
            }
        }),
    );
    let g_addr = spawn_http_router(google_app).await;

    // Mock Bailian SystemOne fallback
    let bailian_hits = Arc::new(AtomicUsize::new(0));
    let bh = bailian_hits.clone();
    let bailian_app = Router::new().route(
        "/systemone",
        post(move || {
            let bh = bh.clone();
            async move {
                bh.fetch_add(1, Ordering::SeqCst);
                Json(json!({
                    "answers": {
                        "needs_fact_check": { "probabilities": { "yes": 0.10, "no": 0.90 } },
                        "use_flagship_max": { "probabilities": { "yes": 0.10, "no": 0.90 } },
                        "wants_voice_reply": { "probabilities": { "yes": 0.01, "no": 0.99 } }
                    }
                }))
            }
        }),
    );
    let b_addr = spawn_http_router(bailian_app).await;

    let tmp = TempDir::new().unwrap();
    let _priv_vcp = MockVcpState::default();
    let grp_vcp = MockVcpState::default();
    let priv_url = spawn_mock_vcp(_priv_vcp.clone()).await;
    let grp_url = spawn_mock_vcp(grp_vcp.clone()).await;

    let mut cfg = make_test_config(&tmp, priv_url, grp_url);
    cfg.vcp_private_agent = "qwen4-max".to_string();
    cfg.vcp_group_agent = "qwen4-max".to_string();
    cfg.vcp_group_casual_agent = "qwen4-max".to_string();
    cfg.vcp_vision_agent = "qwen3.7-flash".to_string();
    cfg.jev_google_endpoint = format!("http://{g_addr}/v1beta/decisions");
    cfg.jev_google_proxy_secret = "secret-tokyo-123".to_string();
    cfg.jev_endpoint = format!("http://{b_addr}/systemone");
    cfg.jev_api_key = "bailian-fallback-key".to_string();
    cfg.enable_image = true;
    cfg.enable_web_search = true;
    cfg.group_debounce_ms = 0;
    cfg.user_cooldown_seconds = 0;

    let store = Store::open(&cfg.data_dir, cfg.timezone_offset_hours).unwrap();
    let fake_now = Arc::new(AtomicI64::new(1_765_000_000));
    let clock = fake_now.clone();
    let svc = BridgeService::new(cfg.clone(), store)
        .unwrap()
        .with_test_hooks(
            Arc::new(move || clock.load(Ordering::SeqCst)),
            Arc::new(|_| Some(0.01)),
            Duration::from_secs(2),
        );

    let addr = spawn_bridge(svc).await;
    let mut ws = connect_test_ws(addr, &cfg.onebot_token, 9981).await;

    // 1) @小星 故障极其猫是什么梗 -> Google Jev 举牌 p_fact=0.99 -> DashScope 必须升级为 search_strategy="max" + forced_search=true!
    grp_vcp.enqueue_reply("那是二创圈调侃AI宕机的谐音梗呀");
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v30_meme", "user_id": 88888, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "阿明" },
        "message": [
            { "type": "at", "data": { "qq": "10001" } },
            { "type": "text", "data": { "text": " 故障极其猫是什么梗" } }
        ]
    }));
    let _ = ws.recv_outbound().await;
    let req1 = grp_vcp.all_requests()[0].clone();
    assert_eq!(req1["search_options"]["forced_search"], true);
    assert_eq!(req1["search_options"]["search_strategy"], "max");

    // 2) 第 1 张纯水图（跳过 180s 保温窗口）-> Google 原生多模态直接拦下，0 次 qwen3.7-flash 和 qwen4-max 调用！
    fake_now.fetch_add(240, Ordering::SeqCst);
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v30_pic_skip", "user_id": 20002, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "阿杰" },
        "message": [{ "type": "image", "data": { "file": "s1.png", "url": pic_url, "sub_type": 0 } }]
    }));
    tokio::time::sleep(Duration::from_millis(260)).await;
    assert_eq!(
        google_photo_calls.load(Ordering::SeqCst),
        1,
        "纯水图必须命中 Google 原生多模态门禁"
    );
    assert_eq!(
        grp_vcp.call_count(),
        1,
        "Google 多模态拦下的水图应消耗 0 次百炼调用"
    );

    // 3) 第 2 张谣言截图 -> Google 原生多模态放行 + 举牌 needs_fact_check=0.89 -> 跳过 qwen3.7-flash，直奔 qwen4-max + 深度 max 强搜！
    fake_now.fetch_add(120, Ordering::SeqCst);
    grp_vcp.enqueue_reply("那是22年余承东嘴瓢把每升油说成每度电啦");
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v30_pic_rumor", "user_id": 20002, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "小赵" },
        "message": [{ "type": "image", "data": { "file": "r1.png", "url": rumor_pic_url, "sub_type": 0 } }]
    }));
    let _ = ws.recv_outbound().await;
    let reqs = grp_vcp.all_requests();
    assert_eq!(
        reqs.len(),
        2,
        "Google 多模态放行后应跳过 qwen3.7-flash 扫图直接送主脑"
    );
    assert_eq!(reqs[1]["model"], "qwen4-max");
    assert_eq!(reqs[1]["search_options"]["forced_search"], true);
    assert_eq!(reqs[1]["search_options"]["search_strategy"], "max");

    // 4) 模拟 Google 反代故障 503 -> 无感自动降级回百炼 SystemOne！
    google_fail.store(true, Ordering::SeqCst);
    fake_now.fetch_add(30, Ordering::SeqCst);
    grp_vcp.enqueue_reply("在呢咋啦");
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v30_fallback", "user_id": 88888, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "阿明" },
        "message": [
            { "type": "at", "data": { "qq": "10001" } },
            { "type": "text", "data": { "text": " 在吗" } }
        ]
    }));
    let _ = ws.recv_outbound().await;
    assert_eq!(
        bailian_hits.load(Ordering::SeqCst),
        1,
        "Google 故障时必须无缝降级到百炼 SystemOne"
    );
}

/// 22. 小星 v3.1.0：Serper 真谷歌 + Tavily 双引擎 Function Calling 自主搜证（彻底替换夸克）、故障自动降级 + 12:35 注意力防认领修复
#[tokio::test]
async fn test_v31_external_serper_tavily_fc_search_and_attention_guard() {
    // Mock Serper (Google SERP)
    let serper_fail = Arc::new(AtomicBool::new(false));
    let serper_queries = Arc::new(Mutex::new(Vec::<String>::new()));
    let sf = serper_fail.clone();
    let sq = serper_queries.clone();
    let serper_app = Router::new().route(
        "/search",
        post(move |headers: HeaderMap, Json(body): Json<Value>| {
            let sf = sf.clone();
            let sq = sq.clone();
            async move {
                assert_eq!(
                    headers.get("x-api-key").and_then(|v| v.to_str().ok()),
                    Some("serper-test-key")
                );
                if sf.load(Ordering::SeqCst) {
                    return (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(json!({"error": "serper down"})),
                    );
                }
                let q = body["q"].as_str().unwrap_or("").to_string();
                sq.lock().unwrap().push(q);
                (
                    StatusCode::OK,
                    Json(json!({
                        "organic": [{
                            "title": "猫哥-哔哩哔哩 故障极其猫~~~",
                            "link": "https://www.bilibili.com/video/BV123",
                            "snippet": "对着骷髅弹吉他 7.8万播放 AI猫雷二创鬼畜热梗"
                        }]
                    })),
                )
            }
        }),
    );
    let serper_addr = spawn_http_router(serper_app).await;

    // Mock Tavily
    let tavily_queries = Arc::new(Mutex::new(Vec::<String>::new()));
    let tq = tavily_queries.clone();
    let tavily_app = Router::new().route(
        "/search",
        post(move |Json(body): Json<Value>| {
            let tq = tq.clone();
            async move {
                assert_eq!(body["api_key"].as_str(), Some("tavily-test-key"));
                let q = body["query"].as_str().unwrap_or("").to_string();
                tq.lock().unwrap().push(q);
                (
                    StatusCode::OK,
                    Json(json!({
                        "answer": "Xtreme Gaming defeated Team Spirit in a 97-minute comeback at BLAST SLAM IX.",
                        "results": [{
                            "title": "Team Spirit vs Xtreme Gaming",
                            "url": "https://hawk.live/match",
                            "content": "Xtreme Gaming won the elimination match."
                        }]
                    })),
                )
            }
        }),
    );
    let tavily_addr = spawn_http_router(tavily_app).await;

    // Mock Google Jev (serves both group air + intent route)
    let google_app = Router::new().route(
        "/v1beta/decisions",
        post(move |Json(body): Json<Value>| async move {
            let qs = body["questions"].as_object().unwrap();
            let input_str = body["input"].to_string();
            if qs.contains_key("talking_to_bot") {
                if input_str.contains("Latest -> 阿明: 你文本输出太多了吧") {
                    // 复现 12:35 现场：p_hook=0.60 (<0.70)，Google Jev 校准后必须拦截不插嘴！
                    return Json(json!({
                        "answers": {
                            "talking_to_bot": { "probabilities": { "yes": 0.20, "no": 0.80 } },
                            "private_peer_chat": { "probabilities": { "yes": 0.14, "no": 0.86 } },
                            "closing_ack": { "probabilities": { "yes": 0.07, "no": 0.93 } },
                            "open_hook": { "probabilities": { "yes": 0.60, "no": 0.40 } }
                        }
                    }));
                }
                // 高梗点但不是对 Bot 说（p_bot=0.18, p_hook=0.82）-> 放行但必须带上 [主语指向提醒] 和 [发言人]: 前缀！
                return Json(json!({
                    "answers": {
                        "talking_to_bot": { "probabilities": { "yes": 0.18, "no": 0.82 } },
                        "private_peer_chat": { "probabilities": { "yes": 0.15, "no": 0.85 } },
                        "closing_ack": { "probabilities": { "yes": 0.04, "no": 0.96 } },
                        "open_hook": { "probabilities": { "yes": 0.82, "no": 0.18 } }
                    }
                }));
            }
            // Intent route: 强制搜证
            Json(json!({
                "answers": {
                    "needs_fact_check": { "probabilities": { "yes": 0.96, "no": 0.04 } },
                    "use_flagship_max": { "probabilities": { "yes": 0.70, "no": 0.30 } },
                    "wants_voice_reply": { "probabilities": { "yes": 0.01, "no": 0.99 } }
                }
            }))
        }),
    );
    let g_addr = spawn_http_router(google_app).await;

    // Custom Mock DashScope LLM supporting multi-round OpenAI Function Calling
    let llm_requests = Arc::new(Mutex::new(Vec::<Value>::new()));
    let llm_step = Arc::new(AtomicUsize::new(0));
    let lr = llm_requests.clone();
    let ls = llm_step.clone();
    let dashscope_app = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(body): Json<Value>| {
            let lr = lr.clone();
            let ls = ls.clone();
            async move {
                lr.lock().unwrap().push(body.clone());
                let msgs = body["messages"].as_array().unwrap();
                let last_role = msgs.last().unwrap()["role"].as_str().unwrap_or("");
                let step = ls.fetch_add(1, Ordering::SeqCst);
                if step == 0 {
                    // 第 1 次对话 Round 0：返回 web_search tool_call（带双引号精确搜梗）
                    return Json(json!({
                        "choices": [{
                            "message": {
                                "role": "assistant",
                                "content": "",
                                "tool_calls": [{
                                    "id": "call_meme_1",
                                    "type": "function",
                                    "function": {
                                        "name": "web_search",
                                        "arguments": "{\"query\":\"\\\"故障极其猫\\\" 梗\"}"
                                    }
                                }]
                            }
                        }],
                        "usage": { "prompt_tokens": 500, "completion_tokens": 40 }
                    }));
                } else if step == 1 {
                    assert_eq!(last_role, "tool");
                    let tool_txt = msgs.last().unwrap()["content"].as_str().unwrap_or("");
                    assert!(
                        tool_txt.contains("对着骷髅弹吉他"),
                        "工具返回应包含 Serper 真谷歌结果"
                    );
                    return Json(json!({
                        "choices": [{
                            "message": { "role": "assistant", "content": "是B站那个对着骷髅弹吉他的鬼畜梗啦" }
                        }],
                        "usage": { "prompt_tokens": 700, "completion_tokens": 25 }
                    }));
                } else if step == 2 {
                    // 第 2 次对话（Serper 挂了自动切 Tavily）Round 0
                    return Json(json!({
                        "choices": [{
                            "message": {
                                "role": "assistant",
                                "content": "",
                                "tool_calls": [{
                                    "id": "call_xg_1",
                                    "type": "function",
                                    "function": {
                                        "name": "web_search",
                                        "arguments": "{\"query\":\"Xtreme Gaming vs Team Spirit Dota 2\",\"time_range\":\"week\"}"
                                    }
                                }]
                            }
                        }],
                        "usage": { "prompt_tokens": 500, "completion_tokens": 40 }
                    }));
                } else if step == 3 {
                    assert_eq!(last_role, "tool");
                    let tool_txt = msgs.last().unwrap()["content"].as_str().unwrap_or("");
                    assert!(
                        tool_txt.contains("97-minute comeback"),
                        "Serper 挂了应自动无缝切 Tavily"
                    );
                    return Json(json!({
                        "choices": [{
                            "message": { "role": "assistant", "content": "XG九十七分钟大翻盘拿下雪碧啦" }
                        }],
                        "usage": { "prompt_tokens": 720, "completion_tokens": 22 }
                    }));
                }
                // 第 3 次对话（GroupRandom p_hook=0.82）直接文本回复
                Json(json!({
                    "choices": [{
                        "message": { "role": "assistant", "content": "阿杰这账单确实够猛的" }
                    }],
                    "usage": { "prompt_tokens": 600, "completion_tokens": 18 }
                }))
            }
        }),
    );
    let ds_addr = spawn_http_router(dashscope_app).await;

    let tmp = TempDir::new().unwrap();
    let ds_url = format!("http://{ds_addr}/v1");
    let mut cfg = make_test_config(&tmp, ds_url.clone(), ds_url);
    cfg.vcp_private_agent = "qwen4-max".to_string();
    cfg.vcp_group_agent = "qwen4-max".to_string();
    cfg.vcp_group_casual_agent = "qwen4-max".to_string();
    cfg.jev_google_endpoint = format!("http://{g_addr}/v1beta/decisions");
    cfg.serper_api_key = "serper-test-key".to_string();
    cfg.serper_endpoint = format!("http://{serper_addr}/search");
    cfg.tavily_api_key = "tavily-test-key".to_string();
    cfg.tavily_endpoint = format!("http://{tavily_addr}/search");
    cfg.enable_web_search = true;
    cfg.group_debounce_ms = 0;
    cfg.user_cooldown_seconds = 0;
    cfg.group_random_max_chars = 0;

    let store = Store::open(&cfg.data_dir, cfg.timezone_offset_hours).unwrap();
    let fake_now = Arc::new(AtomicI64::new(1_766_000_000));
    let clock = fake_now.clone();
    let svc = BridgeService::new(cfg.clone(), store)
        .unwrap()
        .with_test_hooks(
            Arc::new(move || clock.load(Ordering::SeqCst)),
            Arc::new(|_| Some(0.01)),
            Duration::from_secs(2),
        );

    let addr = spawn_bridge(svc).await;
    let mut ws = connect_test_ws(addr, &cfg.onebot_token, 9991).await;

    // 1) @小星 故障极其猫是什么梗 -> 关闭夸克 enable_search，改用 FC tool_choice 强搜 Serper 真谷歌！
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v31_meme", "user_id": 88888, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "阿明" },
        "message": [
            { "type": "at", "data": { "qq": "10001" } },
            { "type": "text", "data": { "text": " 故障极其猫是什么梗" } }
        ]
    }));
    let out1 = ws.recv_outbound().await;
    assert!(out1.to_string().contains("对着骷髅弹吉他"));
    {
        let reqs = llm_requests.lock().unwrap();
        assert!(
            reqs[0].get("enable_search").is_none(),
            "启用 Serper/Tavily 后必须彻底关闭百炼内置夸克搜索"
        );
        assert_eq!(reqs[0]["tools"][0]["function"]["name"], "web_search");
        assert_eq!(reqs[0]["tool_choice"]["function"]["name"], "web_search");
        assert!(reqs[0]["messages"][1]["content"]
            .as_str()
            .unwrap()
            .starts_with("[阿明]: "));
    }
    assert_eq!(serper_queries.lock().unwrap().len(), 1);

    // 2) Serper 故障 -> 自动无缝降级 Tavily，拿到 97 分钟翻盘战报！
    serper_fail.store(true, Ordering::SeqCst);
    fake_now.fetch_add(30, Ordering::SeqCst);
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v31_xg", "user_id": 20002, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "小陈" },
        "message": [
            { "type": "at", "data": { "qq": "10001" } },
            { "type": "text", "data": { "text": " 总结今天XG打雪碧" } }
        ]
    }));
    let out2 = ws.recv_outbound().await;
    assert!(out2.to_string().contains("九十七分钟"));
    assert_eq!(tavily_queries.lock().unwrap().len(), 1);

    // 3) 复现 12:35 现场：跳过保温窗后，群友发「你文本输出太多了吧」(p_hook=0.60) 必须被 Google Jev 校准后的 0.70 阈值拦截！
    fake_now.fetch_add(240, Ordering::SeqCst);
    let before_calls = llm_requests.lock().unwrap().len();
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v31_1235_skip", "user_id": 88888, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "阿明" },
        "message": [{ "type": "text", "data": { "text": "你文本输出太多了吧" } }]
    }));
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        llm_requests.lock().unwrap().len(),
        before_calls,
        "Google Jev p_hook=0.60 的普通群友吐槽不应再误唤醒 GroupRandom"
    );

    // 4) 真正高梗点 (p_hook=0.82, p_bot=0.18) 唤醒 GroupRandom 时，必须携带【主语指向提醒】与 [发言人]: 前缀！
    fake_now.fetch_add(120, Ordering::SeqCst);
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v31_high_hook", "user_id": 88888, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "阿明" },
        "message": [{ "type": "text", "data": { "text": "小周一上午干掉十七刀笑死我了" } }]
    }));
    let _ = ws.recv_outbound().await;
    let last_req = llm_requests.lock().unwrap().last().unwrap().clone();
    let sys_txt = last_req["messages"][0]["content"].as_str().unwrap();
    let usr_txt = last_req["messages"][1]["content"].as_str().unwrap();
    assert!(
        sys_txt.contains("主语指向提醒"),
        "低 p_bot 的 GroupRandom 必须注入主语指向提醒防认领锅"
    );
    assert!(
        usr_txt.starts_with("[阿明]: "),
        "群聊 user 轮次必须带 [发言人]: 前缀"
    );
}

/// v4.1.0 搜索机制全面升级端到端回归测试：
/// 1. `web_search` schema 暴露 `year` 与无预设开放搜词铁律，并稳定注册 `read_webpage` 工具；
/// 2. 第 2 轮中文查询继续主力走 `Serper + AnySearch` 交叉验证（不再无脑切慢速 Tavily）；
/// 3. `read_webpage` 仅允许读取本轮搜索结果/用户消息出现过的 URL（拦截凭空编造 URL）；
/// 4. `read_webpage` 支持直抓 HTML 表格 + `focus` 精准定位，且 403 反爬页自动无缝切 Tavily Extract 兜底！
#[tokio::test]
async fn test_v41_search_read_webpage_tavily_extract_and_chinese_round1_routing() {
    use axum::http::StatusCode;
    use axum::routing::{get, post};
    use axum::{Json, Router};
    use common::{connect_test_ws, spawn_bridge, spawn_http_router};
    use std::sync::atomic::AtomicUsize;

    // 1) Mock Wiki 网页（带超长导语 + HTML 表格）与 403 反爬网页
    let wiki_filler = "导航栏和目录历史废话。".repeat(260); // ~2860 chars
    let wiki_html = format!(
        "<html><body><nav>全站导航</nav><h1>碧蓝航线装备一图榜</h1><p>{wiki_filler}</p>\
         <table><tr><th>名称</th><th>稀有度</th><th>优势</th></tr>\
         <tr><td>双联装76mmRF火炮Mk37</td><td>海上传奇(彩)</td><td>+15命中、泛用度第一</td></tr>\
         <tr><td>双联装57mm博福斯Mle1951</td><td>海上传奇(彩)</td><td>高单伤与高射速</td></tr>\
         <tr><td>六联装40mm博福斯</td><td>超稀有(金)</td><td>科研三期金皮、非彩防空</td></tr>\
         </table></body></html>"
    );
    let pages_app = Router::new()
        .route(
            "/wiki/aa-guns",
            get(move || {
                let html = wiki_html.clone();
                async move { ([(axum::http::header::CONTENT_TYPE, "text/html; charset=utf-8")], html) }
            }),
        )
        .route(
            "/nga/protected",
            get(|| async { (StatusCode::FORBIDDEN, "anti-bot 403") }),
        );
    let pages_addr = spawn_http_router(pages_app).await;
    let wiki_url = format!("http://{pages_addr}/wiki/aa-guns");
    let nga_url = format!("http://{pages_addr}/nga/protected");

    // 2) Mock Serper & AnySearch & Tavily(Search + Extract)
    let serper_hits = Arc::new(AtomicUsize::new(0));
    let any_hits = Arc::new(AtomicUsize::new(0));
    let tavily_search_hits = Arc::new(AtomicUsize::new(0));
    let tavily_extract_hits = Arc::new(AtomicUsize::new(0));

    let sh = serper_hits.clone();
    let wu = wiki_url.clone();
    let serper_app = Router::new().route(
        "/search",
        post(move |Json(_body): Json<Value>| {
            let sh = sh.clone();
            let wu = wu.clone();
            async move {
                sh.fetch_add(1, Ordering::SeqCst);
                Json(json!({
                    "organic": [{
                        "title": "【装备一图榜第118期】碧蓝航线彩防空炮",
                        "link": wu,
                        "snippet": "彩57和彩76对比详见表...",
                        "date": "2025-11-10"
                    }]
                }))
            }
        }),
    );
    let serper_addr = spawn_http_router(serper_app).await;

    let ah = any_hits.clone();
    let nu = nga_url.clone();
    let any_app = Router::new().route(
        "/v1/search",
        post(move |Json(_body): Json<Value>| {
            let ah = ah.clone();
            let nu = nu.clone();
            async move {
                ah.fetch_add(1, Ordering::SeqCst);
                Json(json!({
                    "code": 0,
                    "data": {
                        "results": [{
                            "title": "NGA 彩76 与 彩57 实战测试",
                            "url": nu,
                            "snippet": "短摘要",
                            "content": "较完整的 AnySearch content 字段：双联76与双联57为目前唯二彩防空炮"
                        }]
                    }
                }))
            }
        }),
    );
    let any_addr = spawn_http_router(any_app).await;

    let tsh = tavily_search_hits.clone();
    let teh = tavily_extract_hits.clone();
    let tav_app = Router::new()
        .route(
            "/search",
            post(move |Json(_body): Json<Value>| {
                let tsh = tsh.clone();
                async move {
                    tsh.fetch_add(1, Ordering::SeqCst);
                    Json(json!({ "answer": "fallback", "results": [] }))
                }
            }),
        )
        .route(
            "/extract",
            post(move |Json(_body): Json<Value>| {
                let teh = teh.clone();
                async move {
                    teh.fetch_add(1, Ordering::SeqCst);
                    Json(json!({
                        "results": [{
                            "raw_content": "NGA 实战结论：彩76泛用最稳、彩57输出最高，六联40属于金皮。"
                        }]
                    }))
                }
            }),
        );
    let tav_addr = spawn_http_router(tav_app).await;

    // 3) Mock Google Intent Router -> force_search=true
    let google_app = Router::new().route(
        "/v1beta/decisions",
        post(|Json(_body): Json<Value>| async move {
            Json(json!({
                "answers": {
                    "needs_fact_check": { "probabilities": { "yes": 0.96, "no": 0.04 } },
                    "use_flagship_max": { "probabilities": { "yes": 0.85, "no": 0.15 } },
                    "wants_voice_reply": { "probabilities": { "yes": 0.02, "no": 0.98 } }
                }
            }))
        }),
    );
    let g_addr = spawn_http_router(google_app).await;

    // 4) Mock DashScope LLM：Round 0 开放搜 -> Round 1 中文细搜（不切Tavily）-> Round 2 并发读 Wiki(focus) + 读 403 NGA(走Tavily Extract) -> Round 3 输出最终结论
    let llm_reqs = Arc::new(Mutex::new(Vec::<Value>::new()));
    let llm_step = Arc::new(AtomicUsize::new(0));
    let lr = llm_reqs.clone();
    let ls = llm_step.clone();
    let wu2 = wiki_url.clone();
    let nu2 = nga_url.clone();
    let ds_app = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(body): Json<Value>| {
            let lr = lr.clone();
            let ls = ls.clone();
            let wu2 = wu2.clone();
            let nu2 = nu2.clone();
            async move {
                lr.lock().unwrap().push(body.clone());
                let msgs = body["messages"].as_array().unwrap();
                let step = ls.fetch_add(1, Ordering::SeqCst);
                if step == 0 {
                    // 验证 schema 包含 year 与 read_webpage
                    let tools = body["tools"].as_array().unwrap();
                    assert_eq!(tools[0]["function"]["name"], "web_search");
                    assert_eq!(tools[1]["function"]["name"], "read_webpage");
                    let tr_enum = tools[0]["function"]["parameters"]["properties"]["time_range"]["enum"]
                        .as_array()
                        .unwrap();
                    assert!(tr_enum.iter().any(|v| v == "year"), "time_range 应包含 year");
                    return Json(json!({
                        "choices": [{
                            "message": {
                                "role": "assistant",
                                "content": "",
                                "tool_calls": [{
                                    "id": "call_s0",
                                    "type": "function",
                                    "function": {
                                        "name": "web_search",
                                        "arguments": "{\"query\":\"碧蓝航线 彩防空炮 哪些 对比\",\"time_range\":\"year\"}"
                                    }
                                }]
                            }
                        }],
                        "usage": { "prompt_tokens": 500, "completion_tokens": 30 }
                    }));
                } else if step == 1 {
                    let t_msg = msgs.last().unwrap()["content"].as_str().unwrap_or("");
                    assert!(t_msg.contains("URL: "), "搜索结果应包含可供精读的完整 URL");
                    assert!(
                        t_msg.contains("较完整的 AnySearch content 字段"),
                        "AnySearch 应优先取信息更全的 content 字段"
                    );
                    // Round 1：中文二轮追搜 + 顺手试探一个未出现过的编造 URL（应被白名单拦截）
                    return Json(json!({
                        "choices": [{
                            "message": {
                                "role": "assistant",
                                "content": "",
                                "tool_calls": [
                                    {
                                        "id": "call_s1_cn",
                                        "type": "function",
                                        "function": {
                                            "name": "web_search",
                                            "arguments": "{\"query\":\"碧蓝航线 彩76 彩57 优缺点 对比\"}"
                                        }
                                    },
                                    {
                                        "id": "call_fake_url",
                                        "type": "function",
                                        "function": {
                                            "name": "read_webpage",
                                            "arguments": "{\"url\":\"https://hallucinated.example.com/fake\"}"
                                        }
                                    }
                                ]
                            }
                        }],
                        "usage": { "prompt_tokens": 700, "completion_tokens": 40 }
                    }));
                } else if step == 2 {
                    let fake_resp = msgs.last().unwrap()["content"].as_str().unwrap_or("");
                    assert!(
                        fake_resp.contains("未在本轮搜索结果或近期聊天上下文中出现过"),
                        "凭空编造的 URL 必须被白名单拦截: {fake_resp}"
                    );
                    // Round 2：并发精读 Wiki (带 focus) 与 403 NGA (触发 Tavily Extract 兜底)
                    return Json(json!({
                        "choices": [{
                            "message": {
                                "role": "assistant",
                                "content": "",
                                "tool_calls": [
                                    {
                                        "id": "call_read_wiki",
                                        "type": "function",
                                        "function": {
                                            "name": "read_webpage",
                                            "arguments": json!({"url": wu2, "focus": "76mm 57mm 六联"}).to_string()
                                        }
                                    },
                                    {
                                        "id": "call_read_nga",
                                        "type": "function",
                                        "function": {
                                            "name": "read_webpage",
                                            "arguments": json!({"url": nu2}).to_string()
                                        }
                                    }
                                ]
                            }
                        }],
                        "usage": { "prompt_tokens": 900, "completion_tokens": 45 }
                    }));
                }
                // Round 3：检查两条网页精读结果均准确到达模型
                let n = msgs.len();
                let wiki_tool_txt = msgs[n - 2]["content"].as_str().unwrap_or("");
                let nga_tool_txt = msgs[n - 1]["content"].as_str().unwrap_or("");
                assert!(
                    wiki_tool_txt.contains("双联装76mmRF火炮Mk37 | 稀有度=海上传奇(彩)")
                        && wiki_tool_txt.contains("六联装40mm博福斯 | 稀有度=超稀有(金)"),
                    "Wiki 直抓 + focus 应完整保留表格关键行与列名标注: {wiki_tool_txt}"
                );
                assert!(
                    nga_tool_txt.contains("tavily_extract")
                        && nga_tool_txt.contains("彩76泛用最稳"),
                    "403 反爬页应自动走 Tavily Extract 兜底: {nga_tool_txt}"
                );
                Json(json!({
                    "choices": [{
                        "message": { "role": "assistant", "content": "两门彩防空其实是双联76RF和双联57博福斯，六联40是金皮啦" }
                    }],
                    "usage": { "prompt_tokens": 1200, "completion_tokens": 30 }
                }))
            }
        }),
    );
    let ds_addr = spawn_http_router(ds_app).await;

    let tmp = TempDir::new().unwrap();
    let ds_url = format!("http://{ds_addr}/v1");
    let mut cfg = make_test_config(&tmp, ds_url.clone(), ds_url);
    cfg.vcp_private_agent = "qwen4-max".to_string();
    cfg.vcp_group_agent = "qwen4-max".to_string();
    cfg.vcp_group_casual_agent = "qwen4-max".to_string();
    cfg.jev_google_endpoint = format!("http://{g_addr}/v1beta/decisions");
    cfg.serper_api_key = "serper-key".to_string();
    cfg.serper_endpoint = format!("http://{serper_addr}/search");
    cfg.anysearch_enabled = true;
    cfg.anysearch_endpoint = format!("http://{any_addr}/v1/search");
    cfg.anysearch_timeout_ms = 4500;
    cfg.tavily_api_key = "tavily-key".to_string();
    cfg.tavily_endpoint = format!("http://{tav_addr}/search");
    cfg.tavily_extract_endpoint = format!("http://{tav_addr}/extract");
    cfg.enable_web_search = true;
    cfg.enable_web_fetch = true;
    cfg.web_fetch_max_chars = 1600;
    cfg.group_debounce_ms = 0;
    cfg.user_cooldown_seconds = 0;

    let store = Store::open(&cfg.data_dir, cfg.timezone_offset_hours).unwrap();
    let svc = BridgeService::new(cfg.clone(), store)
        .unwrap()
        .with_allow_loopback_web_fetch(true)
        .with_test_hooks(
            Arc::new(|| 1_768_000_000),
            Arc::new(|_| Some(0.01)),
            Duration::from_secs(2),
        );

    let addr = spawn_bridge(svc).await;
    let mut ws = connect_test_ws(addr, &cfg.onebot_token, 9999).await;

    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v41_aa_guns", "user_id": 88888, "time": 1_768_000_000,
        "sender": { "card": "阿明" },
        "message": [
            { "type": "at", "data": { "qq": "10001" } },
            { "type": "text", "data": { "text": " 帮我对比一下碧蓝航线两种彩防空的优缺点" } }
        ]
    }));

    let out = ws.recv_outbound().await;
    assert!(out.to_string().contains("双联76RF"));
    assert_eq!(serper_hits.load(Ordering::SeqCst), 2, "中文第 2 轮应继续主力走 Serper");
    assert_eq!(any_hits.load(Ordering::SeqCst), 2, "两轮中文查询均应并发跑 AnySearch 交叉验证");
    assert_eq!(tavily_search_hits.load(Ordering::SeqCst), 0, "中文第 2 轮不应无脑切慢速 Tavily Search");
    assert_eq!(tavily_extract_hits.load(Ordering::SeqCst), 1, "403 页面应精确触发 1 次 Tavily Extract 兜底");
}

/// v4.2.2 回归验收：连续 3 轮工具调用用尽额度后：
/// 1) 中间工具轮顺口附带的过渡自语（如“找到老字号了，再确认下细节”）被剥离，不污染后续上下文；
/// 2) 第 3 轮最后一个 tool 结果末尾自动注入「工具额度已全部用完、禁止再说再确认下」硬提示，
///    同时第 4 轮保持 `tool_choice="auto"` 保护百炼隐式 KV Prefix Cache（不剥离工具声明前缀）。
#[tokio::test]
async fn test_v422_tool_budget_exhausted_injects_final_answer_guard_and_strips_interim_narration() {
    let g_app = Router::new().route(
        "/v1beta/decisions",
        post(|| async {
            Json(json!({
                "scores": { "fact": 0.9, "max": 0.8, "voice": 0.01 }
            }))
        }),
    );
    let g_addr = spawn_http_router(g_app).await;

    let serper_app = Router::new().route(
        "/search",
        post(|Json(body): Json<Value>| async move {
            let q = body["q"].as_str().unwrap_or("");
            Json(json!({
                "organic": [{
                    "title": format!("结果-{q}"),
                    "link": "https://example.com/bbq",
                    "snippet": format!("关于 {q} 的真实探店记录：烟熏的猪在南京新街口口碑很稳")
                }]
            }))
        }),
    );
    let serper_addr = spawn_http_router(serper_app).await;

    let llm_calls = Arc::new(AtomicUsize::new(0));
    let captured_reqs: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let llm_calls_c = llm_calls.clone();
    let captured_reqs_c = captured_reqs.clone();
    let ds_app = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(body): Json<Value>| {
            let calls = llm_calls_c.clone();
            let store = captured_reqs_c.clone();
            async move {
                store.lock().unwrap().push(body.clone());
                let step = calls.fetch_add(1, Ordering::SeqCst);
                if step < 3 {
                    return Json(json!({
                        "choices": [{
                            "message": {
                                "role": "assistant",
                                "content": format!("第{}轮找到线索了，再确认下细节", step + 1),
                                "tool_calls": [{
                                    "id": format!("call_bbq_{step}"),
                                    "type": "function",
                                    "function": {
                                        "name": "web_search",
                                        "arguments": format!("{{\"query\":\"南京 扬州 美式烤肉 第{}轮\"}}", step + 1)
                                    }
                                }]
                            }
                        }],
                        "usage": { "prompt_tokens": 600, "completion_tokens": 30 }
                    }));
                }
                Json(json!({
                    "choices": [{
                        "message": {
                            "role": "assistant",
                            "content": "南京冲烟熏的猪最稳，扬州正宗美式烟熏店偏少，想吃厚切烤肉还是去南京一趟更过瘾"
                        }
                    }],
                    "usage": { "prompt_tokens": 900, "completion_tokens": 45 }
                }))
            }
        }),
    );
    let ds_addr = spawn_http_router(ds_app).await;

    let tmp = TempDir::new().unwrap();
    let ds_url = format!("http://{ds_addr}/v1");
    let mut cfg = make_test_config(&tmp, ds_url.clone(), ds_url);
    cfg.vcp_private_agent = "qwen4-max".to_string();
    cfg.vcp_group_agent = "qwen4-max".to_string();
    cfg.vcp_group_casual_agent = "qwen4-max".to_string();
    cfg.jev_google_endpoint = format!("http://{g_addr}/v1beta/decisions");
    cfg.serper_api_key = "serper-key".to_string();
    cfg.serper_endpoint = format!("http://{serper_addr}/search");
    cfg.anysearch_enabled = false;
    cfg.enable_web_search = true;
    cfg.enable_web_fetch = false;
    cfg.group_debounce_ms = 0;
    cfg.user_cooldown_seconds = 0;

    let store = Store::open(&cfg.data_dir, cfg.timezone_offset_hours).unwrap();
    let svc = BridgeService::new(cfg.clone(), store)
        .unwrap()
        .with_test_hooks(
            Arc::new(|| 1_768_100_000),
            Arc::new(|_| Some(0.01)),
            Duration::from_secs(2),
        );

    let addr = spawn_bridge(svc).await;
    let mut ws = connect_test_ws(addr, &cfg.onebot_token, 9998).await;

    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v422_bbq", "user_id": 88888, "time": 1_768_100_000,
        "sender": { "card": "阿明" },
        "message": [
            { "type": "at", "data": { "qq": "10001" } },
            { "type": "text", "data": { "text": " 南京和扬州有什么美式烤肉推荐吗" } }
        ]
    }));

    let out = ws.recv_outbound().await;
    assert!(out.to_string().contains("烟熏的猪"));

    let reqs = captured_reqs.lock().unwrap();
    assert_eq!(reqs.len(), 4, "3 轮搜索 + 1 轮最终收敛答复共 4 次主脑调用");
    assert_eq!(
        reqs[3]["tool_choice"], "auto",
        "收尾轮必须保持 tool_choice=auto 以保护百炼 KV Prefix Cache 不被剥离工具前缀炸穿"
    );

    let final_msgs = reqs[3]["messages"].as_array().unwrap();
    let assistant_tool_msgs: Vec<&Value> = final_msgs
        .iter()
        .filter(|m| m["role"] == "assistant" && m.get("tool_calls").is_some())
        .collect();
    assert_eq!(assistant_tool_msgs.len(), 3);
    for m in assistant_tool_msgs {
        assert_eq!(
            m["content"].as_str().unwrap_or(""),
            "",
            "中间工具轮顺口输出的过渡自语必须清空，避免诱发最终轮输出半截话"
        );
    }

    let last_tool_msg = final_msgs.last().unwrap();
    assert_eq!(last_tool_msg["role"], "tool");
    let last_tool_txt = last_tool_msg["content"].as_str().unwrap_or("");
    assert!(
        last_tool_txt.contains("本轮工具调用额度已全部用完")
            && last_tool_txt.contains("严禁输出"),
        "第 3 轮工具结果末尾必须注入最终收敛硬提示，实际: {last_tool_txt}"
    );
}

/// v4.10.0 端到端回归验收：
/// 1) `lookup_meme` 已彻底下线，工具箱不再包含 `lookup_meme`；
/// 2) Google Jev 返回 `has_hidden_meme >= 0.55` 时，仍保留【疑似隐含网络梗/谐音/双关提醒】，并直接导流至 `web_search` 核查；
/// 3) 本群自产黑话（预存入 `memory_notes`）正常通过长期记忆召回生效。
#[tokio::test]
async fn test_v440_hidden_meme_radar_routes_to_web_search_without_lookup_meme() {
    let g_app = Router::new().route(
        "/v1beta/decisions",
        post(|| async {
            Json(json!({
                "answers": {
                    "needs_fact_check": { "probabilities": { "yes": 0.78, "no": 0.22 } },
                    "use_flagship_max": { "probabilities": { "yes": 0.20, "no": 0.80 } },
                    "wants_voice_reply": { "probabilities": { "yes": 0.01, "no": 0.99 } },
                    "polarizing_value_risk": { "probabilities": { "yes": 0.02, "no": 0.98 } },
                    "has_hidden_meme": { "probabilities": { "yes": 0.91, "no": 0.09 } }
                }
            }))
        }),
    );
    let g_addr = spawn_http_router(g_app).await;

    let serper_hits = Arc::new(AtomicUsize::new(0));
    let serper_c = serper_hits.clone();
    let serper_app = Router::new().route(
        "/search",
        post(move || {
            let hits = serper_c.clone();
            async move {
                hits.fetch_add(1, Ordering::SeqCst);
                Json(json!({
                    "organic": [{
                        "title": "咕咕嘎嘎是什么梗 - 萌娘百科",
                        "link": "https://example.com/gugugaga",
                        "snippet": "BanG Dream! MyGO!!!!! 高松灯企鹅二创衍生热梗。"
                    }]
                }))
            }
        }),
    );
    let serper_addr = spawn_http_router(serper_app).await;

    let captured_reqs: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let captured_c = captured_reqs.clone();
    let ds_app = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(body): Json<Value>| {
            let store = captured_c.clone();
            async move {
                store.lock().unwrap().push(body.clone());
                let msgs = body["messages"].as_array().unwrap();
                let last_role = msgs.last().unwrap()["role"].as_str().unwrap_or("");
                if last_role == "user" {
                    return Json(json!({
                        "choices": [{
                            "message": {
                                "role": "assistant",
                                "content": "",
                                "tool_calls": [{
                                    "id": "call_ws_1",
                                    "type": "function",
                                    "function": {
                                        "name": "web_search",
                                        "arguments": json!({ "query": "咕咕嘎嘎 什么梗" }).to_string()
                                    }
                                }]
                            }
                        }],
                        "usage": { "prompt_tokens": 500, "completion_tokens": 25 }
                    }));
                }
                Json(json!({
                    "choices": [{
                        "message": { "role": "assistant", "content": "哈哈原来是高松灯企鹅咕咕嘎嘎梗" }
                    }],
                    "usage": { "prompt_tokens": 700, "completion_tokens": 28 }
                }))
            }
        }),
    );
    let ds_addr = spawn_http_router(ds_app).await;

    let tmp = TempDir::new().unwrap();
    let ds_url = format!("http://{ds_addr}/v1");
    let mut cfg = make_test_config(&tmp, ds_url.clone(), ds_url);
    cfg.vcp_private_agent = "qwen4-max".to_string();
    cfg.vcp_group_agent = "qwen4-max".to_string();
    cfg.vcp_group_casual_agent = "qwen4-max".to_string();
    cfg.jev_google_endpoint = format!("http://{g_addr}/v1beta/decisions");
    cfg.serper_api_key = "serper-key".to_string();
    cfg.serper_endpoint = format!("http://{serper_addr}/search");
    cfg.enable_web_search = true;
    cfg.enable_web_fetch = false;
    cfg.enable_long_term_memory = true;
    cfg.group_debounce_ms = 0;
    cfg.user_cooldown_seconds = 0;
    cfg.group_daily_limit = 20;
    cfg.model_call_daily_limit = 30;

    let store = Store::open(&cfg.data_dir, cfg.timezone_offset_hours).unwrap();
    let svc = BridgeService::new(cfg.clone(), store)
        .unwrap()
        .with_test_hooks(
            Arc::new(|| 1_768_200_100),
            Arc::new(|_| Some(0.01)),
            Duration::from_secs(2),
        );

    let addr = spawn_bridge(svc).await;
    let mut ws = connect_test_ws(addr, &cfg.onebot_token, 9990).await;

    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v440_m1", "user_id": 88888, "time": 1_768_200_100,
        "sender": { "card": "阿明" },
        "message": [
            { "type": "at", "data": { "qq": "10001" } },
            { "type": "text", "data": { "text": " 咕咕嘎嘎啥意思" } }
        ]
    }));
    let out1 = ws.recv_outbound().await;
    assert!(out1.to_string().contains("高松灯企鹅"));
    assert_eq!(serper_hits.load(Ordering::SeqCst), 1);

    let reqs = captured_reqs.lock().unwrap();
    let r0 = &reqs[0];
    let tool_names: Vec<&str> = r0["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["function"]["name"].as_str())
        .collect();
    assert!(!tool_names.contains(&"lookup_meme"), "lookup_meme 已下线不应出现在工具箱: {tool_names:?}");
    assert!(tool_names.contains(&"web_search"), "工具箱应包含 web_search: {tool_names:?}");
    let sys_txt = r0["messages"][0]["content"].as_str().unwrap_or("");
    assert!(
        sys_txt.contains("【疑似隐含网络梗/谐音/双关提醒】") && sys_txt.contains("web_search"),
        "命中 has_hidden_meme 应注入动态提醒并直接导流 web_search: {sys_txt}"
    );
}

/// v4.5.2 端到端验收：
/// 1) 群友 2 分钟前发出的官网链接留在群聊上下文中 -> 后续群友追问时，模型调用 `read_webpage` 必须放行直读，绝不再被白名单误拦！
/// 2) `web_search` 传入 `time_range="day"` 查突发英文新闻 -> 自动并发调用 Serper `/news` (`tbs=qdr:d`, `hl=en`) 与 `/search`（不带延迟 `tbs=qdr:d`），并前置合并 `Google News` 快讯！
/// 3) `read_webpage` 误传 `b23.tv` 视频短链 -> 立即短路引导改用 `inspect_media`，不白抓空网页！
#[tokio::test]
async fn test_v452_breaking_news_serper_dual_and_group_context_url_allowlist() {
    let tmp = TempDir::new().unwrap();

    // 1) Mock 官网公告页（本地回环，配合 with_allow_loopback_web_fetch(true) 验证真直抓）
    let press_html = "<html><head><title>NVIDIA Board Reinstates Jensen Huang</title></head><body><main><h1>NVIDIA Board Reinstates Jensen Huang as President, CEO and Board Director</h1><p>SANTA CLARA, Calif. — The Board of Directors of NVIDIA today unanimously reinstated Jensen Huang as President, Chief Executive Officer, and a member of the Board effective immediately, ending weeks of leadership uncertainty.</p></main></body></html>";
    let press_app = Router::new().route(
        "/news/nvidia-reinstates",
        axum::routing::get(move || async move { press_html }),
    );
    let press_addr = spawn_http_router(press_app).await;
    let press_url = format!("http://{press_addr}/news/nvidia-reinstates");

    // 2) Mock Serper `/search` + `/news`
    let search_bodies: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let news_bodies: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let sb = search_bodies.clone();
    let nb = news_bodies.clone();
    let serper_app = Router::new()
        .route(
            "/search",
            post(move |Json(body): Json<Value>| {
                let sb = sb.clone();
                async move {
                    sb.lock().unwrap().push(body);
                    Json(json!({
                        "organic": [{
                            "title": "Earlier Forbes article on Trump urging Nvidia board",
                            "link": "https://example.com/forbes-older",
                            "snippet": "Earlier today Trump urged Nvidia board to reinstate Huang.",
                            "date": "2 hours ago"
                        }]
                    }))
                }
            }),
        )
        .route(
            "/news",
            post(move |Json(body): Json<Value>| {
                let nb = nb.clone();
                async move {
                    nb.lock().unwrap().push(body);
                    Json(json!({
                        "news": [{
                            "title": "Nvidia reinstates Jensen Huang as CEO, stock skyrockets 27%",
                            "link": "https://example.com/cnbc-breaking",
                            "snippet": "Breaking: NVIDIA board unanimously reinstated Jensen Huang minutes ago.",
                            "date": "8 minutes ago",
                            "source": "CNBC"
                        }]
                    }))
                }
            }),
        );
    let serper_addr = spawn_http_router(serper_app).await;

    // 3) Mock qwen4-max：第 0 轮同时调 `web_search(day)` + `read_webpage(群上下文 2 分钟前的官网链接)`；
    //    第 1 轮测试误调 `read_webpage("https://b23.tv/sJItpke")` 被秒导回 `inspect_media`；第 2 轮收尾！
    let llm_reqs: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let lr = llm_reqs.clone();
    let press_url_llm = press_url.clone();
    let llm_app = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(body): Json<Value>| {
            let lr = lr.clone();
            let pu = press_url_llm.clone();
            async move {
                let idx = {
                    let mut g = lr.lock().unwrap();
                    g.push(body);
                    g.len() - 1
                };
                match idx {
                    0 => Json(json!({
                        "choices": [{
                            "message": {
                                "role": "assistant",
                                "content": "",
                                "tool_calls": [
                                    {
                                        "id": "call_ws_day",
                                        "type": "function",
                                        "function": {
                                            "name": "web_search",
                                            "arguments": "{\"query\":\"NVIDIA reinstates Jensen Huang CEO\",\"time_range\":\"day\"}"
                                        }
                                    },
                                    {
                                        "id": "call_read_ctx_url",
                                        "type": "function",
                                        "function": {
                                            "name": "read_webpage",
                                            "arguments": json!({"url": pu}).to_string()
                                        }
                                    }
                                ]
                            }
                        }],
                        "usage": { "prompt_tokens": 200, "completion_tokens": 30 }
                    })),
                    1 => Json(json!({
                        "choices": [{
                            "message": {
                                "role": "assistant",
                                "content": "",
                                "tool_calls": [
                                    {
                                        "id": "call_read_bili_blocked",
                                        "type": "function",
                                        "function": {
                                            "name": "read_webpage",
                                            "arguments": "{\"url\":\"https://b23.tv/sJItpke\"}"
                                        }
                                    },
                                    {
                                        "id": "call_ws_week_news",
                                        "type": "function",
                                        "function": {
                                            "name": "web_search",
                                            "arguments": "{\"query\":\"英伟达 黄仁勋 复职 官宣\",\"time_range\":\"week\"}"
                                        }
                                    }
                                ]
                            }
                        }],
                        "usage": { "prompt_tokens": 260, "completion_tokens": 20 }
                    })),
                    _ => Json(json!({
                        "choices": [{
                            "message": {
                                "role": "assistant",
                                "content": "官网原文和CNBC快讯都核实实锤啦，老黄确实全票官复原职了，这杯茶我端上！"
                            }
                        }],
                        "usage": { "prompt_tokens": 320, "completion_tokens": 40 }
                    })),
                }
            }
        }),
    );
    let llm_addr = spawn_http_router(llm_app).await;
    let dash_v1 = format!("http://{llm_addr}/v1");

    let mut cfg = make_test_config(&tmp, dash_v1.clone(), dash_v1);
    cfg.vcp_private_agent = "qwen4-max".to_string();
    cfg.vcp_group_agent = "qwen4-max".to_string();
    cfg.vcp_group_casual_agent = "qwen4-max".to_string();
    cfg.enable_web_search = true;
    cfg.enable_web_fetch = true;
    cfg.serper_api_key = "serper-test-key".to_string();
    cfg.serper_endpoint = format!("http://{serper_addr}/search");
    cfg.group_debounce_ms = 0;
    cfg.user_cooldown_seconds = 0;
    cfg.group_daily_limit = 20;
    cfg.model_call_daily_limit = 30;

    let store = Store::open(&cfg.data_dir, cfg.timezone_offset_hours).unwrap();
    let fake_now = Arc::new(AtomicI64::new(1_769_000_080));
    let clock = fake_now.clone();
    let svc = BridgeService::new(cfg.clone(), store)
        .unwrap()
        .with_allow_loopback_web_fetch(true)
        .with_test_hooks(
            Arc::new(move || clock.load(Ordering::SeqCst)),
            Arc::new(|_| Some(0.99)),
            Duration::from_secs(2),
        );
    let addr = spawn_bridge(svc).await;
    let mut ws = connect_test_ws(addr, &cfg.onebot_token, 9991).await;

    // 先由群友在群里发普通消息（含官网链接和 B 站短链，未 @ 小星 -> 写入群上下文缓存）
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v452_link_1", "user_id": 20001, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "阿涛" },
        "message": format!("官网原文在这 {press_url} 顺带还有个B站 https://b23.tv/sJItpke")
    }));
    tokio::time::sleep(Duration::from_millis(80)).await;

    // 2 分钟后群友 @小星 追问（不重贴链接）
    fake_now.fetch_add(120, Ordering::SeqCst);
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v452_ask_1", "user_id": 20001, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "阿涛" },
        "message": [
            { "type": "at", "data": { "qq": "10001" } },
            { "type": "text", "data": { "text": " 你看上面那条链接到底是不是官网公告" } }
        ]
    }));

    let out = ws.recv_outbound().await;
    assert!(out.to_string().contains("官复原职"));

    // 校验 1：Serper `/news` 在 day 与 week 均被并发触发，且英文用 hl="en"、中文用 hl="zh-cn"，day 跳过 /search 的延迟 qdr:d！
    {
        let sb = search_bodies.lock().unwrap();
        let nb = news_bodies.lock().unwrap();
        assert_eq!(sb.len(), 2);
        assert_eq!(nb.len(), 2, "time_range=day 与 week 均必须并发触发 Serper /news 追突发快讯");
        assert_eq!(sb[0]["hl"], "en", "纯英文搜索词应传 hl=en 避免被中文地区索引拖慢");
        assert!(
            sb[0].get("tbs").is_none(),
            "time_range=day 时 /search 必须跳过延迟的 tbs=qdr:d 分片"
        );
        assert_eq!(nb[0]["tbs"], "qdr:d");
        assert_eq!(nb[0]["hl"], "en");
        assert_eq!(nb[1]["tbs"], "qdr:w", "time_range=week 时 /news 应传 tbs=qdr:w");
        assert_eq!(nb[1]["hl"], "zh-cn");
    }

    // 校验 2：第 1 轮回传给模型的工具结果中，包含 Google News 突发快讯、且成功直读了 2 分钟前群上下文里的官网链接；
    //        第 2 轮误调 read_webpage("b23.tv") 被短路引导去调 inspect_media！
    {
        let reqs = llm_reqs.lock().unwrap();
        assert_eq!(reqs.len(), 3);
        let msgs_r1 = reqs[1]["messages"].as_array().unwrap();
        let tool_ws = msgs_r1
            .iter()
            .find(|m| m["tool_call_id"] == "call_ws_day")
            .unwrap()["content"]
            .as_str()
            .unwrap_or("");
        assert!(
            tool_ws.contains("Google News") && tool_ws.contains("skyrockets 27%"),
            "突发快讯必须前置来自 Serper /news 的 Google News 条目: {tool_ws}"
        );
        let tool_press = msgs_r1
            .iter()
            .find(|m| m["tool_call_id"] == "call_read_ctx_url")
            .unwrap()["content"]
            .as_str()
            .unwrap_or("");
        assert!(
            tool_press.contains("unanimously reinstated Jensen Huang"),
            "2 分钟前留在群上下文里的官网 URL 必须通过白名单放行并成功直抓正文: {tool_press}"
        );

        let msgs_r2 = reqs[2]["messages"].as_array().unwrap();
        let tool_bili = msgs_r2
            .iter()
            .find(|m| m["tool_call_id"] == "call_read_bili_blocked")
            .unwrap()["content"]
            .as_str()
            .unwrap_or("");
        assert!(
            tool_bili.contains("inspect_media"),
            "read_webpage 遇 b23.tv 应直接短路引导改用 inspect_media: {tool_bili}"
        );
    }
}

/// v1.1.5 回归验收：工具额度用尽后的收尾轮默认保持 `tool_choice="auto"` 保护百炼隐式 KV Prefix Cache；
/// 若极少数模型无视硬提示继续返回空正文 + `tool_calls`，则绝不超额执行工具，自动退回 1 次 `tool_choice="none"` 强制收尾。
#[tokio::test]
async fn test_v115_tool_budget_keeps_auto_and_falls_back_to_none_on_disobedience() {
    let serper_hits = Arc::new(AtomicUsize::new(0));
    let serper_hits_c = serper_hits.clone();
    let serper_app = Router::new().route(
        "/search",
        post(move |Json(body): Json<Value>| {
            let hits = serper_hits_c.clone();
            async move {
                hits.fetch_add(1, Ordering::SeqCst);
                let q = body["q"].as_str().unwrap_or("");
                Json(json!({
                    "organic": [{
                        "title": format!("核查-{q}"),
                        "link": "https://example.com/fact",
                        "snippet": "实测结果显示新版本已经正式发布"
                    }]
                }))
            }
        }),
    );
    let serper_addr = spawn_http_router(serper_app).await;

    let llm_calls = Arc::new(AtomicUsize::new(0));
    let captured_reqs: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let llm_calls_c = llm_calls.clone();
    let captured_reqs_c = captured_reqs.clone();
    let ds_app = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(body): Json<Value>| {
            let calls = llm_calls_c.clone();
            let store = captured_reqs_c.clone();
            async move {
                store.lock().unwrap().push(body.clone());
                let step = calls.fetch_add(1, Ordering::SeqCst);
                if step == 0 || step == 1 {
                    return Json(json!({
                        "choices": [{
                            "message": {
                                "role": "assistant",
                                "content": "",
                                "tool_calls": [{
                                    "id": format!("call_rnd_{step}"),
                                    "type": "function",
                                    "function": {
                                        "name": "web_search",
                                        "arguments": "{\"query\":\"新版本发布时间\"}"
                                    }
                                }]
                            }
                        }],
                        "usage": { "prompt_tokens": 500, "completion_tokens": 20 }
                    }));
                }
                Json(json!({
                    "choices": [{
                        "message": {
                            "role": "assistant",
                            "content": "查到了，新版本已经正式发布了"
                        }
                    }],
                    "usage": { "prompt_tokens": 550, "completion_tokens": 25 }
                }))
            }
        }),
    );
    let ds_addr = spawn_http_router(ds_app).await;

    let tmp = TempDir::new().unwrap();
    let ds_url = format!("http://{ds_addr}/v1");
    let mut cfg = make_test_config(&tmp, ds_url.clone(), ds_url);
    cfg.vcp_private_agent = "qwen4-max".to_string();
    cfg.vcp_group_agent = "qwen4-max".to_string();
    cfg.vcp_group_casual_agent = "qwen4-max".to_string();
    cfg.serper_api_key = "serper-key".to_string();
    cfg.serper_endpoint = format!("http://{serper_addr}/search");
    cfg.anysearch_enabled = false;
    cfg.enable_web_search = true;
    cfg.enable_web_fetch = false;
    cfg.group_debounce_ms = 0;
    cfg.user_cooldown_seconds = 0;
    cfg.random_reply_rate = 1.0;
    cfg.random_reply_cooldown_seconds = 0;

    let store = Store::open(&cfg.data_dir, cfg.timezone_offset_hours).unwrap();
    let svc = BridgeService::new(cfg.clone(), store)
        .unwrap()
        .with_test_hooks(
            Arc::new(|| 1_768_200_000),
            Arc::new(|_| Some(0.01)),
            Duration::from_secs(2),
        );

    let addr = spawn_bridge(svc).await;
    let mut ws = connect_test_ws(addr, &cfg.onebot_token, 9997).await;

    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v115_rnd_cache", "user_id": 88888, "time": 1_768_200_000,
        "sender": { "card": "阿林" },
        "message": "听说那个新版本已经悄悄正式发布了吗"
    }));

    let out = ws.recv_outbound().await;
    assert!(out.to_string().contains("新版本已经正式发布了"));

    assert_eq!(
        serper_hits.load(Ordering::SeqCst),
        1,
        "GroupRandom 达到 max_rounds=1 后违逆返回 tool_calls 绝不能超额执行第 2 次工具"
    );
    let reqs = captured_reqs.lock().unwrap();
    assert_eq!(reqs.len(), 3, "首轮搜证 + 保缓存 auto 收尾轮(违逆) + 兜底 none 收尾轮");
    assert_eq!(reqs[0]["tool_choice"], "auto");
    assert_eq!(reqs[1]["tool_choice"], "auto", "正常收尾轮优先保持 auto 保护百炼 KV Prefix Cache");
    assert_eq!(reqs[2]["tool_choice"], "none", "模型违逆返回空正文+tool_calls 时自动退回 none 强制收尾");
    assert_eq!(
        reqs[1]["messages"].as_array().unwrap().len(),
        reqs[2]["messages"].as_array().unwrap().len(),
        "兜底重试绝不能把未执行的孤儿 tool_calls 塞进 messages"
    );
}

/// v1.1.20：Serper 欠费 400 自动熔断直走 Tavily + `/news` 报错不盲重试 + SerpApi Google Lens 以图搜图
#[tokio::test]
async fn test_v1120_serper_quota_circuit_breaker_and_serpapi_lens() {
    use axum::extract::Query;
    use axum::routing::get;
    use qq_companion_rs::web_search::WebSearchClient;
    use std::collections::HashMap;

    let serper_search_hits = Arc::new(AtomicUsize::new(0));
    let serper_news_hits = Arc::new(AtomicUsize::new(0));
    let tavily_hits = Arc::new(AtomicUsize::new(0));
    let serpapi_queries: Arc<Mutex<Vec<HashMap<String, String>>>> = Arc::new(Mutex::new(Vec::new()));

    let ss = serper_search_hits.clone();
    let sn = serper_news_hits.clone();
    let tv = tavily_hits.clone();
    let sq = serpapi_queries.clone();

    let mock_app = Router::new()
        .route(
            "/search",
            post(move || {
                let ss = ss.clone();
                async move {
                    ss.fetch_add(1, Ordering::SeqCst);
                    (
                        StatusCode::BAD_REQUEST,
                        Json(json!({ "message": "Not enough credits" })),
                    )
                }
            }),
        )
        .route(
            "/news",
            post(move || {
                let sn = sn.clone();
                async move {
                    sn.fetch_add(1, Ordering::SeqCst);
                    (
                        StatusCode::BAD_REQUEST,
                        Json(json!({ "message": "Not enough credits" })),
                    )
                }
            }),
        )
        .route(
            "/tavily",
            post(move || {
                let tv = tv.clone();
                async move {
                    tv.fetch_add(1, Ordering::SeqCst);
                    Json(json!({
                        "results": [{
                            "title": "Tavily 兜底快讯",
                            "url": "https://example.com/tavily-hit",
                            "content": "熔断生效后直走 Tavily 返回正常结果"
                        }]
                    }))
                }
            }),
        )
        .route(
            "/serpapi/search.json",
            get(move |Query(params): Query<HashMap<String, String>>| {
                let sq = sq.clone();
                async move {
                    sq.lock().unwrap().push(params);
                    Json(json!({
                        "knowledge_graph": [{ "title": "银狼", "subtitle": "崩坏：星穹铁道" }],
                        "visual_matches": [{
                            "position": 1,
                            "title": "银狼 角色立绘 - 米游社",
                            "link": "https://www.miyoushe.com/sr/article/12345",
                            "source": "米游社"
                        }]
                    }))
                }
            }),
        );
    let mock_addr = spawn_http_router(mock_app).await;

    let tmp = TempDir::new().unwrap();
    let mut cfg = make_test_config(
        &tmp,
        "http://127.0.0.1:9/v1".to_string(),
        "http://127.0.0.1:9/v1".to_string(),
    );
    cfg.serper_api_key = "exhausted-serper-key".to_string();
    cfg.serper_endpoint = format!("http://{mock_addr}/search");
    cfg.tavily_api_key = "tavily-ok-key".to_string();
    cfg.tavily_endpoint = format!("http://{mock_addr}/tavily");

    let client = WebSearchClient::from_config(&cfg).unwrap().unwrap();
    let out1 = client.search("最新游戏公告", Some("week"), false).await.unwrap();
    assert_eq!(out1.provider, "tavily");
    assert_eq!(serper_search_hits.load(Ordering::SeqCst), 1);
    assert_eq!(serper_news_hits.load(Ordering::SeqCst), 1);
    assert_eq!(tavily_hits.load(Ordering::SeqCst), 1);

    let out2 = client.search("第二轮检索", Some("day"), false).await.unwrap();
    assert_eq!(out2.provider, "tavily");
    assert_eq!(serper_search_hits.load(Ordering::SeqCst), 1);
    assert_eq!(serper_news_hits.load(Ordering::SeqCst), 1);
    assert_eq!(tavily_hits.load(Ordering::SeqCst), 2);

    let mut cfg_lens = cfg.clone();
    cfg_lens.serper_api_key.clear();
    cfg_lens.serpapi_api_key = "serpapi-secret-test".to_string();
    cfg_lens.serpapi_endpoint = format!("http://{mock_addr}/serpapi/search.json");

    let lens_client = WebSearchClient::from_config(&cfg_lens).unwrap().unwrap();
    assert!(lens_client.supports_reverse_image_search());
    let lens_out = lens_client
        .reverse_image_search("https://example.com/silverwolf.png", Some("zh-cn"))
        .await
        .unwrap();
    assert_eq!(lens_out.provider, "serpapi_lens");
    assert!(lens_out.formatted_text.contains("银狼 (崩坏：星穹铁道)"));
    assert_eq!(lens_out.urls, vec!["https://www.miyoushe.com/sr/article/12345"]);

    let captured = serpapi_queries.lock().unwrap();
    assert_eq!(captured.len(), 1);
    assert_eq!(captured[0].get("engine").map(String::as_str), Some("google_lens"));
    assert_eq!(captured[0].get("hl").map(String::as_str), Some("zh-cn"));
}
