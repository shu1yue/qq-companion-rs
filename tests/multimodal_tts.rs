mod common;

use axum::routing::{get, post};
use axum::{Json, Router};
use common::{
    connect_test_ws, connect_test_ws_with_handler, make_test_config, spawn_bridge,
    spawn_http_router, spawn_mock_png_server, spawn_mock_vcp, spawn_static_jev_systemone,
    MockVcpState, MINI_PNG,
};
use qq_companion_rs::service::BridgeService;
use qq_companion_rs::store::Store;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tempfile::TempDir;

/// 5. 多模态验收测试：DeepSeek-V4.1-Flash 原生看图（私聊纯图 / 群聊引用他人图片 / NapCat get_image 回源）+ QQ 语音条转写
#[tokio::test]
async fn test_multimodal_native_vision_and_voice_ptt() {
    let pic_url = spawn_mock_png_server("/pic.png").await;

    let tmp = TempDir::new().unwrap();
    let priv_vcp = MockVcpState::new("看到一张小红点图！");
    let grp_vcp = MockVcpState::new("群里的图也看清啦！");
    let priv_url = spawn_mock_vcp(priv_vcp.clone()).await;
    let grp_url = spawn_mock_vcp(grp_vcp.clone()).await;

    let mut cfg = make_test_config(&tmp, priv_url, grp_url);
    cfg.enable_image = true;
    cfg.enable_asr = true;
    cfg.group_daily_limit = 20;
    cfg.private_daily_limit = 20;
    cfg.model_call_daily_limit = 40;

    let store = Store::open(&cfg.data_dir, cfg.timezone_offset_hours).unwrap();
    let now_ts = 1_763_600_000i64;
    let svc = BridgeService::new(cfg.clone(), store)
        .unwrap()
        .with_test_hooks(
            Arc::new(move || now_ts),
            Arc::new(|_| Some(0.99)),
            Duration::from_secs(2),
        );

    let addr = spawn_bridge(svc).await;
    let png_b64 = qq_companion_rs::media::base64_encode(MINI_PNG);
    let mut ws = connect_test_ws_with_handler(addr, &cfg.onebot_token, move |v| {
        let action = v.get("action").and_then(|a| a.as_str()).unwrap_or("");
        let data = match action {
            "get_image" => json!({ "base64": png_b64 }),
            "fetch_ptt_text" => json!({ "text": "小星今晚一起吃烧烤吗" }),
            _ => json!({ "message_id": 7701 }),
        };
        let forward = action == "send_private_msg" || action == "send_group_msg";
        (data, forward)
    })
    .await;

    // 1) 私聊直接发纯图片（无文字，通过 HTTP URL 拉取） -> 自动组装 image_url data:image/png;base64,...
    ws.send_event(json!({
        "post_type": "message", "message_type": "private",
        "message_id": "mm_p1", "user_id": 88888, "time": now_ts,
        "message": [{ "type": "image", "data": { "file": "a.png", "url": pic_url } }]
    }));
    let r1 = ws.recv_outbound().await;
    assert_eq!(r1["params"]["message"][0]["data"]["text"], "看到一张小红点图！");
    let p_req_val = priv_vcp.last_request().unwrap();
    assert_eq!(
        p_req_val["model"], "priv-agent",
        "原生多模态架构下带图消息直达私聊主脑，不再换挡至旧视觉副驾"
    );
    let p_req = p_req_val.to_string();
    assert!(
        p_req.contains("data:image/png;base64,"),
        "私聊图片必须转为原生 image_url data URI 发往模型"
    );

    // 2) 群友先单独发一张图（URL 失效，需走 NapCat get_image base64 兜底），此时不触发 5% 盲抽；
    //    随后另一名群友“引用回复”这张图并 @猫猫 提问 -> 自动抓取被引用图片喂给模型！
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "mm_g_img", "user_id": 20001, "time": now_ts,
        "sender": { "card": "阿伟" },
        "message": [{ "type": "image", "data": { "file": "expired_ntqq_img" } }]
    }));
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert_eq!(grp_vcp.call_count(), 0, "普通群纯图片绝不盲抽耗费额度");

    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "mm_g_ask", "user_id": 20002, "time": now_ts,
        "sender": { "card": "小林" },
        "message": [
            { "type": "reply", "data": { "id": "mm_g_img" } },
            { "type": "at", "data": { "qq": "10001" } },
            { "type": "text", "data": { "text": "帮我认下阿伟发的图是啥" } }
        ]
    }));
    let r2 = ws.recv_outbound().await;
    assert_eq!(r2["params"]["message"][0]["data"]["text"], "群里的图也看清啦！");
    let g_req = grp_vcp.last_request().unwrap().to_string();
    assert!(
        g_req.contains("data:image/png;base64,"),
        "引用他人图片 @ 机器人时必须自动通过 get_image 拿到原图发往模型"
    );

    // 3) 私聊发送 QQ 语音条 -> 自动调用 NapCat fetch_ptt_text 转写并回答
    priv_vcp.enqueue_reply("好呀我要吃烤羊肉串！");
    ws.send_event(json!({
        "post_type": "message", "message_type": "private",
        "message_id": "9901", "user_id": 88888, "time": now_ts,
        "message": [{ "type": "record", "data": { "file": "voice.amr" } }]
    }));
    let r3 = ws.recv_outbound().await;
    assert_eq!(r3["params"]["message"][0]["data"]["text"], "好呀我要吃烤羊肉串！");
    let p_voice_req = priv_vcp.last_request().unwrap();
    assert_eq!(
        p_voice_req["model"], "priv-agent",
        "无图消息应继续使用主力满血文本旗舰模型（deepseek-v4-pro）"
    );
    assert!(
        p_voice_req.to_string().contains("小星今晚一起吃烧烤吗"),
        "QQ 语音条应被自动转写为文本送入模型"
    );
}

/// 11. 小星 2.1：未 @ 群友真实晒图（sub_type=0）主动走 Flash 看图接梗 + 表情包（sub_type=1）继续严拦截 + 同人图文自动关联
#[tokio::test]
async fn test_v21_proactive_real_photo_chime_and_sticker_block() {
    let pic_url = spawn_mock_png_server("/aram.png").await;
    let pic_url_2 = common::spawn_mock_png_server_variant("/aram2.png", b"v21_img2").await;
    // 模拟 4 维 Jev Rubric 端点（用于激活 Jev 模式，hook=0.82 可越过发言后 90~240s 的 0.70+0.10 惩罚门槛）
    let jev_url = spawn_static_jev_systemone(0.10, 0.22, 0.05, 0.82).await;

    let tmp = TempDir::new().unwrap();
    let priv_vcp = MockVcpState::new("私聊");
    let grp_vcp = MockVcpState::new("你这回血比对面星妈还离谱");
    let priv_url = spawn_mock_vcp(priv_vcp).await;
    let grp_url = spawn_mock_vcp(grp_vcp.clone()).await;

    let mut cfg = make_test_config(&tmp, priv_url, grp_url);
    cfg.enable_image = true;
    cfg.jev_endpoint = jev_url;
    cfg.jev_api_key = "sk-test-jev".to_string();
    cfg.random_reply_cooldown_seconds = 0;
    cfg.random_reply_daily_limit = 20;
    cfg.group_daily_limit = 20;
    cfg.model_call_daily_limit = 40;
    cfg.user_cooldown_seconds = 0;

    let store = Store::open(&cfg.data_dir, cfg.timezone_offset_hours).unwrap();
    let fake_now = Arc::new(AtomicI64::new(1_764_200_000));
    let now_clone = fake_now.clone();

    let svc = BridgeService::new(cfg.clone(), store)
        .unwrap()
        .with_test_hooks(
            Arc::new(move || now_clone.load(Ordering::SeqCst)),
            Arc::new(|msg| {
                if msg.platform_message_id == "photo_chime_skip" {
                    Some(0.95) // 第一张图未命中主动看图，但留在缓存中供 5 秒后同人配文关联
                } else {
                    Some(0.10) // 命中主动看图 / 公共话题
                }
            }),
            Duration::from_secs(2),
        );

    let addr = spawn_bridge(svc).await;
    let mut ws = connect_test_ws(addr, &cfg.onebot_token, 9501).await;

    // 1) 纯 QQ 动画表情包（sub_type=1）即使没在冷却也绝不触发主动看图！
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "pure_sticker_1", "user_id": 20001, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "陈哥" },
        "message": [{ "type": "image", "data": { "file": "meme.gif", "url": pic_url, "sub_type": 1, "summary": "[动画表情]" } }]
    }));
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(grp_vcp.call_count(), 0, "纯表情包严禁触发主动看图");

    // 2) 未 @ 真实战绩截图（sub_type=0）-> 非 DashScope 测试代理一跳直达群休闲档（不再走旧双模接力）
    grp_vcp.enqueue_reply("你这回血比对面星妈还离谱");
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "real_photo_chime_1", "user_id": 20001, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "陈哥" },
        "message": [{ "type": "image", "data": { "file": "aram.png", "url": pic_url, "sub_type": 0 } }]
    }));
    let r1 = ws.recv_outbound().await;
    assert_eq!(
        r1["params"]["message"][0]["data"]["text"],
        "你这回血比对面星妈还离谱"
    );
    assert_eq!(
        grp_vcp.call_count(),
        1,
        "未 @ 真实晒图主动接梗一跳直出"
    );
    let req1 = grp_vcp.last_request().unwrap();
    assert_eq!(req1["model"], "grp-casual-flash");
    assert!(req1.to_string().contains("data:image/png;base64,"));

    // 3) 过了主动冷却后，同一人先发一张图（模型自主返回 <NO_REPLY> 保持沉默），5 秒后再发一句配文 -> 自动把刚才那张真图带上一起看！
    fake_now.fetch_add(120, Ordering::SeqCst);
    grp_vcp.enqueue_reply("<NO_REPLY>");
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "photo_chime_skip", "user_id": 20002, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "阿杰" },
        "message": [{ "type": "image", "data": { "file": "aram2.png", "url": pic_url_2, "sub_type": 0 } }]
    }));
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(
        grp_vcp.call_count(),
        2,
        "真实图片应交由模型语义自主扫图判断"
    );
    assert!(
        ws.try_recv_outbound().is_err(),
        "模型返回 <NO_REPLY> 时绝不发往 QQ 群"
    );

    fake_now.fetch_add(5, Ordering::SeqCst);
    grp_vcp.enqueue_reply("两根内存900块富哥果然不看行情");
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "caption_after_photo", "user_id": 20002, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "阿杰" },
        "message": "你们顶着这个价格买电脑吗"
    }));
    let r2 = ws.recv_outbound().await;
    assert_eq!(
        r2["params"]["message"][0]["data"]["text"],
        "两根内存900块富哥果然不看行情"
    );
    let req2 = grp_vcp.last_request().unwrap();
    assert!(
        req2.to_string().contains("data:image/png;base64,"),
        "同一群友先发图 5 秒后再补配文时，必须自动关联刚才那张真实图片"
    );
}

/// 4.16 v2.5.0 阿里云百炼 Qwen 原生多模态双核引擎验证：
/// 1) 明确 @点名（日常短句）-> qwen4-max + enable_thinking=false + 不发 reasoning_effort/tools/enable_search；
/// 2) 明确 @点名带原图 -> 原生多模态一跳直出 qwen4-max（带 image_url、绝不经 Flash 二次转写、绝不降级到 Flash）；
/// 3) 正经咨询/对比提问 -> qwen4-max + enable_thinking=true + thinking_budget=2048 + enable_search=true (turbo)；
/// 4) 日常主动冒泡 -> qwen3.7-plus + enable_thinking=false + 无 enable_search；
/// 5) 未 @ 随手晒图 -> 先过 qwen3.7-flash (enable_thinking=false) 过滤，NO 零主脑，YES 原图喂给 qwen3.7-plus；
/// 6) 后台长期记忆提炼 -> 自动走 qwen3.7-flash + enable_thinking=false（不浪费 qwen4-max 额度）。
#[tokio::test]
async fn test_v25_dashscope_qwen_dual_core_native_multimodal() {
    let jev_url = spawn_static_jev_systemone(0.10, 0.15, 0.05, 0.85).await;
    // 提供本地测试 PNG 供原生看图下载（区分表情包与战绩截图两张不同图片的 SHA-256 指纹）
    let pic_url = spawn_mock_png_server("/pic.png").await;
    let score_pic_url = common::spawn_mock_png_server_variant("/score.png", b"v25_score").await;

    let tmp = TempDir::new().unwrap();
    let priv_vcp = MockVcpState::new("私聊回复");
    let grp_vcp = MockVcpState::new("群聊回复");
    let priv_url = spawn_mock_vcp(priv_vcp.clone()).await;
    let grp_url = spawn_mock_vcp(grp_vcp.clone()).await;

    let mut cfg = make_test_config(&tmp, priv_url, grp_url);
    cfg.vcp_private_agent = "qwen4-max".to_string();
    cfg.vcp_group_agent = "qwen4-max".to_string();
    cfg.vcp_group_casual_agent = "qwen3.7-plus".to_string();
    cfg.vcp_vision_agent = "qwen3.7-flash".to_string();
    cfg.enable_image = true;
    cfg.enable_web_search = true;
    cfg.enable_long_term_memory = true;
    cfg.memory_distill_batch_size = 60;
    cfg.jev_endpoint = jev_url;
    cfg.jev_api_key = "test-jev-key".to_string();
    cfg.group_debounce_ms = 0;
    cfg.user_cooldown_seconds = 0;
    cfg.group_followup_cooldown_seconds = 0;
    cfg.random_reply_cooldown_seconds = 0;
    cfg.random_reply_daily_limit = 20;
    cfg.group_daily_limit = 30;
    cfg.model_call_daily_limit = 50;

    let store = Store::open(&cfg.data_dir, cfg.timezone_offset_hours).unwrap();
    store
        .upsert_memory_profile(
            "group_70001",
            "88888",
            "Voyager",
            "阿远、阿明",
            "拉机器人进群的熟人老友",
            1_764_500_000,
        )
        .unwrap();
    let fake_now = Arc::new(AtomicI64::new(1_764_500_000));
    let clock = fake_now.clone();
    let svc = BridgeService::new(cfg.clone(), store.clone())
        .unwrap()
        .with_test_hooks(
            Arc::new(move || clock.load(Ordering::SeqCst)),
            Arc::new(|_| Some(0.99)),
            Duration::from_secs(2),
        );

    let addr = spawn_bridge(svc).await;
    let mut ws = connect_test_ws(addr, &cfg.onebot_token, 9801).await;

    // 1) 明确 @点名 + 原图 -> 必须 1 跳直出原生多模态 qwen4-max（带 image_url、enable_thinking=false、绝不发 reasoning_effort！）
    grp_vcp.enqueue_reply("特别周、小栗帽、麦昆和米浴，一眼认全捏");
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "qwen_img_mention", "user_id": 88888, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "Voyager" },
        "message": [
            { "type": "image", "data": { "file": "uma.png", "url": pic_url, "sub_type": 0 } },
            { "type": "at", "data": { "qq": "10001" } },
            { "type": "text", "data": { "text": " 图上都是谁" } }
        ]
    }));
    let r1 = ws.recv_outbound().await;
    assert_eq!(
        r1["params"]["message"][0]["data"]["text"],
        "特别周、小栗帽、麦昆和米浴，一眼认全捏"
    );
    assert_eq!(
        grp_vcp.call_count(),
        1,
        "DashScope 原生多模态 @问图应一跳直出，不走二次转写"
    );
    let req1 = grp_vcp.all_requests()[0].clone();
    assert_eq!(req1["model"], "qwen4-max");
    assert_eq!(req1["enable_thinking"], false);
    assert!(
        req1.get("reasoning_effort").is_none(),
        "DashScope 请求严禁携带 DeepSeek 专属 reasoning_effort"
    );
    assert!(
        !req1.to_string().contains("deepseek_web_search"),
        "DashScope 请求严禁携带 deepseek_web_search tools"
    );
    let req1_sys = req1["messages"][0]["content"].as_str().unwrap_or("");
    assert!(
        req1_sys.contains("发言人：Voyager(QQ:88888)（本群外号：阿远、阿明；熟人本人")
            && req1_sys.contains("严禁喊“号主”")
            && !req1_sys.contains("别当着他面把他当旁人"),
        "动态尾部发言人栏应贴脸标明外号与熟人身份防脸盲，同时不在近因区强推偏心话术绑架回复率"
    );
    assert!(
        req1["messages"][1]["content"]
            .to_string()
            .contains("image_url")
            && req1["messages"][1]["content"]
                .to_string()
                .contains("2073600"),
        "原图必须直接送入 qwen4-max 原生视觉通道，且附带 DashScope max_pixels=2073600（1080p 级高清晰度）"
    );

    // 2) 正经深度咨询 @点名 + 显式记住 -> qwen4-max 开 enable_thinking=true + thinking_budget=2048 + enable_search=true(turbo)；
    //    后台记忆提炼自动走 qwen3.7-plus + enable_thinking=false（防超小模型串写群友身份）！
    fake_now.fetch_add(150, Ordering::SeqCst);
    grp_vcp.enqueue_reply("5080省电，4090显存大，帮你记下啦");
    grp_vcp.enqueue_reply(r#"{"profiles":[],"notes":[{"topic_key":"显卡对比","content":"阿明对比了5080和4090","keywords":"5080,4090","importance":3}]}"#);
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "qwen_deep_q", "user_id": 20001, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "阿明" },
        "message": [
            { "type": "at", "data": { "qq": "10001" } },
            { "type": "text", "data": { "text": " 帮我对比一下RTX 5080和4090优缺点并记住？" } }
        ]
    }));
    let _r2 = ws.recv_outbound().await;
    tokio::time::sleep(Duration::from_millis(250)).await;

    let all2 = grp_vcp.all_requests();
    assert_eq!(
        all2.len(),
        3,
        "深度提问 1 次主脑 + 1 次后台提炼（无外部搜证副驾！）"
    );
    assert_eq!(all2[1]["model"], "qwen4-max");
    assert_eq!(all2[1]["enable_thinking"], true);
    assert_eq!(all2[1]["thinking_budget"], 2048);
    assert_eq!(all2[1]["enable_search"], true);
    assert_eq!(all2[1]["search_options"]["search_strategy"], "turbo");
    assert_eq!(all2[1]["search_options"]["forced_search"], false);
    assert_eq!(
        all2[2]["model"], "qwen3.7-plus",
        "DashScope 后台记忆提炼应走 qwen3.7-plus 防串写身份"
    );
    assert_eq!(all2[2]["enable_thinking"], false);

    // 2.5) 混动 + 无关键词自主联网核心验证：日常短句 @点名闲聊 -> 留在 qwen3.7-plus 吃满单模型缓存，挂载 enable_search=true + forced_search=false 交给模型自主判断！
    fake_now.fetch_add(150, Ordering::SeqCst);
    grp_vcp.enqueue_reply("在呢，刚端上热乎饭呢");
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "qwen_casual_mention", "user_id": 20001, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "阿明" },
        "message": [
            { "type": "at", "data": { "qq": "10001" } },
            { "type": "text", "data": { "text": " 在吗？吃晚饭了吗？" } }
        ]
    }));
    let _r2b = ws.recv_outbound().await;
    let all2b = grp_vcp.all_requests();
    assert_eq!(all2b.len(), 4);
    assert_eq!(
        all2b[3]["model"], "qwen3.7-plus",
        "日常短句 @斗嘴应留在 qwen3.7-plus 集中吃满缓存省钱"
    );
    assert_eq!(all2b[3]["enable_thinking"], false);
    assert_eq!(
        all2b[3]["enable_search"], true,
        "纯文本对话应默认挂载自主语义联网（不搜 0 费用）"
    );
    assert_eq!(all2b[3]["search_options"]["forced_search"], false);

    // 3) 日常主动冒泡 -> 走 qwen3.7-plus + enable_thinking=false + 自主语义联网 forced_search=false
    fake_now.fetch_add(300, Ordering::SeqCst);
    grp_vcp.enqueue_reply("这波确实离谱捏");
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "qwen_random_1", "user_id": 20002, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "阿杰" },
        "message": "今晚杀猪局竟然没人鸽太难得了"
    }));
    let _r3 = ws.recv_outbound().await;
    let all3 = grp_vcp.all_requests();
    assert_eq!(all3.len(), 5);
    assert_eq!(all3[4]["model"], "qwen3.7-plus", "日常主动冒泡应走极速 qwen3.7-plus");
    assert_eq!(all3[4]["enable_thinking"], false);
    assert_eq!(all3[4]["enable_search"], true);
    assert_eq!(all3[4]["search_options"]["forced_search"], false);
    let req3_sys = all3[4]["messages"][0]["content"].as_str().unwrap_or("");
    assert!(
        req3_sys.contains("【本轮观察到的最新发言人")
            && !req3_sys.contains("【本轮唯一需要回应的目标发言人"),
        "主动冒泡/跟进唤醒应使用中性观察者标题，不把 <NO_REPLY> 判定扭曲成强制必回"
    );

    // 4) 未 @ 随手晒图：先走 qwen3.7-flash 过滤（附带 max_pixels=313600），判 NO 零主脑消耗；再发一张判 YES -> 原图直喂 qwen3.7-plus！
    fake_now.fetch_add(300, Ordering::SeqCst);
    grp_vcp.enqueue_reply("[WORTH_COMMENT: NO]");
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "qwen_rand_sticker", "user_id": 20002, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "阿杰" },
        "message": [{ "type": "image", "data": { "file": "meme.png", "url": pic_url, "sub_type": 0 } }]
    }));
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        grp_vcp.call_count(),
        6,
        "判 NO 表情包只调 1 次 qwen3.7-flash，零主脑调用"
    );
    assert_eq!(grp_vcp.all_requests()[5]["model"], "qwen3.7-flash");
    assert_eq!(grp_vcp.all_requests()[5]["enable_thinking"], false);
    assert!(
        grp_vcp.all_requests()[5]["messages"][1]["content"]
            .to_string()
            .contains("313600"),
        "表情包初筛应限制 max_pixels=313600 极省视觉 Token"
    );

    fake_now.fetch_add(60, Ordering::SeqCst);
    grp_vcp.enqueue_reply("[WORTH_COMMENT: YES]\n一张战绩截图");
    grp_vcp.enqueue_reply("这战绩看着有点惨烈捏");
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "qwen_rand_good_photo", "user_id": 20002, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "阿杰" },
        "message": [{ "type": "image", "data": { "file": "score.png", "url": score_pic_url, "sub_type": 0 } }]
    }));
    let _r4 = ws.recv_outbound().await;
    let all5 = grp_vcp.all_requests();
    assert_eq!(all5.len(), 8);
    assert_eq!(all5[6]["model"], "qwen3.7-flash");
    assert_eq!(all5[7]["model"], "qwen3.7-plus");
    assert!(
        all5[7]["messages"][1]["content"]
            .to_string()
            .contains("image_url")
            && all5[7]["messages"][1]["content"]
                .to_string()
                .contains("1003520"),
        "过审的 GroupRandom 随缘晒图应传给原生多模态主脑（带 1MP max_pixels=1003520）"
    );
}

/// 4.17 v2.6.0 模型自主语音（MiniMax Speech 2.8 Turbo 09b）+ 防烧钱护栏与纯文字降级验收：
/// 1) 模型自主带 `[VOICE]` 与 `(chuckle)` -> 调用 MiniMax TTS 接口并发送 OneBot `record` 语音条（base64://...）；
/// 2) 群友显式要求“发条语音听听”（即使模型漏写 `[VOICE]`）-> 仍强制走 TTS 发语音条；
/// 3) 达到 `tts_daily_limit` 或含网址/超字数 -> 自动无缝回退为纯文字，且剥离 `[VOICE]` 与 `(chuckle)` 绝不泄露原始标签！
#[tokio::test]
async fn test_v26_model_driven_minimax_tts_voice_and_guardrails() {
    let tmp = TempDir::new().unwrap();
    let priv_vcp = MockVcpState::new("ok");
    let grp_vcp = MockVcpState::new("ok");
    let priv_url = spawn_mock_vcp(priv_vcp.clone()).await;
    let grp_url = spawn_mock_vcp(grp_vcp.clone()).await;

    let audio_bytes: Vec<u8> = b"ID3\x04\x00\x00\x00\x00\x00\x00TESTMP3".to_vec();
    let audio_bytes_c = audio_bytes.clone();
    let audio_app = Router::new().route(
        "/audio/tts.mp3",
        get(move || {
            let b = audio_bytes_c.clone();
            async move { b }
        }),
    );
    let audio_addr = spawn_http_router(audio_app).await;
    let audio_url = format!("http://{audio_addr}/audio/tts.mp3");

    // Mock 百炼 Qwen-Audio TTS HTTP 服务（返回音频 URL）
    let tts_reqs: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let tts_reqs_c = tts_reqs.clone();
    let audio_url_c = audio_url.clone();
    let tts_app = Router::new().route(
        "/api/v1/services/audio/tts/SpeechSynthesizer",
        post(move |Json(body): Json<Value>| {
            let store = tts_reqs_c.clone();
            let url = audio_url_c.clone();
            async move {
                store.lock().unwrap().push(body);
                Json(json!({
                    "output": {
                        "finish_reason": "stop",
                        "audio": { "url": url, "data": "" }
                    }
                }))
            }
        }),
    );
    let tts_addr = spawn_http_router(tts_app).await;

    let mut cfg = make_test_config(&tmp, priv_url, grp_url);
    cfg.vcp_group_agent = "qwen4-max".to_string();
    cfg.vcp_group_casual_agent = "qwen3.7-plus".to_string();
    cfg.enable_tts = true;
    cfg.tts_endpoint = format!("http://{tts_addr}/api/v1/services/audio/tts/SpeechSynthesizer");
    cfg.tts_model = "qwen-audio-3.1-tts-plus".to_string();
    cfg.tts_voice_id = "qwen-tts-vd-test-voice".to_string();
    cfg.tts_max_chars = 60;
    cfg.tts_daily_limit = 2;
    cfg.tts_cooldown_seconds = 120;
    cfg.group_debounce_ms = 0;
    cfg.user_cooldown_seconds = 0;
    cfg.group_daily_limit = 20;
    cfg.model_call_daily_limit = 30;

    let store = Store::open(&cfg.data_dir, cfg.timezone_offset_hours).unwrap();
    let fake_now = Arc::new(AtomicI64::new(1_764_600_000));
    let clock = fake_now.clone();
    let svc = BridgeService::new(cfg.clone(), store)
        .unwrap()
        .with_test_hooks(
            Arc::new(move || clock.load(Ordering::SeqCst)),
            Arc::new(|_| Some(0.99)),
            Duration::from_secs(2),
        );

    let addr = spawn_bridge(svc).await;
    let mut ws = connect_test_ws(addr, &cfg.onebot_token, 9901).await;

    // 1) 模型自主选择发语音（[VOICE] + (chuckle)）-> 调用 MiniMax 2.8 Turbo 09b 并发送 OneBot `record` 语音条！
    grp_vcp.enqueue_reply("[VOICE] 哎呀阿远，(chuckle) 活儿干得漂亮才是真性价比");
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "tts_auto_1", "user_id": 88888, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "阿明" },
        "message": [
            { "type": "at", "data": { "qq": "10001" } },
            { "type": "text", "data": { "text": " 算盘打得响不响" } }
        ]
    }));
    let r1 = ws.recv_outbound().await;
    assert_eq!(
        r1["params"]["message"][0]["type"], "record",
        "模型自主带 [VOICE] 应发 QQ 语音条"
    );
    assert!(
        r1["params"]["message"][0]["data"]["file"]
            .as_str()
            .unwrap_or("")
            .starts_with("base64://"),
        "语音条应通过 base64:// 传给 NapCat 本地转码"
    );
    {
        let reqs = tts_reqs.lock().unwrap();
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0]["model"], "qwen-audio-3.1-tts-plus");
        assert_eq!(reqs[0]["input"]["voice"], "qwen-tts-vd-test-voice");
        assert!(
            !reqs[0]["input"]["text"]
                .as_str()
                .unwrap_or("")
                .contains("(chuckle)"),
            "送给 Qwen-Audio TTS 的文本应自动剥离旧版 (chuckle) 标签"
        );
    }

    // 2) 群友在自发冷却期内显式说“发条语音听听”（即使模型漏写 [VOICE]）-> 跳过自发冷却，依然发语音条！
    fake_now.fetch_add(10, Ordering::SeqCst);
    grp_vcp.enqueue_reply("听见没，本学姐这声线稳得很");
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "tts_explicit_2", "user_id": 88888, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "阿明" },
        "message": [
            { "type": "at", "data": { "qq": "10001" } },
            { "type": "text", "data": { "text": " 发条语音给我听听" } }
        ]
    }));
    let r2 = ws.recv_outbound().await;
    assert_eq!(
        r2["params"]["message"][0]["type"], "record",
        "显式要求发语音应跳过自发冷却发语音条"
    );
    assert_eq!(tts_reqs.lock().unwrap().len(), 2);

    // 3) 已达 tts_daily_limit=2，此时模型再带 [VOICE] + (chuckle) -> 自动无缝降级为纯文字，且绝不泄露 `[VOICE]` 或 `(chuckle)`！
    fake_now.fetch_add(200, Ordering::SeqCst);
    grp_vcp.enqueue_reply("[VOICE] 哈哈，(chuckle) 今天嗓子歇会儿改打字");
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "tts_quota_fallback_3", "user_id": 88888, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "阿明" },
        "message": [
            { "type": "at", "data": { "qq": "10001" } },
            { "type": "text", "data": { "text": " 再发条语音听听" } }
        ]
    }));
    let r3 = ws.recv_outbound().await;
    assert_eq!(
        r3["params"]["message"][0]["type"], "text",
        "超出每日语音配额应无缝降级为纯文字"
    );
    let txt3 = r3["params"]["message"][0]["data"]["text"]
        .as_str()
        .unwrap_or("");
    assert!(
        !txt3.contains("[VOICE]") && !txt3.contains("(chuckle)"),
        "降级纯文字严禁泄露 [VOICE] 或 (chuckle) 标签: {txt3}"
    );
    assert!(txt3.contains("今天嗓子歇会儿改打字"));
    assert_eq!(
        tts_reqs.lock().unwrap().len(),
        2,
        "超日配额后严禁继续调用付费 TTS API"
    );
}

#[tokio::test]
async fn test_v29_forward_msg_expansion_and_bare_image_autonomous_search() {
    let tmp = TempDir::new().unwrap();
    let _priv_vcp = MockVcpState::default();
    let grp_vcp = MockVcpState::default();
    let priv_url = spawn_mock_vcp(_priv_vcp.clone()).await;
    let grp_url = spawn_mock_vcp(grp_vcp.clone()).await;
    let pic_url = spawn_mock_png_server("/m7.png").await;

    let mut cfg = make_test_config(&tmp, priv_url, grp_url);
    cfg.vcp_private_agent = "qwen4-max".to_string();
    cfg.vcp_group_agent = "qwen4-max".to_string();
    cfg.vcp_group_casual_agent = "qwen4-max".to_string();
    cfg.vcp_vision_agent = "qwen3.7-flash".to_string();
    cfg.enable_image = true;
    cfg.enable_web_search = true;
    cfg.jev_endpoint = "http://127.0.0.1:1/unused".to_string();
    cfg.jev_api_key = "test-jev-key".to_string();
    cfg.group_debounce_ms = 0;
    cfg.user_cooldown_seconds = 0;
    cfg.random_reply_rate = 1.0;

    let store = Store::open(&cfg.data_dir, cfg.timezone_offset_hours).unwrap();
    let fake_now = Arc::new(AtomicI64::new(1_764_900_000));
    let clock = fake_now.clone();
    let svc = BridgeService::new(cfg.clone(), store)
        .unwrap()
        .with_test_hooks(
            Arc::new(move || clock.load(Ordering::SeqCst)),
            Arc::new(|_| Some(0.01)),
            Duration::from_secs(2),
        );

    let addr = spawn_bridge(svc).await;
    let mut ws = connect_test_ws_with_handler(addr, &cfg.onebot_token, |v| {
        let action = v.get("action").and_then(|a| a.as_str()).unwrap_or("");
        let data = if action == "get_forward_msg" {
            json!({
                "messages": [
                    {
                        "sender": { "card": "小星", "nickname": "小星" },
                        "message": [{ "type": "text", "data": { "text": "偷喝冰可乐的确实是队长" } }]
                    },
                    {
                        "sender": { "card": "小星", "nickname": "小星" },
                        "message": [{ "type": "text", "data": { "text": "昨晚喝冰可乐顺手把盖子藏了" } }]
                    }
                ]
            })
        } else {
            json!({ "message_id": 9971 })
        };
        (data, action != "get_forward_msg")
    })
    .await;

    // 1) 群友发 [转发消息]（无文字）-> 自动调 get_forward_msg 展开并存入群聊上下文，不盲目抢答
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v29_fwd_1", "user_id": 20002, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "阿涛" },
        "message": [{ "type": "forward", "data": { "id": "7710627665021085521" } }]
    }));
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        grp_vcp.call_count(),
        0,
        "未点名的纯转发记录应静默展开入上下文，不瞎抢答"
    );

    // 2) 群友紧接着 @小星 “你自己看，按这么算你不就是队长” -> 模型上下文中必须能逐字看到完整转发聊天记录！
    fake_now.fetch_add(15, Ordering::SeqCst);
    grp_vcp.enqueue_reply("哈哈被你用三段论抓包了呀，这波可乐逻辑链我笑服了");
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v29_fwd_2", "user_id": 20002, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "阿涛" },
        "message": [
            { "type": "at", "data": { "qq": "10001" } },
            { "type": "text", "data": { "text": " 你自己看，按这么算你不就是队长" } }
        ]
    }));
    let _ = ws.recv_outbound().await;
    let reqs_after_fwd = grp_vcp.all_requests();
    let req1_sys = reqs_after_fwd[0]["messages"][0]["content"]
        .as_str()
        .unwrap_or("");
    assert!(
        req1_sys.contains("[转发聊天记录: 小星: 偷喝冰可乐的确实是队长 | 小星: 昨晚喝冰可乐顺手把盖子藏了]"),
        "合并转发记录必须完整展开写入群聊上下文供小星阅读，实际 sys 尾部: {}",
        &req1_sys[req1_sys.len().saturating_sub(400)..]
    );

    // 3) 群友纯晒新闻/谣言截图（不带文字）-> 视觉初筛放行后，主脑 qwen4-max 必须带 enable_search=true + forced_search=false 以便自主查证真假！
    fake_now.fetch_add(120, Ordering::SeqCst);
    grp_vcp.enqueue_reply("[WORTH_COMMENT: YES]");
    grp_vcp.enqueue_reply("那是22年余承东嘴瓢把每升油说成每度电的老鬼畜啦，真能一度发三度电网都要来进货了");
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v29_bare_pic", "user_id": 20002, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "小赵" },
        "message": [{ "type": "image", "data": { "file": "m7.png", "url": pic_url, "sub_type": 0 } }]
    }));
    let _ = ws.recv_outbound().await;
    let all_reqs = grp_vcp.all_requests();
    assert_eq!(all_reqs.len(), 3);
    assert_eq!(all_reqs[1]["model"], "qwen3.7-flash");
    assert_eq!(all_reqs[2]["model"], "qwen4-max");
    assert_eq!(
        all_reqs[2]["enable_search"], true,
        "纯晒图吃瓜场景必须开放自主语义联网，让 qwen4-max 自己判断要不要查谣言真假"
    );
    assert_eq!(all_reqs[2]["search_options"]["forced_search"], false);
}

/// 4.18 v4.2.0 百炼旗舰 `qwen-audio-3.1-tts-plus` 专属定制声线与跨语种 TTS 验收：
/// 1) 发送标准 SpeechSynthesizer payload（`format=mp3`, `sample_rate=24000`, 无 `language_type` 硬锁）；
/// 2) 自动剥离残留的 MiniMax `(chuckle)` 标签防止念出英文单词；
/// 3) 正确拉取 `output.audio.url` 临时音频并转成 OneBot `record` `base64://...` 外发。
#[tokio::test]
async fn test_v42_qwen_audio_31_tts_custom_voice_and_tag_strip() {
    let tmp = TempDir::new().unwrap();
    let priv_vcp = MockVcpState::new("ok");
    let grp_vcp = MockVcpState::new("ok");
    let priv_url = spawn_mock_vcp(priv_vcp.clone()).await;
    let grp_url = spawn_mock_vcp(grp_vcp.clone()).await;

    let audio_bytes: Vec<u8> = b"ID3\x04\x00\x00\x00\x00\x00\x00MOCKMP3".to_vec();
    let audio_bytes_c = audio_bytes.clone();
    let audio_server_app = Router::new().route(
        "/audio/sample.mp3",
        get(move || {
            let bytes = audio_bytes_c.clone();
            async move { bytes }
        }),
    );
    let audio_addr = spawn_http_router(audio_server_app).await;
    let audio_url = format!("http://{audio_addr}/audio/sample.mp3");

    let tts_reqs: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let tts_reqs_c = tts_reqs.clone();
    let audio_url_c = audio_url.clone();
    let tts_app = Router::new().route(
        "/api/v1/services/audio/tts/SpeechSynthesizer",
        post(move |Json(body): Json<Value>| {
            let store = tts_reqs_c.clone();
            let url = audio_url_c.clone();
            async move {
                store.lock().unwrap().push(body);
                Json(json!({
                    "output": {
                        "finish_reason": "stop",
                        "audio": {
                            "url": url,
                            "data": "",
                            "id": "audio_test_j3"
                        }
                    }
                }))
            }
        }),
    );
    let tts_addr = spawn_http_router(tts_app).await;

    let mut cfg = make_test_config(&tmp, priv_url, grp_url);
    cfg.vcp_group_agent = "qwen4-max".to_string();
    cfg.vcp_group_casual_agent = "qwen4-max".to_string();
    cfg.enable_tts = true;
    // 故意配置旧默认路径前缀，同时验收 resolve_tts_endpoint 自动映射到 SpeechSynthesizer！
    cfg.tts_endpoint =
        format!("http://{tts_addr}/api/v1/services/aigc/multimodal-generation/generation");
    cfg.tts_model = "qwen-audio-3.1-tts-plus".to_string();
    cfg.tts_voice_id = "qwen-audio-3.1-tts-plus-vd-qwenyuj3-test".to_string();
    cfg.tts_max_chars = 90;
    cfg.max_segment_chars = 200;
    cfg.tts_daily_limit = 2;
    cfg.tts_cooldown_seconds = 60;
    cfg.group_debounce_ms = 0;
    cfg.user_cooldown_seconds = 0;
    cfg.group_daily_limit = 20;
    cfg.model_call_daily_limit = 30;

    let store = Store::open(&cfg.data_dir, cfg.timezone_offset_hours).unwrap();
    let fake_now = Arc::new(AtomicI64::new(1_765_000_000));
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

    // 1) 自定义导演词 `[VOICE:清冷戏谑、抑扬顿挫带轻笑]` + `[sigh]`/`[giggles]` + 旧 `(chuckle)`：
    //    透传 `input.instruction`、保留 `[sigh]`/`[giggles]`、剥离旧 `(chuckle)`！
    grp_vcp.enqueue_reply(
        "[VOICE:清冷戏谑、抑扬顿挫带轻笑] まったく、[sigh] (chuckle) [giggles] 今夜だけの特別サービスよ",
    );
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v42_tts_ja", "user_id": 88888, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "阿明" },
        "message": [
            { "type": "at", "data": { "qq": "10001" } },
            { "type": "text", "data": { "text": " 来句日语语音" } }
        ]
    }));

    let r1 = ws.recv_outbound().await;
    assert_eq!(r1["params"]["message"][0]["type"], "record");
    let expected_uri = format!(
        "base64://{}",
        qq_companion_rs::media::base64_encode(&audio_bytes)
    );
    assert_eq!(r1["params"]["message"][0]["data"]["file"], expected_uri);

    {
        let reqs = tts_reqs.lock().unwrap();
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0]["model"], "qwen-audio-3.1-tts-plus");
        assert_eq!(
            reqs[0]["input"]["voice"],
            "qwen-audio-3.1-tts-plus-vd-qwenyuj3-test"
        );
        assert_eq!(
            reqs[0]["input"]["instruction"],
            "清冷戏谑、抑扬顿挫带轻笑"
        );
        assert_eq!(reqs[0]["input"]["format"], "mp3");
        assert_eq!(reqs[0]["input"]["sample_rate"], 24000);
        assert!(
            reqs[0]["input"].get("language_type").is_none(),
            "qwen-audio-3.1-tts-plus 严禁硬锁 Chinese 以免破坏日语跨语种合成"
        );
        let sent_text = reqs[0]["input"]["text"].as_str().unwrap_or("");
        assert!(
            !sent_text.contains("(chuckle)")
                && sent_text.contains("[sigh]")
                && sent_text.contains("[giggles]")
                && sent_text.contains("今夜だけの特別サービスよ"),
            "Qwen-Audio-3.1 应剥离 (chuckle) 同时保留 [sigh]/[giggles] 气口标签: {sent_text}"
        );
    }

    // 2) 未写导演词的普通 `[VOICE]` -> 自动带默认抑扬顿挫 `instruction` 兜底
    fake_now.fetch_add(10, Ordering::SeqCst);
    grp_vcp.enqueue_reply("[VOICE] 行吧行吧，听满意了记得请喝奶茶哦");
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v42_tts_default_inst", "user_id": 88888, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "阿明" },
        "message": [
            { "type": "at", "data": { "qq": "10001" } },
            { "type": "text", "data": { "text": " 再发条语音听听" } }
        ]
    }));
    let r2 = ws.recv_outbound().await;
    assert_eq!(r2["params"]["message"][0]["type"], "record");
    {
        let reqs = tts_reqs.lock().unwrap();
        assert_eq!(reqs.len(), 2);
        let fallback_inst = reqs[1]["input"]["instruction"].as_str().unwrap_or("");
        assert!(
            fallback_inst.contains("抑扬顿挫"),
            "未提供自定义导演词时应自动注入默认抑扬顿挫 instruction: {fallback_inst}"
        );
    }

    // 3) 达到日配额上限降级纯文字 -> `[VOICE:...]`、`[sigh]`、`[giggles]` 必须彻底剥离零泄露！
    fake_now.fetch_add(120, Ordering::SeqCst);
    grp_vcp.enqueue_reply(
        "[VOICE:温柔安抚] 真是拿你没办法，[sigh] 今天先打字聊吧 [giggles] 早点歇着呀",
    );
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v42_tts_fallback_strip", "user_id": 88888, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "阿明" },
        "message": [
            { "type": "at", "data": { "qq": "10001" } },
            { "type": "text", "data": { "text": " 再来条语音呗" } }
        ]
    }));
    let r3 = ws.recv_outbound().await;
    assert_eq!(r3["params"]["message"][0]["type"], "text");
    let txt3 = r3["params"]["message"][0]["data"]["text"]
        .as_str()
        .unwrap_or("");
    assert!(
        !txt3.contains("[VOICE")
            && !txt3.contains("[sigh]")
            && !txt3.contains("[giggles]")
            && txt3.contains("今天先打字聊吧"),
        "降级纯文字严禁泄露任何导演词或演技标签: {txt3}"
    );
}

/// v4.5.0 统一媒体音画桥接端到端验收：
/// 1) 群友未 @ 随手丢 B 站卡片 -> 0 成本 view 元数据富化（[媒体#M1 | B站视频 ...]），0 Omni 调用；
/// 2) 另一群友引用该卡片并 @小星 -> 自动前置直达 360p MP4 -> 百炼临时 OSS -> qwen3.8-omni-flash (fps=1) -> 1 轮直答不强制 web_search；
/// 3) 再次问同一 BV 号 -> 0ms 命中 7 天 SQLite `video_cache`（Omni 计数不增）；
/// 4) 30 分钟长 B 站视频 -> 自动切 DASH 纯音轨 m4a (`input_audio`) 完整听记；
/// 5) 群友先发 QQ 原生 `[视频]`（0 费用登记 `#M3`），随后群友 @小星 追问且不命中前置关键词 -> 主脑自主递小牌牌调 `inspect_media("M3")` 看片回答！
#[tokio::test]
async fn test_v450_unified_media_bridge_bili_adaptive_tiers_cache_and_qq_video_tool() {
    use axum::extract::Query;
    use axum::http::{header, HeaderMap, StatusCode};
    use axum::response::IntoResponse;
    use std::collections::HashMap;
    use std::sync::atomic::AtomicUsize;

    let tmp = TempDir::new().unwrap();

    // 构造合法的最小 MP4/M4A 字节（含 ftyp box 头，长度 >= 512）与合法 JPEG 雪碧图字节（含 FFD8FF 头，长度 >= 512）
    let mut fake_mp4 = vec![0u8; 640];
    fake_mp4[0..12].copy_from_slice(b"\x00\x00\x00\x18ftypisom");
    let fake_mp4_bili = fake_mp4.clone();
    let fake_m4a_bili = fake_mp4.clone();
    let fake_mp4_qq = fake_mp4.clone();
    let mut fake_jpeg = vec![0x11u8; 640];
    fake_jpeg[0..4].copy_from_slice(&[0xFF, 0xD8, 0xFF, 0xE0]);
    let fake_sprite_jpeg = fake_jpeg.clone();

    let oss_upload_count = Arc::new(AtomicUsize::new(0));
    let oss_upload_count_srv = oss_upload_count.clone();
    type OmniReqLog = Arc<Mutex<Vec<(Value, Option<String>)>>>;
    let omni_reqs: OmniReqLog = Arc::new(Mutex::new(Vec::new()));
    let omni_reqs_srv = omni_reqs.clone();
    let max_reqs: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let max_reqs_srv = max_reqs.clone();
    let max_replies: Arc<Mutex<std::collections::VecDeque<Value>>> =
        Arc::new(Mutex::new(std::collections::VecDeque::new()));
    let max_replies_srv = max_replies.clone();

    // 1) Mock 媒体与 B 站 + OSS 上传统一本地服务（拿到地址后再注入 upload_host / stream URL）
    let media_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let media_addr = media_listener.local_addr().unwrap();
    let media_base = format!("http://{media_addr}");

    let media_base_view = media_base.clone();
    let media_base_vs = media_base.clone();
    let media_base_policy = media_base.clone();
    let media_app = Router::new()
        .route(
            "/x/frontend/finger/spi",
            get(|| async {
                Json(json!({
                    "code": 0,
                    "data": {
                        "b_3": "TEST-SPI-BUVID3",
                        "b_4": "TEST-SPI-BUVID4"
                    }
                }))
            }),
        )
        .route(
            "/",
            get(|| async {
                (
                    [(header::SET_COOKIE, "buvid3=TEST-BUVID3-450; Path=/")],
                    "<html>bilibili ok</html>",
                )
            }),
        )
        .route(
            "/x/web-interface/view",
            get(move |Query(q): Query<HashMap<String, String>>| async move {
                let bvid = q.get("bvid").cloned().unwrap_or_default();
                if bvid == "BV1LONG12345" {
                    Json(json!({
                        "code": 0,
                        "data": {
                            "bvid": "BV1LONG12345",
                            "cid": 22222,
                            "title": "30分钟硬核深度拆解显卡架构",
                            "duration": 1800,
                            "tname": "科技数码",
                            "desc": "从头讲透缓存带宽和能效比",
                            "owner": { "name": "极客老张" }
                        }
                    }))
                } else {
                    Json(json!({
                        "code": 0,
                        "data": {
                            "bvid": "BV1NWyVzgE5N",
                            "cid": 11111,
                            "title": "猫咪半夜偷开冰箱全记录",
                            "duration": 161,
                            "tname": "动物圈",
                            "desc": "监控拍到橘猫熟练拉开门把手偷小鱼干",
                            "owner": { "name": "橘猫记录员" }
                        }
                    }))
                }
            }),
        )
        .route(
            "/x/player/playurl",
            get(move |Query(q): Query<HashMap<String, String>>| {
                let base = media_base_view.clone();
                async move {
                    let fnval = q.get("fnval").map(String::as_str).unwrap_or("1");
                    if fnval == "16" {
                        Json(json!({
                            "code": 0,
                            "data": {
                                "dash": {
                                    "audio": [
                                        {
                                            "id": 30280,
                                            "bandwidth": 192000,
                                            "baseUrl": format!("{base}/cdn/long_hi.m4a")
                                        },
                                        {
                                            "id": 30216,
                                            "bandwidth": 64000,
                                            "baseUrl": format!("{base}/cdn/long_64k.m4a")
                                        }
                                    ]
                                }
                            }
                        }))
                    } else {
                        Json(json!({
                            "code": 0,
                            "data": {
                                "durl": [{
                                    "size": 640,
                                    "url": format!("{base}/cdn/short_360p.mp4")
                                }]
                            }
                        }))
                    }
                }
            }),
        )
        .route(
            "/x/player/videoshot",
            get(move || {
                let base = media_base_vs.clone();
                async move {
                    Json(json!({
                        "code": 0,
                        "data": {
                            "img_x_len": 10,
                            "img_y_len": 10,
                            "image": [
                                format!("{base}/cdn/sprite_0.jpg"),
                                format!("{base}/cdn/sprite_1.jpg")
                            ]
                        }
                    }))
                }
            }),
        )
        .route(
            "/cdn/sprite_0.jpg",
            get({
                let bytes = fake_sprite_jpeg.clone();
                move || {
                    let b = bytes.clone();
                    async move { (StatusCode::OK, b).into_response() }
                }
            }),
        )
        .route(
            "/cdn/sprite_1.jpg",
            get(move || {
                let b = fake_sprite_jpeg.clone();
                async move { (StatusCode::OK, b).into_response() }
            }),
        )
        .route(
            "/cdn/short_360p.mp4",
            get(move || {
                let bytes = fake_mp4_bili.clone();
                async move { (StatusCode::OK, bytes).into_response() }
            }),
        )
        .route(
            "/cdn/long_64k.m4a",
            get(move || {
                let bytes = fake_m4a_bili.clone();
                async move { (StatusCode::OK, bytes).into_response() }
            }),
        )
        .route(
            "/cdn/qq_clip.mp4",
            get(move || {
                let bytes = fake_mp4_qq.clone();
                async move { (StatusCode::OK, bytes).into_response() }
            }),
        )
        .route(
            "/api/v1/uploads",
            get(move || {
                let base = media_base_policy.clone();
                async move {
                    Json(json!({
                        "data": {
                            "upload_host": format!("{base}/oss-upload"),
                            "upload_dir": "dashscope-instant/testdir",
                            "oss_access_key_id": "LTAI_TEST",
                            "signature": "SIG_TEST",
                            "policy": "POLICY_TEST",
                            "x_oss_object_acl": "private",
                            "x_oss_forbid_overwrite": "true"
                        }
                    }))
                }
            }),
        )
        .route(
            "/oss-upload",
            post(move || {
                let cnt = oss_upload_count_srv.clone();
                async move {
                    cnt.fetch_add(1, Ordering::SeqCst);
                    StatusCode::OK
                }
            }),
        );
    tokio::spawn(async move {
        let _ = axum::serve(media_listener, media_app).await;
    });

    // 2) Mock DashScope chat/completions（按 model 区分 `qwen3.8-omni-flash` 与 `qwen4-max`）
    let dash_app = Router::new().route(
        "/v1/chat/completions",
        post(move |headers: HeaderMap, Json(body): Json<Value>| {
            let omni_store = omni_reqs_srv.clone();
            let max_store = max_reqs_srv.clone();
            let replies = max_replies_srv.clone();
            async move {
                let model = body["model"].as_str().unwrap_or("");
                if model == "qwen3.8-omni-flash" {
                    let resolve_hdr = headers
                        .get("x-dashscope-ossresourceresolve")
                        .and_then(|v| v.to_str().ok())
                        .map(String::from);
                    omni_store.lock().unwrap().push((body.clone(), resolve_hdr));
                    let body_str = body.to_string();
                    let note = if body_str.contains("\"input_audio\"") {
                        "1) 主讲人系统拆解了新一代显卡 L2 缓存带宽提升与低负载能效比；2) 原话强调“显存位宽缩水靠大缓存兜底，4K 下仍有掉帧风险”；3) 全程无画面纯音轨讲解干货密度很高。"
                    } else if body_str.contains("qq_") {
                        "1) 画面是一只柯基在客厅沙发上蹦迪结果一脚踩空摔进抱枕堆；2) 背景有人大笑喊“又翻车了”；3) 结尾柯基爬起来装作若无其事。"
                    } else {
                        "1) 夜视监控拍到橘猫跳上流理台，用两只前爪钩住冰箱门胶条拉开；2) 铲屎官画外音吐槽“第三回偷小鱼干了”；3) 结尾橘猫叼走整袋冻干丝滑逃跑。"
                    };
                    return Json(json!({
                        "choices": [{ "message": { "role": "assistant", "content": note } }],
                        "usage": {
                            "prompt_tokens": 1200,
                            "completion_tokens": 110,
                            "prompt_tokens_details": { "cached_tokens": 0 }
                        }
                    }));
                }

                max_store.lock().unwrap().push(body);
                let next_msg = replies.lock().unwrap().pop_front().unwrap_or_else(|| {
                    json!({ "role": "assistant", "content": "默认回复" })
                });
                Json(json!({
                    "choices": [{ "message": next_msg }],
                    "usage": {
                        "prompt_tokens": 300,
                        "completion_tokens": 40,
                        "prompt_tokens_details": { "cached_tokens": 200 }
                    }
                }))
            }
        }),
    );
    let dash_addr = spawn_http_router(dash_app).await;
    let dash_v1 = format!("http://{dash_addr}/v1");

    let mut cfg = make_test_config(&tmp, dash_v1.clone(), dash_v1);
    cfg.vcp_private_agent = "qwen4-max".to_string();
    cfg.vcp_group_agent = "qwen4-max".to_string();
    cfg.vcp_group_casual_agent = "qwen4-max".to_string();
    cfg.enable_video = true;
    cfg.vcp_omni_agent = "qwen3.8-omni-flash".to_string();
    cfg.dashscope_uploads_endpoint = format!("{media_base}/api/v1/uploads");
    cfg.video_daily_limit = 10;
    cfg.enable_web_search = true;
    cfg.serper_api_key = "test-serper-key".to_string();
    cfg.enable_web_fetch = false;
    cfg.group_debounce_ms = 0;
    cfg.user_cooldown_seconds = 0;
    cfg.group_daily_limit = 30;
    cfg.model_call_daily_limit = 50;

    let store = Store::open(&cfg.data_dir, cfg.timezone_offset_hours).unwrap();
    let fake_now = Arc::new(AtomicI64::new(1_766_000_000));
    let clock = fake_now.clone();
    let svc = BridgeService::new(cfg.clone(), store.clone())
        .unwrap()
        .with_test_bili_endpoints(format!("{media_base}/"), media_base.clone())
        .with_test_hooks(
            Arc::new(move || clock.load(Ordering::SeqCst)),
            Arc::new(|_| Some(0.99)),
            Duration::from_secs(2),
        );

    let addr = spawn_bridge(svc).await;
    let mut ws = connect_test_ws(addr, &cfg.onebot_token, 9981).await;

    // 场景 1：群友未 @ 随手丢 B 站卡片 -> 0 成本富化进群缓存，0 Omni 调用，0 主脑调用
    let bili_card_json = json!({
        "prompt": "[QQ小程序]哔哩哔哩",
        "meta": {
            "detail_1": {
                "title": "哔哩哔哩",
                "desc": "猫咪半夜偷开冰箱全记录",
                "qqdocurl": "https://www.bilibili.com/video/BV1NWyVzgE5N"
            }
        }
    })
    .to_string();
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v450_bili_card", "user_id": 20001, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "小方" },
        "message": [{ "type": "json", "data": { "data": bili_card_json } }]
    }));
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(omni_reqs.lock().unwrap().len(), 0, "未 @ 群友随手丢卡片绝不能自动跑 Omni");
    assert_eq!(max_reqs.lock().unwrap().len(), 0, "未 @ 随手分享不触发主脑");

    // 场景 2：群友引用该卡片并 @小星 评价 -> 自动前置跑 360p MP4 Omni (fps=1) + 不锁 web_search + 1 轮直答！
    max_replies
        .lock()
        .unwrap()
        .push_back(json!({ "role": "assistant", "content": "这橘猫拉门钩胶条熟练得像惯犯呀，连冻干带袋端走太离谱了" }));
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v450_bili_ask1", "user_id": 20002, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "小林" },
        "message": [
            { "type": "reply", "data": { "id": "v450_bili_card" } },
            { "type": "at", "data": { "qq": "10001" } },
            { "type": "text", "data": { "text": " 评价一下这个视频" } }
        ]
    }));
    let r1 = ws.recv_outbound().await;
    assert!(
        r1["params"]["message"][0]["data"]["text"]
            .as_str()
            .unwrap_or("")
            .contains("橘猫"),
        "主脑应结合 Omni 视频速记自然回复"
    );
    {
        let o_reqs = omni_reqs.lock().unwrap();
        assert_eq!(o_reqs.len(), 1, "首次点播应触发 1 次 Omni 分析");
        assert_eq!(o_reqs[0].1.as_deref(), Some("enable"));
        assert_eq!(o_reqs[0].0["enable_thinking"], false);
        assert_eq!(o_reqs[0].0["stream"], false);
        let content_arr = o_reqs[0].0["messages"][0]["content"].as_array().unwrap();
        assert_eq!(content_arr[0]["type"], "video_url");
        assert!(content_arr[0]["video_url"]["url"]
            .as_str()
            .unwrap_or("")
            .starts_with("oss://dashscope-instant/testdir/"));
        assert_eq!(content_arr[0]["fps"], 1.0);
    }
    {
        let m_reqs = max_reqs.lock().unwrap();
        assert_eq!(m_reqs.len(), 1, "前置直达应 1 轮完成回复，不浪费工具轮");
        assert_eq!(
            m_reqs[0]["tool_choice"], "auto",
            "前置拿到视频速记后绝不能被 has_link_or_card 强制锁定 web_search"
        );
        let sys_txt = m_reqs[0]["messages"][0]["content"].as_str().unwrap_or("");
        assert!(
            sys_txt.contains("[媒体#M1 | B站视频 BV1NWyVzgE5N")
                && sys_txt.contains("橘猫记录员")
                && sys_txt.contains("2分41秒"),
            "群聊上下文中必须带有 0 成本富化的 B 站元数据与小牌牌: {sys_txt}"
        );
        assert!(
            sys_txt.contains("【附带视频音画速记") && sys_txt.contains("叼走整袋冻干"),
            "主脑系统提示尾挂区必须注入 Omni 音画速记"
        );
        let tool_names: Vec<&str> = m_reqs[0]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["function"]["name"].as_str())
            .collect();
        assert!(
            tool_names.contains(&"inspect_media"),
            "主脑工具箱应挂载统一小牌牌点播工具 inspect_media: {tool_names:?}"
        );
    }
    tokio::time::sleep(Duration::from_millis(60)).await;
    let stats_after_r1 = store.metrics_snapshot(fake_now.load(Ordering::SeqCst)).unwrap();
    assert_eq!(
        stats_after_r1.relay_input_tokens, 1200,
        "Omni 输入 Token 必须准确计入 daily_counters.relay_input_tokens"
    );

    // 场景 3：另一位群友再次引用同一卡片问 -> 命中 7 天本地 video_cache，Omni 计数保持 1！
    fake_now.fetch_add(30, Ordering::SeqCst);
    max_replies
        .lock()
        .unwrap()
        .push_back(json!({ "role": "assistant", "content": "对，就是那只偷冻干的橘猫惯犯" }));
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v450_bili_ask2", "user_id": 20003, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "小王" },
        "message": [
            { "type": "reply", "data": { "id": "v450_bili_card" } },
            { "type": "at", "data": { "qq": "10001" } },
            { "type": "text", "data": { "text": " 省流下这猫干啥了" } }
        ]
    }));
    let _r2 = ws.recv_outbound().await;
    assert_eq!(
        omni_reqs.lock().unwrap().len(),
        1,
        "同一 BV 号二次询问必须 0ms 命中 7 天 SQLite 缓存，严禁重复拉流调 Omni"
    );

    // 场景 4：30 分钟长 B 站视频 -> 自动走 DASH 64kbps m4a 纯音轨 (`input_audio`)！
    fake_now.fetch_add(30, Ordering::SeqCst);
    max_replies
        .lock()
        .unwrap()
        .push_back(json!({ "role": "assistant", "content": "老张这期核心就一句：靠大缓存补显存位宽，1080p 稳但 4K 还是吃紧" }));
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v450_long_bili", "user_id": 20002, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "小林" },
        "message": [
            { "type": "at", "data": { "qq": "10001" } },
            { "type": "text", "data": { "text": " 帮我省流 https://www.bilibili.com/video/BV1LONG12345" } }
        ]
    }));
    let r3 = ws.recv_outbound().await;
    assert!(r3["params"]["message"][0]["data"]["text"]
        .as_str()
        .unwrap_or("")
        .contains("大缓存"));
    {
        let o_reqs = omni_reqs.lock().unwrap();
        assert_eq!(o_reqs.len(), 2, "30 分钟长视频应触发 1 次 DASH 纯音轨 + 雪碧图 Omni");
        let content_arr = o_reqs[1].0["messages"][0]["content"].as_array().unwrap();
        assert_eq!(
            content_arr[0]["type"], "input_audio",
            "超过 8 分钟的长 B 站视频必须自动切纯音轨 input_audio 省流听记"
        );
        assert_eq!(content_arr[0]["input_audio"]["format"], "m4a");
        assert!(content_arr[0]["input_audio"]["data"]
            .as_str()
            .unwrap_or("")
            .starts_with("oss://dashscope-instant/testdir/"));
        let sprite_parts: Vec<&Value> = content_arr
            .iter()
            .filter(|p| p["type"] == "image_url")
            .collect();
        assert_eq!(
            sprite_parts.len(),
            2,
            "30 分钟长视频应同步并发附带 B 站官方 videoshot 关键帧雪碧图覆盖画面盲区"
        );
        assert!(sprite_parts[0]["image_url"]["url"]
            .as_str()
            .unwrap_or("")
            .starts_with("data:image/jpeg;base64,"));
    }

    // 场景 5：QQ 原生 `[视频]` 先未 @ 入群（0 下载仅登记 #M3），再由主脑自主调用 `inspect_media("M3")` 点播看片！
    fake_now.fetch_add(30, Ordering::SeqCst);
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v450_qq_vid", "user_id": 20001, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "小方" },
        "message": [{
            "type": "video",
            "data": {
                "file": "corgi_flip.mp4",
                "url": format!("{media_base}/cdn/qq_clip.mp4")
            }
        }]
    }));
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        omni_reqs.lock().unwrap().len(),
        2,
        "未 @ 的 QQ 原生视频绝不自动下载或调 Omni"
    );

    // 群友 @小星 提问且故意不含“视频/评价”等关键词（走主脑自主递小牌牌 `inspect_media("M3")` 路径！）
    fake_now.fetch_add(10, Ordering::SeqCst);
    {
        let mut q = max_replies.lock().unwrap();
        q.push_back(json!({
            "role": "assistant",
            "content": "",
            "tool_calls": [{
                "id": "call_media_m3",
                "type": "function",
                "function": {
                    "name": "inspect_media",
                    "arguments": "{\"media_id\":\"M3\",\"focus\":\"看清小方刚发的片段发生了啥\"}"
                }
            }]
        }));
        q.push_back(json!({
            "role": "assistant",
            "content": "哈哈那只柯基沙发蹦迪踩空翻进抱枕堆，爬起来还硬装没事人"
        }));
    }
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v450_qq_ask", "user_id": 20002, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "小林" },
        "message": [
            { "type": "at", "data": { "qq": "10001" } },
            { "type": "text", "data": { "text": " 刚上面小方那段太离谱了是吧" } }
        ]
    }));
    let r4 = ws.recv_outbound().await;
    assert!(
        r4["params"]["message"][0]["data"]["text"]
            .as_str()
            .unwrap_or("")
            .contains("柯基"),
        "主脑递小牌牌调 inspect_media 看完 QQ 视频后应自然接话"
    );
    assert_eq!(
        omni_reqs.lock().unwrap().len(),
        3,
        "主脑调 inspect_media(M3) 应成功拉取 QQ 原生视频并送入 Omni"
    );
    assert_eq!(
        oss_upload_count.load(Ordering::SeqCst),
        3,
        "3 次未命中缓存的媒体分析应完成 3 次百炼临时 OSS 上传"
    );
    {
        let m_reqs = max_reqs.lock().unwrap();
        let final_req = m_reqs.last().unwrap();
        let msgs = final_req["messages"].as_array().unwrap();
        let tool_msg = msgs.iter().find(|m| m["role"] == "tool").unwrap();
        assert!(
            tool_msg["content"]
                .as_str()
                .unwrap_or("")
                .contains("柯基在客厅沙发上蹦迪"),
            "inspect_media 工具回执必须把 Omni 音画结果喂回主脑"
        );
    }
}

/// v1.1.21：百炼 Qwen-Image-3.5 文生图/图生图编辑 + 每日上限与冷却 + 失败退额 + GroupRandom 禁止主动生图
#[tokio::test]
async fn test_v1121_qwen_image_gen_edit_quota_and_guards() {
    use std::collections::VecDeque;

    let tmp = TempDir::new().unwrap();
    let ref_png_url = spawn_mock_png_server("/ref_cat.png").await;

    let img_gen_reqs: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let img_gen_reqs_srv = img_gen_reqs.clone();
    let fail_next_gen = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let fail_next_gen_srv = fail_next_gen.clone();

    let img_gen_app = Router::new().route(
        "/api/v1/services/aigc/multimodal-generation/generation",
        post(move |Json(body): Json<Value>| {
            let store_reqs = img_gen_reqs_srv.clone();
            let fail_flag = fail_next_gen_srv.clone();
            async move {
                store_reqs.lock().unwrap().push(body);
                if fail_flag.swap(false, Ordering::SeqCst) {
                    return (
                        axum::http::StatusCode::BAD_REQUEST,
                        Json(json!({ "code": "DataInspectionFailed", "message": "safety blocked" })),
                    );
                }
                (
                    axum::http::StatusCode::OK,
                    Json(json!({
                        "output": {
                            "choices": [{
                                "finish_reason": "stop",
                                "message": {
                                    "role": "assistant",
                                    "content": [{
                                        "type": "image",
                                        "image": "https://dashscope-oss.example.com/out_1k.png?sig=ok"
                                    }]
                                }
                            }]
                        },
                        "usage": {
                            "output_width": 1280,
                            "output_height": 720,
                            "output_image_count": 1
                        }
                    })),
                )
            }
        }),
    );
    let img_gen_addr = spawn_http_router(img_gen_app).await;

    let scripted_replies: Arc<Mutex<VecDeque<Value>>> = Arc::new(Mutex::new(VecDeque::new()));
    let scripted_srv = scripted_replies.clone();
    let dash_app = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(_body): Json<Value>| {
            let q = scripted_srv.clone();
            async move {
                let msg = q
                    .lock()
                    .unwrap()
                    .pop_front()
                    .unwrap_or_else(|| json!({ "role": "assistant", "content": "收到啦" }));
                Json(json!({
                    "choices": [{ "message": msg }],
                    "usage": { "prompt_tokens": 200, "completion_tokens": 30 }
                }))
            }
        }),
    );
    let dash_addr = spawn_http_router(dash_app).await;
    let dash_v1 = format!("http://{dash_addr}/v1");

    let mut cfg = make_test_config(&tmp, dash_v1.clone(), dash_v1);
    cfg.vcp_private_agent = "qwen4-max".to_string();
    cfg.vcp_group_agent = "qwen4-max".to_string();
    cfg.vcp_group_casual_agent = "qwen4-max".to_string();
    cfg.enable_image = true;
    cfg.enable_image_gen = true;
    cfg.image_gen_endpoint = format!(
        "http://{img_gen_addr}/api/v1/services/aigc/multimodal-generation/generation"
    );
    cfg.image_gen_model = "qwen-image-3.5".to_string();
    cfg.image_gen_daily_limit = 2;
    cfg.image_gen_cooldown_seconds = 0;
    cfg.group_daily_limit = 20;
    cfg.model_call_daily_limit = 20;
    cfg.group_debounce_ms = 0;
    cfg.user_cooldown_seconds = 0;
    cfg.random_reply_rate = 1.0;
    cfg.random_reply_cooldown_seconds = 0;
    cfg.enable_dynamic_sleep = false;

    let t0 = chrono::Utc::now().timestamp();
    let store = Store::open(&cfg.data_dir, cfg.timezone_offset_hours).unwrap();
    let svc = BridgeService::new(cfg.clone(), store.clone())
        .unwrap()
        .with_test_hooks(
            Arc::new(move || t0),
            Arc::new(|_| Some(0.01)),
            Duration::from_secs(2),
        );
    let addr = spawn_bridge(svc).await;
    let mut ws = connect_test_ws(addr, &cfg.onebot_token, 9988).await;

    {
        let mut q = scripted_replies.lock().unwrap();
        q.push_back(json!({
            "role": "assistant",
            "content": "",
            "tool_calls": [{
                "id": "call_img_1",
                "type": "function",
                "function": {
                    "name": "generate_image",
                    "arguments": "{\"prompt\":\"戴墨镜喝奶茶的橘猫\",\"aspect_ratio\":\"16:9\"}"
                }
            }]
        }));
        q.push_back(json!({ "role": "assistant", "content": "画好啦，墨镜橘猫端上来了" }));
    }
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v1121_t2i_1", "user_id": 20001, "time": t0,
        "sender": { "card": "阿甲" },
        "message": [
            { "type": "at", "data": { "qq": "10001" } },
            { "type": "text", "data": { "text": " 帮我画一只戴墨镜喝奶茶的橘猫" } }
        ]
    }));
    let out_txt = ws.recv_outbound().await;
    let out_img = ws.recv_outbound().await;
    assert_eq!(out_txt["params"]["message"][0]["type"], "text");
    assert_eq!(out_img["params"]["message"][0]["type"], "image");
    assert_eq!(store.metrics_snapshot(t0).unwrap().image_gen_calls, 1);
    assert_eq!(img_gen_reqs.lock().unwrap()[0]["parameters"]["prompt_extend"], false);

    {
        let mut q = scripted_replies.lock().unwrap();
        q.push_back(json!({
            "role": "assistant",
            "content": "",
            "tool_calls": [{
                "id": "call_img_rand",
                "type": "function",
                "function": { "name": "generate_image", "arguments": "{\"prompt\":\"随便画一张\"}" }
            }]
        }));
        q.push_back(json!({ "role": "assistant", "content": "随缘聊聊就不乱画了" }));
    }
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v1121_rand_block", "user_id": 20002, "time": t0 + 5,
        "sender": { "card": "阿乙" },
        "message": "今天天气真适合去公园野餐"
    }));
    let _ = ws.recv_outbound().await;
    assert_eq!(img_gen_reqs.lock().unwrap().len(), 1);

    fail_next_gen.store(true, Ordering::SeqCst);
    {
        let mut q = scripted_replies.lock().unwrap();
        q.push_back(json!({
            "role": "assistant",
            "content": "",
            "tool_calls": [{
                "id": "call_img_fail",
                "type": "function",
                "function": { "name": "generate_image", "arguments": "{\"prompt\":\"测试失败退额\"}" }
            }]
        }));
        q.push_back(json!({ "role": "assistant", "content": "这张没过审核没画出来呀" }));
    }
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v1121_fail_refund", "user_id": 20001, "time": t0 + 10,
        "sender": { "card": "阿甲" },
        "message": [
            { "type": "at", "data": { "qq": "10001" } },
            { "type": "text", "data": { "text": " 画个奇怪的图" } }
        ]
    }));
    let _ = ws.recv_outbound().await;
    assert_eq!(store.metrics_snapshot(t0).unwrap().image_gen_calls, 1);

    {
        let mut q = scripted_replies.lock().unwrap();
        q.push_back(json!({
            "role": "assistant",
            "content": "",
            "tool_calls": [{
                "id": "call_img_edit",
                "type": "function",
                "function": {
                    "name": "generate_image",
                    "arguments": "{\"prompt\":\"改成赛博朋克霓虹风格\",\"reference_image_indices\":[1]}"
                }
            }]
        }));
        q.push_back(json!({ "role": "assistant", "content": "霓虹赛博版改好啦" }));
    }
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v1121_i2i_edit", "user_id": 20001, "time": t0 + 15,
        "sender": { "card": "阿甲" },
        "message": [
            { "type": "at", "data": { "qq": "10001" } },
            { "type": "image", "data": { "file": "ref_cat.png", "url": ref_png_url, "sub_type": 0 } },
            { "type": "text", "data": { "text": " 把这张图改成赛博朋克风" } }
        ]
    }));
    let _ = ws.recv_outbound().await;
    let edit_img = ws.recv_outbound().await;
    assert_eq!(edit_img["params"]["message"][0]["type"], "image");
    assert_eq!(store.metrics_snapshot(t0).unwrap().image_gen_calls, 2);

    let reqs_before_cap = img_gen_reqs.lock().unwrap().len();
    {
        let mut q = scripted_replies.lock().unwrap();
        q.push_back(json!({
            "role": "assistant",
            "content": "",
            "tool_calls": [{
                "id": "call_img_overcap",
                "type": "function",
                "function": { "name": "generate_image", "arguments": "{\"prompt\":\"再来一张\"}" }
            }]
        }));
        q.push_back(json!({ "role": "assistant", "content": "今天画笔额度用满啦，明天再画" }));
    }
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v1121_overcap", "user_id": 20001, "time": t0 + 20,
        "sender": { "card": "阿甲" },
        "message": [
            { "type": "at", "data": { "qq": "10001" } },
            { "type": "text", "data": { "text": " 再帮我画一张" } }
        ]
    }));
    let cap_out = ws.recv_outbound().await;
    assert!(cap_out.to_string().contains("额度用满"));
    assert_eq!(img_gen_reqs.lock().unwrap().len(), reqs_before_cap);

    // 主人（owner_qq=88888）无 CD、无张数限制，且不挤占非主人额度
    {
        let mut q = scripted_replies.lock().unwrap();
        q.push_back(json!({
            "role": "assistant", "content": "",
            "tool_calls": [{ "id": "call_owner_1", "type": "function", "function": { "name": "generate_image", "arguments": "{\"prompt\":\"主人特权第一张\"}" } }]
        }));
        q.push_back(json!({ "role": "assistant", "content": "主人的第一张画好啦" }));
        q.push_back(json!({
            "role": "assistant", "content": "",
            "tool_calls": [{ "id": "call_owner_2", "type": "function", "function": { "name": "generate_image", "arguments": "{\"prompt\":\"主人特权第二张\"}" } }]
        }));
        q.push_back(json!({ "role": "assistant", "content": "主人的第二张也画好啦" }));
    }
    for (idx, mid) in ["v1122_owner_1", "v1122_owner_2"].into_iter().enumerate() {
        ws.send_event(json!({
            "post_type": "message", "message_type": "group", "group_id": 70001,
            "message_id": mid, "user_id": 88888, "time": t0 + 25 + idx as i64,
            "sender": { "card": "主人" },
            "message": [
                { "type": "at", "data": { "qq": "10001" } },
                { "type": "text", "data": { "text": " 帮我画张图" } }
            ]
        }));
        let _ = ws.recv_outbound().await;
        let owner_img = ws.recv_outbound().await;
        assert_eq!(owner_img["params"]["message"][0]["type"], "image");
    }
    assert_eq!(img_gen_reqs.lock().unwrap().len(), reqs_before_cap + 2);
    assert_eq!(store.metrics_snapshot(t0).unwrap().image_gen_calls, 4);

    let tmp_s = TempDir::new().unwrap();
    let st = Store::open(tmp_s.path(), 8).unwrap();
    for i in 0..3 {
        let r = st.try_reserve_image_gen_slot("group_70001", "88888", true, 1, 180, t0 + i).unwrap();
        assert!(matches!(r, qq_companion_rs::store::ImageGenReserveOutcome::Reserved(_)));
    }
    let r_u1 = st.try_reserve_image_gen_slot("group_70001", "20001", false, 2, 180, t0 + 10).unwrap();
    assert!(matches!(r_u1, qq_companion_rs::store::ImageGenReserveOutcome::Reserved(_)));
    let r_cd = st.try_reserve_image_gen_slot("group_70001", "20001", false, 2, 180, t0 + 20).unwrap();
    assert_eq!(
        r_cd,
        qq_companion_rs::store::ImageGenReserveOutcome::CooldownActive { remaining_secs: 170 }
    );
}

#[tokio::test]
async fn test_v41030_image_gen_no_double_retry_and_last_round_hallucination_guard() {
    use std::collections::VecDeque;
    use std::sync::atomic::AtomicUsize;

    let scripted_replies: Arc<Mutex<VecDeque<Value>>> = Arc::new(Mutex::new(VecDeque::new()));
    let seen_vcp_reqs: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let img_gen_hits = Arc::new(AtomicUsize::new(0));

    let vcp_q = scripted_replies.clone();
    let vcp_seen = seen_vcp_reqs.clone();
    let img_hits = img_gen_hits.clone();
    let mock_app = Router::new()
        .route(
            "/v1/chat/completions",
            post(move |Json(body): Json<Value>| {
                let q = vcp_q.clone();
                let seen = vcp_seen.clone();
                async move {
                    seen.lock().unwrap().push(body);
                    let msg = q
                        .lock()
                        .unwrap()
                        .pop_front()
                        .unwrap_or_else(|| json!({ "role": "assistant", "content": "ok" }));
                    Json(json!({
                        "choices": [{ "message": msg }],
                        "usage": { "prompt_tokens": 120, "completion_tokens": 30 }
                    }))
                }
            }),
        )
        .route(
            "/v1/image-gen",
            post(move |_body: Json<Value>| {
                let hits = img_hits.clone();
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    (
                        axum::http::StatusCode::BAD_GATEWAY,
                        Json(json!({ "code": "Busy", "message": "upstream busy" })),
                    )
                }
            }),
        )
        .route(
            "/v1/tavily/search",
            post(|| async {
                Json(json!({
                    "results": [{
                        "title": "角色设定资料",
                        "url": "https://example.com/char",
                        "content": "绿发龙角宅女角色设定"
                    }]
                }))
            }),
        );

    let mock_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock_addr = mock_listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(mock_listener, mock_app).await;
    });

    let tmp = TempDir::new().unwrap();
    let base_v1 = format!("http://{mock_addr}/v1");
    let mut cfg = make_test_config(&tmp, base_v1.clone(), base_v1);
    cfg.enable_web_search = true;
    cfg.tavily_api_key = "test-tavily-key".to_string();
    cfg.tavily_endpoint = format!("http://{mock_addr}/v1/tavily/search");
    cfg.enable_image_gen = true;
    cfg.image_gen_model = "qwen-image-3.5".to_string();
    cfg.image_gen_endpoint = format!("http://{mock_addr}/v1/image-gen");
    cfg.image_gen_daily_limit = 5;
    cfg.image_gen_cooldown_seconds = 180;
    cfg.group_daily_limit = 20;
    cfg.model_call_daily_limit = 20;
    cfg.group_debounce_ms = 0;
    cfg.user_cooldown_seconds = 0;
    cfg.enable_dynamic_sleep = false;

    let t0 = chrono::Utc::now().timestamp();
    let store = Store::open(&cfg.data_dir, cfg.timezone_offset_hours).unwrap();
    let svc = BridgeService::new(cfg.clone(), store.clone())
        .unwrap()
        .with_test_hooks(
            Arc::new(move || t0),
            Arc::new(|_| Some(0.01)),
            Duration::from_secs(2),
        );
    let addr = spawn_bridge(svc).await;
    let mut ws = connect_test_ws(addr, &cfg.onebot_token, 9989).await;

    {
        let mut q = scripted_replies.lock().unwrap();
        q.push_back(json!({
            "role": "assistant", "content": "",
            "tool_calls": [{ "id": "call_fail_1", "type": "function", "function": { "name": "generate_image", "arguments": "{\"prompt\":\"第一回尝试\"}" } }]
        }));
        q.push_back(json!({
            "role": "assistant", "content": "",
            "tool_calls": [{ "id": "call_fail_2", "type": "function", "function": { "name": "generate_image", "arguments": "{\"prompt\":\"第二回硬重试\"}" } }]
        }));
        q.push_back(json!({ "role": "assistant", "content": "画笔卡壳了，过会儿再试哈" }));
    }
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v41030_no_double_retry", "user_id": 20001, "time": t0,
        "sender": { "card": "阿甲" },
        "message": [
            { "type": "at", "data": { "qq": "10001" } },
            { "type": "text", "data": { "text": " 帮我画张图" } }
        ]
    }));
    let out1 = ws.recv_outbound().await;
    assert!(out1.to_string().contains("卡壳"));
    assert_eq!(img_gen_hits.load(Ordering::SeqCst), 1);
    assert_eq!(store.metrics_snapshot(t0).unwrap().image_gen_calls, 0);

    seen_vcp_reqs.lock().unwrap().clear();
    {
        let mut q = scripted_replies.lock().unwrap();
        for i in 1..=4 {
            q.push_back(json!({
                "role": "assistant", "content": "",
                "tool_calls": [{
                    "id": format!("call_ws_{i}"),
                    "type": "function",
                    "function": { "name": "web_search", "arguments": format!("{{\"query\":\"角色设定 {i}\"}}") }
                }]
            }));
        }
        q.push_back(json!({ "role": "assistant", "content": "设定我都查清楚啦，你再喊我一声我就直接动笔画" }));
    }
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v41030_four_rounds_guard", "user_id": 20001, "time": t0 + 10,
        "sender": { "card": "阿甲" },
        "message": [
            { "type": "at", "data": { "qq": "10001" } },
            { "type": "text", "data": { "text": " 查一下设定再画角色" } }
        ]
    }));
    let out2 = ws.recv_outbound().await;
    assert!(out2.to_string().contains("再喊我一声"));
    let reqs = seen_vcp_reqs.lock().unwrap();
    assert_eq!(reqs.len(), 5);
    let final_msgs = reqs[4]["messages"].to_string();
    assert!(final_msgs.contains("生图防幻觉硬红线"));
    let tools_json = reqs[0]["tools"].to_string();
    assert!(tools_json.contains("轻薄涂") && tools_json.contains("半厚涂"));
}
