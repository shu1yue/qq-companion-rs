mod common;

use axum::http::StatusCode;
use axum::routing::post;
use axum::{Json, Router};
use common::{
    connect_test_ws, jev_systemone_response, make_test_config, spawn_bridge, spawn_http_router,
    spawn_mock_png_server, spawn_mock_vcp, MockVcpState,
};
use qq_companion_rs::service::BridgeService;
use qq_companion_rs::store::Store;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tempfile::TempDir;

/// 4. 群聊防狂暴保温窗口（不续杯 + 60%->30% 阶梯衰减 + 前置冷判别器 WAIT 一票关窗 + 连回满额强制进冷却 CD + 引用识别）测试
#[tokio::test]
async fn test_group_followup_window_and_quote_reply() {
    let tmp = TempDir::new().unwrap();
    let priv_vcp = MockVcpState::new("私聊回复");
    let grp_vcp = MockVcpState::new("群回复");

    let priv_url = spawn_mock_vcp(priv_vcp.clone()).await;
    let grp_url = spawn_mock_vcp(grp_vcp.clone()).await;

    let mut cfg = make_test_config(&tmp, priv_url, grp_url);
    cfg.group_followup_window_seconds = 40;
    cfg.group_followup_max_turns = 2; // 连回满 2 次强制进冷却 CD
    cfg.group_followup_cooldown_seconds = 3;
    cfg.group_followup_probs = vec![0.60, 0.30];
    cfg.group_burst_cooldown_seconds = 45;
    cfg.group_daily_limit = 50;
    cfg.model_call_daily_limit = 60;

    let store = Store::open(&cfg.data_dir, cfg.timezone_offset_hours).unwrap();
    let fake_now = Arc::new(AtomicI64::new(1_763_500_000));
    let now_clone = fake_now.clone();

    let roll_map: Arc<Mutex<HashMap<String, f64>>> = Arc::new(Mutex::new(HashMap::new()));
    let roll_clone = roll_map.clone();

    let svc = BridgeService::new(cfg.clone(), store.clone())
        .unwrap()
        .with_test_hooks(
            Arc::new(move || now_clone.load(Ordering::SeqCst)),
            Arc::new(move |msg| {
                roll_clone
                    .lock()
                    .unwrap()
                    .get(&msg.platform_message_id)
                    .copied()
                    .or(Some(0.99))
            }),
            Duration::from_secs(2),
        );

    let addr = spawn_bridge(svc).await;
    let mut ws = connect_test_ws(addr, &cfg.onebot_token, 5000).await;

    // 1) 阿伟点名发起话题 -> 猫猫回复（message_id = 5000），开启固定 40s 不续杯窗口（第 1 次跟进概率 60%）
    grp_vcp.enqueue_reply("螺蛳粉必须加炸蛋");
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "fu_1", "user_id": 20001, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "阿伟" },
        "message": "猫猫今晚吃啥夜宵好"
    }));
    let r1 = ws.recv_outbound().await;
    assert_eq!(r1["params"]["message"][0]["data"]["text"], "螺蛳粉必须加炸蛋");
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert_eq!(grp_vcp.call_count(), 1);

    // 2) 第 1 轮跟进：骰子 0.25 (< 0.60 命中) -> 直接人设返回正文！
    fake_now.fetch_add(6, Ordering::SeqCst);
    roll_map.lock().unwrap().insert("fu_2".to_string(), 0.25);
    grp_vcp.enqueue_reply("泡汤里吸满汁才够味");
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "fu_2", "user_id": 20001, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "阿伟" },
        "message": "要脆炸蛋还是泡软的"
    }));
    let r2 = ws.recv_outbound().await;
    assert_eq!(r2["params"]["message"][0]["data"]["text"], "泡汤里吸满汁才够味");

    // 3) 第 2 轮跟进概率已衰减至 30%！若骰子掷出 0.45 (>= 0.30) -> 直接在概率门挡回，零模型调用！
    fake_now.fetch_add(6, Ordering::SeqCst);
    let calls_before_miss = grp_vcp.call_count();
    roll_map
        .lock()
        .unwrap()
        .insert("fu_3_prob_miss".to_string(), 0.45);
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "fu_3_prob_miss", "user_id": 20001, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "阿伟" },
        "message": "随口嘀咕一句"
    }));
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        grp_vcp.call_count(),
        calls_before_miss,
        "衰减概率门未命中时不得调用任何模型"
    );

    // 4) 第 2 轮跟进命中（骰子 0.10 < 0.30），回答满 max_turns=2 次 -> 立即关窗并打入 45s 强制冷却 CD！
    fake_now.fetch_add(6, Ordering::SeqCst);
    roll_map
        .lock()
        .unwrap()
        .insert("fu_4_hit2".to_string(), 0.10);
    grp_vcp.enqueue_reply("加份酸笋直接封神");
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "fu_4_hit2", "user_id": 20001, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "阿伟" },
        "message": "还要不要加酸笋"
    }));
    let r3 = ws.recv_outbound().await;
    assert_eq!(r3["params"]["message"][0]["data"]["text"], "加份酸笋直接封神");

    // 此时处于连回满额后的 45s 强制冷却 CD：就算骰子给 0.001（必中），普通消息也必须被强制冷却拦死！
    fake_now.fetch_add(6, Ordering::SeqCst);
    let calls_in_cd = grp_vcp.call_count();
    roll_map
        .lock()
        .unwrap()
        .insert("fu_5_blocked_by_cd".to_string(), 0.001);
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "fu_5_blocked_by_cd", "user_id": 20002, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "路人乙" },
        "message": "你们聊得我好饿"
    }));
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert_eq!(
        grp_vcp.call_count(),
        calls_in_cd,
        "连回满额强制冷却期内严禁继续接话"
    );

    // 5) 过了 5 分钟（冷却结束），测试前置判别器返回 WAIT 一票关窗 + 引用回复机器人识别
    fake_now.fetch_add(300, Ordering::SeqCst);
    grp_vcp.enqueue_reply("现在点外卖还来得及哈哈。"); // 顺便验证句尾“哈哈。”被自动剃掉！
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "fu_6_quote_bot", "user_id": 20003, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "路人丙" },
        "message": [
            { "type": "reply", "data": { "id": "5000" } },
            { "type": "text", "data": { "text": "大晚上看饿了都怪这句" } }
        ]
    }));
    let r_quote = ws.recv_outbound().await;
    assert_eq!(
        r_quote["params"]["message"][0]["data"]["text"],
        "现在点外卖还来得及"
    );

    // 紧接着路人乙聊无关话题 -> 模型自主返回 <NO_REPLY> -> 静默收声不外发！
    fake_now.fetch_add(5, Ordering::SeqCst);
    roll_map
        .lock()
        .unwrap()
        .insert("fu_7_gate_wait".to_string(), 0.10);
    grp_vcp.enqueue_reply("<NO_REPLY>");
    let before_gate = grp_vcp.call_count();
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "fu_7_gate_wait", "user_id": 20002, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "路人乙" },
        "message": "明天早上九点还得开周会"
    }));
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert_eq!(
        grp_vcp.call_count(),
        before_gate + 1,
        "模型返回 <NO_REPLY> 后保持静默，不再额外调用"
    );
    assert!(ws.try_recv_outbound().is_err());
}

/// 4.5 消息防抖合并（连发多句合并看一次只回最后一句）+ 群内其他 AI（PEER_BOT_QQ）防互刷隔离测试
#[tokio::test]
async fn test_debounce_coalescing_and_peer_bot_isolation() {
    let tmp = TempDir::new().unwrap();
    let priv_vcp = MockVcpState::new("私聊回复");
    let grp_vcp = MockVcpState::new("装俩游戏就得删微信了");

    let priv_url = spawn_mock_vcp(priv_vcp).await;
    let grp_url = spawn_mock_vcp(grp_vcp.clone()).await;

    let mut cfg = make_test_config(&tmp, priv_url, grp_url);
    cfg.group_debounce_ms = 150;
    cfg.group_followup_window_seconds = 40;
    cfg.group_followup_probs = vec![0.95];

    let store = Store::open(&cfg.data_dir, cfg.timezone_offset_hours).unwrap();
    let now_ts = 1_763_700_000i64;
    let svc = BridgeService::new(cfg.clone(), store)
        .unwrap()
        .with_test_hooks(
            Arc::new(move || now_ts),
            Arc::new(|_| Some(0.10)),
            Duration::from_secs(2),
        );

    let addr = spawn_bridge(svc).await;
    let mut ws = connect_test_ws(addr, &cfg.onebot_token, 8801).await;

    // 1) 阿伟连发 3 条碎句子（第 1 条 @猫猫，后面 2 条紧跟着补充）-> 合并为 1 次 VCP 调用，只回 1 条！
    for (mid, txt) in [
        ("db_1", "猫猫你看这台新笔记本"),
        ("db_2", "整个硬盘才500G"),
        ("db_3", "居然还不分区全塞C盘了"),
    ] {
        ws.send_event(json!({
            "post_type": "message", "message_type": "group", "group_id": 70001,
            "message_id": mid, "user_id": 20001, "time": now_ts,
            "sender": { "card": "阿伟" },
            "message": txt
        }));
        tokio::time::sleep(Duration::from_millis(40)).await;
    }

    let r = ws.recv_outbound().await;
    assert_eq!(r["params"]["message"][0]["data"]["text"], "装俩游戏就得删微信了");
    assert_eq!(
        grp_vcp.call_count(),
        1,
        "防抖窗口内的 3 条连发消息必须合并为 1 次模型调用"
    );
    let merged_prompt = grp_vcp.last_request().unwrap().to_string();
    assert!(
        merged_prompt.contains("整个硬盘才500G") && merged_prompt.contains("居然还不分区全塞C盘了"),
        "合并请求中应同时包含连发的所有句子"
    );

    // 2) 此时刚发完言处于保温窗口，群里另一个 AI 机器人（QQ: 77777 in peer_bot_qq）发话（哪怕带“猫猫”名字但未显式 @） -> 严格零触发！
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "peer_bot_1", "user_id": 77777, "time": now_ts,
        "sender": { "card": "隔壁Gemini" },
        "message": "猫猫刚才这句吐槽挺准的"
    }));
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert_eq!(
        grp_vcp.call_count(),
        1,
        "群里其他 AI 的普通/提名字消息默认绝不触发，彻底阻断双 AI 互聊死循环"
    );
}

/// 6. 阿里云百炼 Jev (`decision-model-preview` SystemOne) 50ms 读空气引擎专项测试
#[tokio::test]
async fn test_aliyun_jev_systemone_air_reading() {
    let jev_calls = Arc::new(AtomicI64::new(0));
    let jev_calls_clone = jev_calls.clone();

    // 模拟阿里云百炼 /compatible-mode/v1/systemone 端点
    let jev_app = Router::new().route(
        "/compatible-mode/v1/systemone",
        post(move |Json(body): Json<Value>| {
            let calls = jev_calls_clone.clone();
            async move {
                calls.fetch_add(1, Ordering::SeqCst);
                let st = body["state"].as_str().unwrap_or("");
                let latest = st.rsplit("Latest -> ").next().unwrap_or(st);
                let (p_bot, p_peer, p_close, p_hook) = if latest.contains("报销单") {
                    (0.08, 0.91, 0.12, 0.04)
                } else if latest.contains("白开水煮白菜") {
                    (0.08, 0.22, 0.04, 0.68)
                } else if latest.contains("她嘴怎么这么损") {
                    (0.76, 0.14, 0.05, 0.45)
                } else {
                    (0.10, 0.20, 0.92, 0.06)
                };

                Json(jev_systemone_response(p_bot, p_peer, p_close, p_hook))
            }
        }),
    );
    let jev_addr = spawn_http_router(jev_app).await;

    let tmp = TempDir::new().unwrap();
    let priv_vcp = MockVcpState::new("私聊");
    let grp_vcp = MockVcpState::new("老板直接给你上养生局了");
    let priv_url = spawn_mock_vcp(priv_vcp).await;
    let grp_url = spawn_mock_vcp(grp_vcp.clone()).await;

    let mut cfg = make_test_config(&tmp, priv_url, grp_url);
    cfg.jev_endpoint = format!("http://{jev_addr}/compatible-mode/v1/systemone");
    cfg.jev_api_key = "sk-ws-test-jev-key".to_string();
    cfg.group_followup_window_seconds = 45;
    cfg.group_followup_probs = vec![0.85, 0.50];

    let store = Store::open(&cfg.data_dir, cfg.timezone_offset_hours).unwrap();
    let fake_now = Arc::new(AtomicI64::new(1_763_800_000));
    let now_clone = fake_now.clone();

    let svc = BridgeService::new(cfg.clone(), store)
        .unwrap()
        .with_test_hooks(
            Arc::new(move || now_clone.load(Ordering::SeqCst)),
            Arc::new(|_| Some(0.20)), // < 0.50 chime rate & < 0.85 followup prob
            Duration::from_secs(2),
        );

    let addr = spawn_bridge(svc).await;
    let mut ws = connect_test_ws(addr, &cfg.onebot_token, 9101).await;

    // 1) 群友互聊工作报销单 -> Jev 判定 to_other_human (0.85) -> 零主模型调用！
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "jev_1", "user_id": 20001, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "阿伟" },
        "message": "老张你把昨天那个报销单发我一下"
    }));
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert_eq!(jev_calls.load(Ordering::SeqCst), 1);
    assert_eq!(grp_vcp.call_count(), 0, "群友聊工作私事被 Jev 当场拦截");

    // 2) 群友分享公共搞笑糗事 -> Jev 判定 open_funny_share (0.88) -> 精准读空气接梗！
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "jev_2", "user_id": 20002, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "小林" },
        "message": "点微辣结果老板给我上了一碗白开水煮白菜"
    }));
    let r1 = ws.recv_outbound().await;
    assert_eq!(r1["params"]["message"][0]["data"]["text"], "老板直接给你上养生局了");
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert_eq!(grp_vcp.call_count(), 1);

    // 2.5) 紧接着刚发完言 1 秒，路人甲（20001）插楼发了一句报销单 -> 仅跳过路人甲，绝不能把小林（20002）的保温窗误关掉！
    fake_now.fetch_add(1, Ordering::SeqCst);
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "jev_2b_bystander", "user_id": 20001, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "阿伟" },
        "message": "老张那个报销单签字了吗"
    }));
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(grp_vcp.call_count(), 1, "路人插楼不触发主模型");

    // 3) 紧接着保温期内当事人小林（20002）调侃“她嘴怎么这么损” -> 保温窗依然存活，Jev 放行接话！
    fake_now.fetch_add(6, Ordering::SeqCst);
    grp_vcp.enqueue_reply("实话实说罢了");
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "jev_3", "user_id": 20002, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "小林" },
        "message": "她嘴怎么这么损"
    }));
    let r2 = ws.recv_outbound().await;
    assert_eq!(r2["params"]["message"][0]["data"]["text"], "实话实说罢了");
    assert_eq!(
        grp_vcp.call_count(),
        2,
        "Jev 放行后直接调用 1 次主模型即可，不浪费二次 LLM 判别"
    );

    // 4) 群友回“好嘞”收尾 -> Jev 判定 closing_ack (0.95) -> 当场关闭保温窗！
    fake_now.fetch_add(6, Ordering::SeqCst);
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "jev_4", "user_id": 20002, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "小林" },
        "message": "好嘞我去加点辣椒酱"
    }));
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert_eq!(grp_vcp.call_count(), 2, "收尾词被 Jev 秒拦并关窗");
}

/// 12. 小星 2.2：双模联网搜证接力（Flash 搜证 -> V4-Pro 零 tools 满血回答）+ 前置 Jev 防抖打包 + 人类互聊一票否决 + 发言后动态惩罚
#[tokio::test]
async fn test_v22_web_search_relay_and_pre_jev_debounce_with_peer_veto() {
    let jev_requests: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let jev_reqs_clone = jev_requests.clone();

    let jev_app = Router::new().route(
        "/compatible-mode/v1/systemone",
        post(move |Json(body): Json<Value>| {
            let log = jev_reqs_clone.clone();
            async move {
                let st = body["state"].as_str().unwrap_or("").to_string();
                let latest = st.rsplit("Latest -> ").next().unwrap_or(&st).to_string();
                log.lock().unwrap().push(latest.clone());

                let (p_bot, p_peer, p_close, p_hook) =
                    if latest.contains("推倒重来") || latest.contains("gpt吧") {
                        // 人类 1 对 1 互聊一票否决：哪怕 hook=0.90 也必须被 peer_veto=0.85 秒毙！
                        (0.35, 0.85, 0.20, 0.90)
                    } else if latest.contains("轻度吐槽") {
                        // hook=0.68：正常可过 0.65，但若处于发言后 90~240s 的 +0.10 惩罚期（需 >= 0.75）则被拦截！
                        (0.10, 0.20, 0.05, 0.68)
                    } else {
                        (0.10, 0.20, 0.05, 0.80)
                    };

                Json(jev_systemone_response(p_bot, p_peer, p_close, p_hook))
            }
        }),
    );
    let jev_addr = spawn_http_router(jev_app).await;

    let tmp = TempDir::new().unwrap();
    let priv_vcp = MockVcpState::new("私聊");
    let grp_vcp = MockVcpState::new("默认回复");
    let priv_url = spawn_mock_vcp(priv_vcp).await;
    let grp_url = spawn_mock_vcp(grp_vcp.clone()).await;

    let mut cfg = make_test_config(&tmp, priv_url, grp_url);
    cfg.vcp_group_agent = "qwen4-max".to_string();
    cfg.vcp_group_casual_agent = "qwen4-max".to_string();
    cfg.vcp_vision_agent = "qwen3.7-flash".to_string();
    cfg.enable_image = true;
    cfg.enable_web_search = true;
    cfg.jev_endpoint = format!("http://{jev_addr}/compatible-mode/v1/systemone");
    cfg.jev_api_key = "sk-test-jev".to_string();
    cfg.group_debounce_ms = 180;
    cfg.random_reply_cooldown_seconds = 0;
    cfg.random_reply_daily_limit = 20;
    cfg.group_daily_limit = 20;
    cfg.model_call_daily_limit = 40;
    cfg.user_cooldown_seconds = 0;
    cfg.max_segment_chars = 200;

    let store = Store::open(&cfg.data_dir, cfg.timezone_offset_hours).unwrap();
    let fake_now = Arc::new(AtomicI64::new(1_764_300_000));
    let now_clone = fake_now.clone();

    let svc = BridgeService::new(cfg.clone(), store)
        .unwrap()
        .with_test_hooks(
            Arc::new(move || now_clone.load(Ordering::SeqCst)),
            Arc::new(|_| Some(0.10)),
            Duration::from_secs(2),
        );

    let addr = spawn_bridge(svc).await;
    let mut ws = connect_test_ws(addr, &cfg.onebot_token, 9601).await;

    // 1) @点名问实时新闻 -> 原生单跳直出 qwen4-max
    grp_vcp.enqueue_reply("现在是波切蒂诺呀，11月18号刚接替卡里克上任曼联主帅");

    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "wrelay_1", "user_id": 20001, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "阿明" },
        "message": [
            { "type": "at", "data": { "qq": "10001" } },
            { "type": "text", "data": { "text": " 现任曼联主帅是谁" } }
        ]
    }));

    let r1 = ws.recv_outbound().await;
    assert!(r1["params"]["message"][0]["data"]["text"]
        .as_str()
        .unwrap()
        .contains("波切蒂诺"));

    let reqs = grp_vcp.all_requests();
    assert_eq!(reqs.len(), 1, "纯 DashScope 架构下 @点名应一跳直达主脑");
    assert_eq!(reqs[0]["model"], "qwen4-max");

    // 2) 前置 Jev 防抖打包 + 人类互聊一票否决：
    //    推进 120s（已过 90s 硬静默、落在 90~240s 的动态惩罚窗口），阿杰连发 2 句碎话 -> 只打 1 次 Jev，且被 peer_veto=0.85 当场一票否决！
    jev_requests.lock().unwrap().clear();
    fake_now.fetch_add(120, Ordering::SeqCst);
    for (mid, txt) in [("pj_1", "gpt吧"), ("pj_2", "要不推倒重来")] {
        ws.send_event(json!({
            "post_type": "message", "message_type": "group", "group_id": 70001,
            "message_id": mid, "user_id": 20002, "time": fake_now.load(Ordering::SeqCst),
            "sender": { "card": "阿杰" },
            "message": txt
        }));
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    tokio::time::sleep(Duration::from_millis(320)).await;
    {
        let jlog = jev_requests.lock().unwrap();
        assert_eq!(jlog.len(), 1, "同一群友连发两句必须先防抖打包，只调用 1 次 Jev");
        assert!(
            jlog[0].contains("gpt吧") && jlog[0].contains("推倒重来"),
            "送给 Jev 的内容必须包含打包后的完整两句话"
        );
    }
    assert_eq!(
        grp_vcp.call_count(),
        1,
        "人类 1 对 1 互聊被 peer_veto 一票否决，零主模型调用"
    );

    // 3) 发言后 90~240s 动态 +0.18 惩罚测试：
    //    同样在发言后 130s，一条普通轻度吐槽（hook=0.60 < 0.52+0.18=0.70）被动态惩罚拦下；
    //    推进到 300s（惩罚解除，只需 >= 0.52）后同一分数的吐槽即可正常唤醒主脑！
    fake_now.fetch_add(10, Ordering::SeqCst);
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "pen_blocked", "user_id": 20003, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "陈哥" },
        "message": "轻度吐槽一下今天食堂饭太咸"
    }));
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        grp_vcp.call_count(),
        1,
        "发言后 90~240s 内 hook=0.60 必须被 +0.18 动态惩罚拦下防连环抢话"
    );

    fake_now.fetch_add(180, Ordering::SeqCst); // 距上次发言已 310s，惩罚解除
    grp_vcp.enqueue_reply("多灌两口水缓缓，晚上加个餐补偿自己捏");
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "pen_passed", "user_id": 20003, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "陈哥" },
        "message": "轻度吐槽一下晚上还是太咸"
    }));
    let r2 = ws.recv_outbound().await;
    assert!(r2["params"]["message"][0]["data"]["text"]
        .as_str()
        .unwrap()
        .contains("多灌两口水"));
    let req_pen = grp_vcp.last_request().unwrap();
    assert_eq!(req_pen["model"], "qwen4-max");

    // 4) 原生多模态一跳直出 + 目标发言人近 90 秒原话置顶高亮验证：
    let meme_url = spawn_mock_png_server("/meme.png").await;

    fake_now.fetch_add(5, Ordering::SeqCst);
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "recent_lead_in", "user_id": 20001, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "阿明" },
        "message": "刚刷到一张逆天图差点推倒重来"
    }));
    tokio::time::sleep(Duration::from_millis(280)).await;

    fake_now.fetch_add(5, Ordering::SeqCst);
    grp_vcp.enqueue_reply("虽然阿川这两天真在深圳开APEC，但这大屏Claude封号一眼P图整活捏");

    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "three_hop_1", "user_id": 20001, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "阿明" },
        "message": [
            { "type": "at", "data": { "qq": "10001" } },
            { "type": "text", "data": { "text": " 这也太离谱了吧" } },
            { "type": "image", "data": { "file": "meme.png", "url": meme_url, "sub_type": 0 } }
        ]
    }));

    let r3 = ws.recv_outbound().await;
    assert!(r3["params"]["message"][0]["data"]["text"]
        .as_str()
        .unwrap()
        .contains("APEC"));

    let all = grp_vcp.all_requests();
    assert_eq!(all.len(), 3, "纯原生多模态架构下应累计 1 + 1 + 1 = 3 次 VCP 请求");
    assert_eq!(all[2]["model"], "qwen4-max");
    let hop3_str = all[2].to_string();
    assert!(
        hop3_str.contains("data:image/png;base64,"),
        "原生多模态主脑应直接接收原始图片 data URI"
    );
    assert!(
        hop3_str.contains("该发言人刚刚自己说过的几句原话")
            && hop3_str.contains("刚刷到一张逆天图"),
        "90 秒内同人引子原话应被独立置顶高亮"
    );
    let highlight_section = hop3_str
        .split("该发言人刚刚自己说过的几句原话")
        .nth(1)
        .unwrap_or("");
    assert!(
        !highlight_section.contains("现任曼联主帅是谁"),
        "超过 90 秒的陈年旧话绝不能被置顶高亮造成挖坟！"
    );

    // 5) 语义一眼扫图拦截验证：未 @ 真实图经 Flash 判 [WORTH_COMMENT: NO] -> 零主脑调用直接静默放过！
    fake_now.fetch_add(120, Ordering::SeqCst);
    grp_vcp.enqueue_reply("[WORTH_COMMENT: NO]");
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "boring_photo_no", "user_id": 20003, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "陈哥" },
        "message": [{ "type": "image", "data": { "file": "boring.png", "url": meme_url, "sub_type": 0 } }]
    }));
    tokio::time::sleep(Duration::from_millis(320)).await;
    assert_eq!(
        grp_vcp.call_count(),
        4,
        "平庸图片被 Flash 语义判 [WORTH_COMMENT: NO] 后，只耗 1 次轻量扫图，零主脑调用"
    );
    assert!(
        ws.try_recv_outbound().is_err(),
        "判为 NO 的图片绝不向群里乱说话"
    );
}

/// 23. 小星 v3.1.1：Serper(去gl=cn)+AnySearch 并发交叉验证、引号空结果不污染 Tavily、查小梗解绑 2048 思考、防沾名与路人保温窗拦截
#[tokio::test]
async fn test_v311_anysearch_cross_validation_and_name_mention_jev_guard() {
    let serper_bodies = Arc::new(Mutex::new(Vec::<Value>::new()));
    let sb = serper_bodies.clone();
    let serper_app = Router::new().route(
        "/search",
        post(move |Json(body): Json<Value>| {
            let sb = sb.clone();
            async move {
                sb.lock().unwrap().push(body.clone());
                let q = body["q"].as_str().unwrap_or("");
                if q.contains("防御龙形态") {
                    // 精确引号过严返回 0 条
                    return (StatusCode::OK, Json(json!({ "organic": [] })));
                }
                (
                    StatusCode::OK,
                    Json(json!({
                        "organic": [{
                            "title": "极其猫BotB特色八股文",
                            "link": "https://x.com/test/status/1",
                            "snippet": "玩过酒馆BotB的都懂，极其极其极其复读"
                        }]
                    })),
                )
            }
        }),
    );
    let serper_addr = spawn_http_router(serper_app).await;

    let any_hits = Arc::new(AtomicUsize::new(0));
    let ah = any_hits.clone();
    let any_app = Router::new().route(
        "/v1/search",
        post(move |Json(body): Json<Value>| {
            let ah = ah.clone();
            async move {
                ah.fetch_add(1, Ordering::SeqCst);
                let q = body["query"].as_str().unwrap_or("");
                if q.contains("防御龙形态") {
                    return (
                        StatusCode::OK,
                        Json(json!({ "code": 0, "data": { "results": [] } })),
                    );
                }
                (
                    StatusCode::OK,
                    Json(json!({
                        "code": 0,
                        "data": {
                            "results": [
                                {
                                    "title": "极其猫重复链接测试",
                                    "url": "https://x.com/test/status/1/",
                                    "snippet": "应被 URL 去重"
                                },
                                {
                                    "title": "AI娘物种立绘",
                                    "url": "https://steamcommunity.com/sharedfiles/3840206314",
                                    "snippet": "白龙娘GPT、故障极其猫Gemini、深寻鲸DeepSeek"
                                }
                            ]
                        }
                    })),
                )
            }
        }),
    );
    let any_addr = spawn_http_router(any_app).await;

    let tavily_hits = Arc::new(AtomicUsize::new(0));
    let th = tavily_hits.clone();
    let tavily_app = Router::new().route(
        "/search",
        post(move || {
            let th = th.clone();
            async move {
                th.fetch_add(1, Ordering::SeqCst);
                (StatusCode::OK, Json(json!({ "results": [] })))
            }
        }),
    );
    let tavily_addr = spawn_http_router(tavily_app).await;

    let google_app = Router::new().route(
        "/v1beta/decisions",
        post(move |Json(body): Json<Value>| async move {
            let qs = body["questions"].as_object().unwrap();
            let input_str = body["input"].to_string();
            if qs.contains_key("talking_to_bot") {
                if input_str.contains("Latest -> 阿明: 把猫猫也带歪了") {
                    // 第三人称议论名字 -> 不触发！
                    return Json(json!({
                        "answers": {
                            "talking_to_bot": { "probabilities": { "yes": 0.25, "no": 0.75 } },
                            "private_peer_chat": { "probabilities": { "yes": 0.50, "no": 0.50 } },
                            "closing_ack": { "probabilities": { "yes": 0.10, "no": 0.90 } },
                            "open_hook": { "probabilities": { "yes": 0.35, "no": 0.65 } }
                        }
                    }));
                }
                if input_str.contains("Latest -> 小陈: 你把起床号写复杂点啊") {
                    // 13:25 路人插话 p_bot=0.83 (< 0.85 路人门槛) -> 拦截！
                    return Json(json!({
                        "answers": {
                            "talking_to_bot": { "probabilities": { "yes": 0.83, "no": 0.17 } },
                            "private_peer_chat": { "probabilities": { "yes": 0.22, "no": 0.78 } },
                            "closing_ack": { "probabilities": { "yes": 0.05, "no": 0.95 } },
                            "open_hook": { "probabilities": { "yes": 0.42, "no": 0.58 } }
                        }
                    }));
                }
            }
            // Intent route: p_fact=0.80 高但 p_max=0.18 低 -> 应强搜但保持 casual thinking budget 384！
            Json(json!({
                "answers": {
                    "needs_fact_check": { "probabilities": { "yes": 0.80, "no": 0.20 } },
                    "use_flagship_max": { "probabilities": { "yes": 0.18, "no": 0.82 } },
                    "wants_voice_reply": { "probabilities": { "yes": 0.01, "no": 0.99 } }
                }
            }))
        }),
    );
    let g_addr = spawn_http_router(google_app).await;

    let llm_reqs = Arc::new(Mutex::new(Vec::<Value>::new()));
    let llm_step = Arc::new(AtomicUsize::new(0));
    let lr = llm_reqs.clone();
    let ls = llm_step.clone();
    let ds_app = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(body): Json<Value>| {
            let lr = lr.clone();
            let ls = ls.clone();
            async move {
                lr.lock().unwrap().push(body.clone());
                let msgs = body["messages"].as_array().unwrap();
                let step = ls.fetch_add(1, Ordering::SeqCst);
                if step == 0 {
                    // Round 0: 故意带过严引号 "\"防御龙形态\"" -> 应收到缩词提示且不调 Tavily！
                    return Json(json!({
                        "choices": [{
                            "message": {
                                "role": "assistant",
                                "content": "",
                                "tool_calls": [{
                                    "id": "call_r0",
                                    "type": "function",
                                    "function": { "name": "web_search", "arguments": "{\"query\":\"\\\"防御龙形态\\\"\"}" }
                                }]
                            }
                        }],
                        "usage": { "prompt_tokens": 500, "completion_tokens": 30 }
                    }));
                } else if step == 1 {
                    let t_msg = msgs.last().unwrap()["content"].as_str().unwrap_or("");
                    assert!(
                        t_msg.contains("缩短到 2～3 字"),
                        "精确引号 0 结果应提示模型缩词而非塞 Tavily 噪音"
                    );
                    // Round 1: 缩短词根 "\"极其猫\" AI娘" -> Serper + AnySearch 并行交叉合并！
                    return Json(json!({
                        "choices": [{
                            "message": {
                                "role": "assistant",
                                "content": "",
                                "tool_calls": [{
                                    "id": "call_r1",
                                    "type": "function",
                                    "function": { "name": "web_search", "arguments": "{\"query\":\"\\\"极其猫\\\" AI娘\"}" }
                                }]
                            }
                        }],
                        "usage": { "prompt_tokens": 600, "completion_tokens": 30 }
                    }));
                }
                let t_msg = msgs.last().unwrap()["content"].as_str().unwrap_or("");
                assert!(
                    t_msg.contains("酒馆BotB") && t_msg.contains("白龙娘GPT"),
                    "双引擎交叉验证应同时包含 Serper 与 AnySearch 的互补结果: {t_msg}"
                );
                assert!(!t_msg.contains("应被 URL 去重"), "重复 URL 应被去重");
                Json(json!({
                    "choices": [{
                        "message": { "role": "assistant", "content": "极其猫是Gemini娘，防御龙是GPT白龙啦" }
                    }],
                    "usage": { "prompt_tokens": 700, "completion_tokens": 20 }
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
    cfg.casual_thinking_budget = 384;
    cfg.group_followup_window_seconds = 180;
    cfg.jev_google_endpoint = format!("http://{g_addr}/v1beta/decisions");
    cfg.serper_api_key = "serper-key".to_string();
    cfg.serper_endpoint = format!("http://{serper_addr}/search");
    cfg.anysearch_enabled = true;
    cfg.anysearch_endpoint = format!("http://{any_addr}/v1/search");
    cfg.tavily_api_key = "tavily-key".to_string();
    cfg.tavily_endpoint = format!("http://{tavily_addr}/search");
    cfg.enable_web_search = true;
    cfg.group_debounce_ms = 0;
    cfg.user_cooldown_seconds = 0;

    let store = Store::open(&cfg.data_dir, cfg.timezone_offset_hours).unwrap();
    let fake_now = Arc::new(AtomicI64::new(1_767_000_000));
    let clock = fake_now.clone();
    let svc = BridgeService::new(cfg.clone(), store)
        .unwrap()
        .with_test_hooks(
            Arc::new(move || clock.load(Ordering::SeqCst)),
            Arc::new(|_| Some(0.01)),
            Duration::from_secs(2),
        );

    let addr = spawn_bridge(svc).await;
    let mut ws = connect_test_ws(addr, &cfg.onebot_token, 9995).await;

    // 1) @猫猫 查梗 -> p_fact=0.80, p_max=0.18 保持 384 思考；Serper 无 gl=cn + AnySearch 并行交叉合并；精确引号 0 结果不碰 Tavily！
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v311_1", "user_id": 88888, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "阿明" },
        "message": [
            { "type": "at", "data": { "qq": "10001" } },
            { "type": "text", "data": { "text": " 故障极其猫和防御龙啥梗" } }
        ]
    }));
    let out1 = ws.recv_outbound().await;
    assert!(out1.to_string().contains("白龙"));
    assert_eq!(
        tavily_hits.load(Ordering::SeqCst),
        0,
        "精确引号 0 结果不应污染降级到 Tavily"
    );
    assert_eq!(
        any_hits.load(Ordering::SeqCst),
        2,
        "两轮均应触发 AnySearch 并行交叉验证"
    );
    {
        let sb = serper_bodies.lock().unwrap();
        assert!(
            sb[0].get("gl").is_none(),
            "Serper 绝不能再传 gl=cn 锁死海外中文索引"
        );
        let reqs = llm_reqs.lock().unwrap();
        assert_eq!(
            reqs[0]["thinking_budget"], 256,
            "v4.7.0 强制首轮调工具仅产搜索词，思考预算应压至 256 省输出费"
        );
        assert_eq!(
            reqs.last().unwrap()["thinking_budget"], 384,
            "最终回复轮 p_fact 高但 p_max 低时应保持 384 思考不硬拉 2048"
        );
    }

    // 2) 仍在 180s 点名保温窗内，路人小陈发「你把起床号写复杂点啊」(p_bot=0.83 < 0.85) -> 严格拦截不误认领！
    let calls_before = llm_reqs.lock().unwrap().len();
    fake_now.fetch_add(30, Ordering::SeqCst);
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v311_bystander", "user_id": 20002, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "小陈" },
        "message": [{ "type": "text", "data": { "text": "你把起床号写复杂点啊" } }]
    }));
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        llm_reqs.lock().unwrap().len(),
        calls_before,
        "路人 p_bot=0.83 应被保温窗路人门槛 0.85 拦截"
    );

    // 3) 跳过保温窗，第三人称口头提到名字「把猫猫也带歪了」(无 @、无引用) -> 走 Jev 读空气并被拦截，不再沾名字就哈气！
    fake_now.fetch_add(240, Ordering::SeqCst);
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v311_3rd_person", "user_id": 88888, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "阿明" },
        "message": [{ "type": "text", "data": { "text": "把猫猫也带歪了" } }]
    }));
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        llm_reqs.lock().unwrap().len(),
        calls_before,
        "第三人称口头提到名字应由 Jev 拦截而非硬触发 GroupMention"
    );
}

/// Phase 3 (F.2): 同行 Bot 任意昵称手打 `@昵称` 避让生效（不仅限于 grok/BotB）
#[tokio::test]
async fn test_v4_text_at_arbitrary_peer_bot_nickname_yields() {
    let jev_url = common::spawn_static_jev_systemone(0.15, 0.20, 0.05, 0.88).await;

    let tmp = TempDir::new().unwrap();
    let priv_vcp = MockVcpState::new("ok");
    let grp_vcp = MockVcpState::new("插嘴回复");
    let priv_url = spawn_mock_vcp(priv_vcp).await;
    let grp_url = spawn_mock_vcp(grp_vcp.clone()).await;

    let mut cfg = make_test_config(&tmp, priv_url, grp_url);
    cfg.jev_endpoint = jev_url;
    cfg.jev_api_key = "test-jev-key".to_string();
    cfg.group_debounce_ms = 0;
    cfg.user_cooldown_seconds = 0;

    let store = Store::open(&cfg.data_dir, cfg.timezone_offset_hours).unwrap();
    let fake_now = Arc::new(AtomicI64::new(1_766_100_000));
    let clock = fake_now.clone();
    let svc = BridgeService::new(cfg.clone(), store)
        .unwrap()
        .with_test_hooks(
            Arc::new(move || clock.load(Ordering::SeqCst)),
            Arc::new(|_| Some(0.01)),
            Duration::from_secs(2),
        );

    let addr = spawn_bridge(svc.clone()).await;
    let ws = connect_test_ws(addr, &cfg.onebot_token, 9751).await;

    // 1) 同行 Bot (QQ:77777) 在群里发过言，群名片为任意自定义昵称「赛博小助手」
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "peer_nick_intro", "user_id": 77777, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "赛博小助手" },
        "message": "大家好我是群里的新助手"
    }));
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(svc.buffer.resolve_qq_name("70001", "77777"), "赛博小助手");
    assert_eq!(
        svc.buffer.resolve_qq_name("70001", "QQ:77777"),
        "赛博小助手"
    );

    // 2) 推进 30 秒让同行发言自身的 20s 避让过期，再由群友手打纯文本 `@赛博小助手`（非真 QQ at 段）
    fake_now.fetch_add(30, Ordering::SeqCst);
    assert!(
        !svc.buffer
            .is_peer_bot_yielding("70001", fake_now.load(Ordering::SeqCst)),
        "30 秒后旧的 20s 避让应已过期"
    );
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "text_at_custom_peer", "user_id": 20001, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "阿伟" },
        "message": "@赛博小助手 帮我查一下明天杭州天气"
    }));
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(grp_vcp.call_count(), 0, "手打 @任意同行Bot昵称 不得抢答");
    assert!(
        svc.buffer
            .is_peer_bot_yielding("70001", fake_now.load(Ordering::SeqCst)),
        "手打 @任意同行Bot昵称 必须成功刷新同行避让窗"
    );

    // 3) 10 秒后仍在 25s 避让期内，即便 Jev 返回高 open_hook=0.88，也不得横插一脚抢麦
    fake_now.fetch_add(10, Ordering::SeqCst);
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "after_text_at_peer", "user_id": 20002, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "小林" },
        "message": "顺便也帮看看后天会不会下雨"
    }));
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(
        grp_vcp.call_count(),
        0,
        "手打 @自定义昵称同行Bot 触发的避让期内不得主动抢话"
    );
}

/// Phase 3 (F.3): 防抖原子合并——
/// 1) 普通句 -> 口头叫名不丢首句、不发双回复、旧消息账本落账为 coalesced；
/// 2) `@小星` + 引用回复 -> 补发普通句完整保留 `mention_bot` 与 `quoted_summary` 且旧消息账本落账为 coalesced。
#[tokio::test]
async fn test_v4_debounce_atomic_merge_preserves_order_and_strong_signals() {
    let jev_requests: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let jr = jev_requests.clone();
    let jev_app = Router::new().route(
        "/compatible-mode/v1/systemone",
        post(move |Json(body): Json<Value>| {
            let jr = jr.clone();
            async move {
                let st = body["state"].as_str().unwrap_or("").to_string();
                jr.lock().unwrap().push(st);
                Json(jev_systemone_response(0.90, 0.08, 0.04, 0.30))
            }
        }),
    );
    let jev_addr = spawn_http_router(jev_app).await;

    let tmp = TempDir::new().unwrap();
    let priv_vcp = MockVcpState::new("私聊");
    let grp_vcp = MockVcpState::new("合并回复");
    let priv_url = spawn_mock_vcp(priv_vcp).await;
    let grp_url = spawn_mock_vcp(grp_vcp.clone()).await;

    let mut cfg = make_test_config(&tmp, priv_url, grp_url);
    cfg.jev_endpoint = format!("http://{jev_addr}/compatible-mode/v1/systemone");
    cfg.jev_api_key = "test-jev-key".to_string();
    cfg.group_debounce_ms = 220;
    cfg.user_cooldown_seconds = 0;
    cfg.group_followup_cooldown_seconds = 0;
    cfg.group_daily_limit = 20;
    cfg.model_call_daily_limit = 40;

    let store = Store::open(&cfg.data_dir, cfg.timezone_offset_hours).unwrap();
    let fake_now = Arc::new(AtomicI64::new(1_766_200_000));
    let clock = fake_now.clone();
    let svc = BridgeService::new(cfg.clone(), store.clone())
        .unwrap()
        .with_test_hooks(
            Arc::new(move || clock.load(Ordering::SeqCst)),
            Arc::new(|_| Some(0.99)),
            Duration::from_secs(2),
        );

    let addr = spawn_bridge(svc).await;
    let mut ws = connect_test_ws(addr, &cfg.onebot_token, 9761).await;

    // 1) 普通句 -> 口头叫名（无 @、走 pending_jev）：绝不丢首句、绝不发双回复！
    grp_vcp.enqueue_reply("这配置够稳的");
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "m_ord_first", "user_id": 20001, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "阿伟" },
        "message": "刚把新显卡装上机箱了"
    }));
    tokio::time::sleep(Duration::from_millis(50)).await;
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "m_name_second", "user_id": 20001, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "阿伟" },
        "message": "猫猫你觉得电源650W够不够"
    }));

    let r1 = ws.recv_outbound().await;
    assert_eq!(r1["params"]["message"][0]["data"]["text"], "这配置够稳的");
    tokio::time::sleep(Duration::from_millis(320)).await;
    assert!(
        ws.try_recv_outbound().is_err(),
        "普通句后接叫名句绝不能产生重复定时器发双回复"
    );
    assert_eq!(
        jev_requests.lock().unwrap().len(),
        1,
        "前置防抖合并后只应调用 1 次 Jev"
    );
    assert_eq!(grp_vcp.call_count(), 1, "只应调用 1 次主脑");
    let req1_str = grp_vcp.all_requests()[0].to_string();
    let idx_first = req1_str
        .find("刚把新显卡装上机箱了")
        .expect("首句普通消息绝不能被后发叫名句覆盖丢失");
    let idx_second = req1_str
        .find("猫猫你觉得电源650W够不够")
        .expect("后发叫名句应按顺序保留");
    assert!(idx_first < idx_second, "合并文本应严格按发送顺序排列");
    assert_eq!(
        store
            .get_ledger_state("group:70001:msg:m_ord_first")
            .unwrap()
            .map(|(s, _)| s),
        Some("coalesced".to_string()),
        "被合并的首条消息必须妥善落账为 coalesced，不能停在 buffered 孤儿态"
    );
    assert_eq!(
        store
            .get_ledger_state("group:70001:msg:m_name_second")
            .unwrap()
            .map(|(s, _)| s),
        Some("replied".to_string())
    );

    // 2) 显式 @bot + 引用回复他人消息 -> 补发普通句：必须保留 mention_bot 与 quoted_summary！
    fake_now.fetch_add(30, Ordering::SeqCst);
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "orig_quote_target", "user_id": 20002, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "小李" },
        "message": "我昨晚排位十连败直接掉段了"
    }));
    tokio::time::sleep(Duration::from_millis(60)).await;

    grp_vcp.enqueue_reply("带他去打一把大乱斗散散心吧");
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "m_at_quote", "user_id": 20001, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "阿伟" },
        "message": [
            { "type": "reply", "data": { "id": "orig_quote_target" } },
            { "type": "at", "data": { "qq": "10001" } },
            { "type": "text", "data": { "text": " 帮我看看怎么安慰他" } }
        ]
    }));
    tokio::time::sleep(Duration::from_millis(50)).await;
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "m_plain_followup", "user_id": 20001, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "阿伟" },
        "message": "顺便推荐个下饭视频"
    }));

    let r2 = ws.recv_outbound().await;
    assert_eq!(
        r2["params"]["message"][0]["data"]["text"],
        "带他去打一把大乱斗散散心吧"
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(ws.try_recv_outbound().is_err());
    let req2 = grp_vcp.all_requests().last().unwrap().clone();
    let sys2 = req2["messages"][0]["content"].as_str().unwrap();
    assert!(
        sys2.contains("明确 @ 你或点名找你"),
        "补发普通句绝不能冲刷掉前一条的 mention_bot 强信号"
    );
    assert!(
        sys2.contains("引用目标：[小李(QQ:20002): 我昨晚排位十连败直接掉段了]"),
        "补发普通句绝不能丢失前一条的 quoted_summary"
    );
    let user2 = req2["messages"][1]["content"].as_str().unwrap();
    assert!(
        user2.contains("帮我看看怎么安慰他") && user2.contains("顺便推荐个下饭视频"),
        "两条连发文本应完整合并"
    );
    assert_eq!(
        store
            .get_ledger_state("group:70001:msg:m_at_quote")
            .unwrap()
            .map(|(s, _)| s),
        Some("coalesced".to_string()),
        "被合并的 @ 引用首句必须落账为 coalesced"
    );
}

/// Phase 3 (F.4): `GroupFollowUp` 持锁二次复检防止并发竞态突破 `group_followup_max_turns`
#[tokio::test]
async fn test_v4_group_followup_in_lock_recheck_prevents_over_max_turns() {
    let vcp_calls = Arc::new(AtomicUsize::new(0));
    let vc = vcp_calls.clone();
    let slow_vcp_app = Router::new().route(
        "/v1/chat/completions",
        post(move || {
            let vc = vc.clone();
            async move {
                let n = vc.fetch_add(1, Ordering::SeqCst);
                if n == 1 {
                    // 第 1 次跟进故意慢 150ms，制造第 2 条跟进消息在 session_lock 外排队的真实并发竞态
                    tokio::time::sleep(Duration::from_millis(150)).await;
                }
                Json(json!({
                    "id": format!("chatcmpl-{n}"),
                    "choices": [{
                        "index": 0,
                        "message": { "role": "assistant", "content": format!("回复第{n}条") }
                    }],
                    "usage": { "prompt_tokens": 50, "completion_tokens": 10 }
                }))
            }
        }),
    );
    let grp_addr = spawn_http_router(slow_vcp_app).await;
    let grp_url = format!("http://{grp_addr}/v1");
    let priv_url = spawn_mock_vcp(MockVcpState::new("ok")).await;

    let tmp = TempDir::new().unwrap();
    let mut cfg = make_test_config(&tmp, priv_url, grp_url);
    cfg.group_followup_window_seconds = 60;
    cfg.group_followup_max_turns = 1; // 最多仅允许 1 轮追问
    cfg.group_followup_cooldown_seconds = 0;
    cfg.group_followup_probs = vec![1.0];
    cfg.group_burst_cooldown_seconds = 45;
    cfg.group_debounce_ms = 0;
    cfg.user_cooldown_seconds = 0;
    cfg.group_daily_limit = 20;
    cfg.model_call_daily_limit = 40;

    let store = Store::open(&cfg.data_dir, cfg.timezone_offset_hours).unwrap();
    let now_ts = 1_766_300_000i64;
    let svc = BridgeService::new(cfg.clone(), store.clone())
        .unwrap()
        .with_test_hooks(
            Arc::new(move || now_ts),
            Arc::new(|_| Some(0.01)),
            Duration::from_secs(2),
        );

    let addr = spawn_bridge(svc).await;
    let mut ws = connect_test_ws(addr, &cfg.onebot_token, 9771).await;

    // 1) @点名开启保温窗（max_turns = 1）
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "fu_race_open", "user_id": 20001, "time": now_ts,
        "sender": { "card": "阿伟" },
        "message": [
            { "type": "at", "data": { "qq": "10001" } },
            { "type": "text", "data": { "text": " 今晚吃啥好" } }
        ]
    }));
    let r0 = ws.recv_outbound().await;
    assert_eq!(r0["params"]["message"][0]["data"]["text"], "回复第0条");

    // 2) 并发连发两条普通追问消息：两条都会在进锁前看到 turns_used=0 < max_turns=1，
    //    第 1 条持锁回完后关窗并进突发冷却，第 2 条拿锁后必须被持锁二次复检拦下！
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "fu_race_1", "user_id": 20001, "time": now_ts + 2,
        "sender": { "card": "阿伟" },
        "message": "火锅还是烧烤"
    }));
    tokio::time::sleep(Duration::from_millis(20)).await;
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "fu_race_2", "user_id": 20002, "time": now_ts + 2,
        "sender": { "card": "小林" },
        "message": "我也想跟着吃一顿"
    }));

    let r1 = ws.recv_outbound().await;
    assert_eq!(r1["params"]["message"][0]["data"]["text"], "回复第1条");
    tokio::time::sleep(Duration::from_millis(220)).await;

    assert!(
        ws.try_recv_outbound().is_err(),
        "超出 group_followup_max_turns 的并发追问绝不能发第 2 条跟进回复"
    );
    assert_eq!(
        vcp_calls.load(Ordering::SeqCst),
        2,
        "持锁二次复检拦截的并发跟进必须 0 次模型调用"
    );
    let snap = store.metrics_snapshot(now_ts).unwrap();
    assert_eq!(snap.group_model_calls, 2, "被持锁复检拦截不得扣群配额");
    assert_eq!(snap.followup_triggers, 1);
    assert_eq!(snap.silent_no_replies, 0);
    assert_eq!(
        store.get_ledger_state("group:70001:msg:fu_race_2").unwrap(),
        Some((
            "no_reply".to_string(),
            Some("followup_race_recheck_blocked".to_string())
        ))
    );
}

/// v4.3.0 去清单化自主价值风控（`polarizing_value_risk`）与动态中立模式回归测试：
/// 1) 裸新闻截图即便 `worth_group_comment=0.80`，只要正交维 `polarizing_value_risk=0.85` -> 零主脑调用静默放过（`google_jev_photo_value_risk_skip`）；
/// 2) 文本高争议消息即便 `open_hook=0.90` 且未点名 -> 前置一票否决（`jev_value_risk_veto`）；
/// 3) 轻松游戏吐槽 `open_hook=0.64`、`polarizing_value_risk=0.05` -> 命中文宽后的 0.62 Google 门槛正常回复，且不挂中立紧箍咒；
/// 4) 被明确 `@小星` 追问高争议价值议题（`polarizing_value_risk=0.86`）-> 动态注入【高争议价值议题 · 客观中立核查模式】！
#[tokio::test]
async fn test_v430_autonomous_value_risk_dimension_and_neutral_mode() {
    let seen_jev_reqs: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_jev_reqs_clone = seen_jev_reqs.clone();

    let google_app = Router::new().route(
        "/v1beta/decisions",
        post(move |Json(body): Json<Value>| {
            let log = seen_jev_reqs_clone.clone();
            async move {
                let is_photo_gate = body["questions"].get("worth_group_comment").is_some();
                let is_intent_route = body["questions"].get("use_flagship_max").is_some();
                let input_str = body["input"].to_string();
                log.lock().unwrap().push(body);
                if is_photo_gate {
                    Json(json!({
                        "model": "gemini-decision-1",
                        "answers": {
                            "is_low_effort_sticker": { "probabilities": { "yes": 0.04, "no": 0.96 } },
                            "worth_group_comment": { "probabilities": { "yes": 0.80, "no": 0.20 } },
                            "needs_fact_check": { "probabilities": { "yes": 0.70, "no": 0.30 } },
                            "polarizing_value_risk": { "probabilities": { "yes": 0.85, "no": 0.15 } }
                        }
                    }))
                } else if is_intent_route {
                    let risk = if input_str.contains("这事你怎么看") {
                        0.86
                    } else {
                        0.05
                    };
                    Json(json!({
                        "model": "gemini-decision-1",
                        "answers": {
                            "needs_fact_check": { "probabilities": { "yes": 0.20, "no": 0.80 } },
                            "use_flagship_max": { "probabilities": { "yes": 0.10, "no": 0.90 } },
                            "wants_voice_reply": { "probabilities": { "yes": 0.01, "no": 0.99 } },
                            "polarizing_value_risk": { "probabilities": { "yes": risk, "no": 1.0 - risk } }
                        }
                    }))
                } else if input_str.contains("你女儿呢") {
                    Json(json!({
                        "model": "gemini-decision-1",
                        "answers": {
                            "talking_to_bot": { "probabilities": { "yes": 0.43, "no": 0.57 } },
                            "private_peer_chat": { "probabilities": { "yes": 0.37, "no": 0.63 } },
                            "closing_ack": { "probabilities": { "yes": 0.04, "no": 0.96 } },
                            "open_hook": { "probabilities": { "yes": 0.35, "no": 0.65 } },
                            "polarizing_value_risk": { "probabilities": { "yes": 0.01, "no": 0.99 } }
                        }
                    }))
                } else if input_str.contains("新赛季平衡补丁") {
                    Json(json!({
                        "model": "gemini-decision-1",
                        "answers": {
                            "talking_to_bot": { "probabilities": { "yes": 0.05, "no": 0.95 } },
                            "private_peer_chat": { "probabilities": { "yes": 0.08, "no": 0.92 } },
                            "closing_ack": { "probabilities": { "yes": 0.04, "no": 0.96 } },
                            "open_hook": { "probabilities": { "yes": 0.78, "no": 0.22 } },
                            "polarizing_value_risk": { "probabilities": { "yes": 0.05, "no": 0.95 } }
                        }
                    }))
                } else {
                    Json(json!({
                        "model": "gemini-decision-1",
                        "answers": {
                            "talking_to_bot": { "probabilities": { "yes": 0.05, "no": 0.95 } },
                            "private_peer_chat": { "probabilities": { "yes": 0.05, "no": 0.95 } },
                            "closing_ack": { "probabilities": { "yes": 0.02, "no": 0.98 } },
                            "open_hook": { "probabilities": { "yes": 0.90, "no": 0.10 } },
                            "polarizing_value_risk": { "probabilities": { "yes": 0.82, "no": 0.18 } }
                        }
                    }))
                }
            }
        }),
    );
    let g_addr = spawn_http_router(google_app).await;
    let img_url = spawn_mock_png_server("/controversy_news.png").await;

    let grp_vcp = MockVcpState::new("笑死这游戏更新真离谱");
    let grp_url = spawn_mock_vcp(grp_vcp.clone()).await;
    let priv_url = spawn_mock_vcp(MockVcpState::new("ok")).await;

    let tmp = TempDir::new().unwrap();
    let mut cfg = make_test_config(&tmp, priv_url, grp_url);
    cfg.vcp_group_agent = "qwen4-max".to_string();
    cfg.vcp_group_casual_agent = "qwen4-max".to_string();
    cfg.jev_google_endpoint = format!("http://{g_addr}/v1beta/decisions");
    cfg.jev_google_proxy_secret = "test-google-secret".to_string();
    cfg.jev_google_api_key = "test-google-key".to_string();
    cfg.enable_image = true;
    cfg.group_debounce_ms = 0;
    cfg.user_cooldown_seconds = 0;
    cfg.group_followup_window_seconds = 60;
    cfg.group_followup_max_turns = 2;
    cfg.group_followup_cooldown_seconds = 0;
    cfg.random_reply_cooldown_seconds = 0;

    let store = Store::open(&cfg.data_dir, cfg.timezone_offset_hours).unwrap();
    let now_ts = 1_766_400_000i64;
    let svc = BridgeService::new(cfg.clone(), store.clone())
        .unwrap()
        .with_test_hooks(
            Arc::new(move || now_ts),
            Arc::new(|_| Some(0.99)),
            Duration::from_secs(2),
        );

    let addr = spawn_bridge(svc).await;
    let mut ws = connect_test_ws(addr, &cfg.onebot_token, 9772).await;

    // 1) 高争议裸图（worth=0.80 但 polarizing_value_risk=0.85）-> 零主脑调用静默放过
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v430_risk_photo", "user_id": 20001, "time": now_ts,
        "sender": { "card": "阿伟" },
        "message": [
            { "type": "image", "data": { "url": img_url, "sub_type": 0 } }
        ]
    }));
    tokio::time::sleep(Duration::from_millis(240)).await;
    assert!(ws.try_recv_outbound().is_err());
    assert_eq!(grp_vcp.all_requests().len(), 0);
    assert_eq!(
        store
            .get_ledger_state("group:70001:msg:v430_risk_photo")
            .unwrap(),
        Some((
            "no_reply".to_string(),
            Some("google_jev_photo_value_risk_skip".to_string())
        ))
    );

    // 2) 未点名的高争议现实文本（open_hook=0.90 但 polarizing_value_risk=0.82）-> 前置一票否决
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v430_risk_text", "user_id": 20001, "time": now_ts + 2,
        "sender": { "card": "阿伟" },
        "message": "刚刷到一个高争议现实事件，这帮人全都不值得信"
    }));
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(ws.try_recv_outbound().is_err());
    assert_eq!(grp_vcp.all_requests().len(), 0);
    assert_eq!(
        store
            .get_ledger_state("group:70001:msg:v430_risk_text")
            .unwrap(),
        Some((
            "filtered".to_string(),
            Some("jev_value_risk_veto".to_string())
        ))
    );

    // 3) 轻松游戏吐槽（open_hook=0.64 >= 0.62, value_risk=0.05）-> 放宽后的 Google 门槛顺利放行且不挂中立模式！
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v430_game_joke", "user_id": 20002, "time": now_ts + 5,
        "sender": { "card": "小林" },
        "message": "这游戏新赛季平衡补丁直接把近战全砍废了哈哈"
    }));
    let reply = ws.recv_outbound().await;
    assert_eq!(
        reply["params"]["message"][0]["data"]["text"],
        "笑死这游戏更新真离谱"
    );

    // 4) 明确 `@小星` 追问高争议价值议题 -> 触发动态【高争议价值议题 · 客观中立核查模式】
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v430_risk_mention", "user_id": 20002, "time": now_ts + 8,
        "sender": { "card": "小林" },
        "message": [
            { "type": "at", "data": { "qq": "10001" } },
            { "type": "text", "data": { "text": " 刚才那个热搜这事你怎么看" } }
        ]
    }));
    let _ = ws.recv_outbound().await;

    // 4.5) v4.3.1 回归：刚在点名保温窗里的同一位群友（小林）转头问旁人“你女儿呢”（p_bot=0.43, p_peer_veto=0.37）-> 严禁抢答！
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v431_partner_ask_other", "user_id": 20002, "time": now_ts + 12,
        "sender": { "card": "小林" },
        "message": "你女儿呢"
    }));
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        ws.try_recv_outbound().is_err(),
        "保温窗当事人转头问旁人（p_bot=0.43）绝不能抢答"
    );
    assert_eq!(
        store
            .get_ledger_state("group:70001:msg:v431_partner_ask_other")
            .unwrap(),
        Some((
            "filtered".to_string(),
            Some("jev_bystander_skip_keep_window".to_string())
        ))
    );

    let jev_reqs = seen_jev_reqs.lock().unwrap();
    assert!(
        jev_reqs
            .iter()
            .any(|r| r["questions"].get("polarizing_value_risk").is_some()),
        "Jev 请求必须包含独立正交的 polarizing_value_risk 维度"
    );

    let vcp_reqs = grp_vcp.all_requests();
    assert_eq!(vcp_reqs.len(), 2);
    let game_sys = vcp_reqs[0]["messages"][0]["content"]
        .as_str()
        .unwrap_or_default();
    assert!(
        !game_sys.contains("高争议价值议题 · 客观中立核查模式"),
        "正常游戏吐槽不应挂上高争议中立模式紧箍咒"
    );
    let mention_sys = vcp_reqs[1]["messages"][0]["content"]
        .as_str()
        .unwrap_or_default();
    assert!(
        mention_sys.contains("高争议价值议题 · 客观中立核查模式"),
        "被明确 @ 追问高争议议题时必须动态注入客观中立核查模式"
    );

    // 5) 校验公开示例群人设模板存在、非空，且保持高争议中立提示与静态缓存卫生
    let real_persona = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/prompts/group_persona.md"
    ))
    .unwrap();
    assert!(
        !real_persona.trim().is_empty()
            && real_persona.contains("高争议话题")
            && !real_persona.contains("{{VarTimeNow}}"),
        "prompts/group_persona.md 应保持中立边界提示且不含破坏 KV 缓存的动态时间宏"
    );
}

/// v4.3.0 同行 AI 单轮幽默接梗 + 四道防死循环锁（活跃群才接、单轮断链、300s CD、同行发话不再全局禁言人类）专项测试
#[tokio::test]
async fn test_v430_peer_bot_oneshot_chime_and_anti_loop_locks() {
    let jev_url = common::spawn_static_jev_systemone(0.10, 0.15, 0.04, 0.85).await;

    let tmp = TempDir::new().unwrap();
    let grp_vcp = MockVcpState::new("哈哈这句补刀绝了");
    let grp_url = spawn_mock_vcp(grp_vcp.clone()).await;
    let priv_url = spawn_mock_vcp(MockVcpState::new("ok")).await;

    let mut cfg = make_test_config(&tmp, priv_url, grp_url);
    cfg.jev_endpoint = jev_url;
    cfg.jev_api_key = "test-jev-key".to_string();
    cfg.peer_bot_qq = std::collections::HashSet::from(["77777".to_string()]);
    cfg.group_debounce_ms = 0;
    cfg.user_cooldown_seconds = 0;
    cfg.group_followup_cooldown_seconds = 0;
    cfg.random_reply_cooldown_seconds = 0;

    let store = Store::open(&cfg.data_dir, cfg.timezone_offset_hours).unwrap();
    let fake_now = Arc::new(AtomicI64::new(1_766_500_000));
    let clock = fake_now.clone();
    let svc = BridgeService::new(cfg.clone(), store.clone())
        .unwrap()
        .with_test_hooks(
            Arc::new(move || clock.load(Ordering::SeqCst)),
            Arc::new(|_| Some(0.99)),
            Duration::from_secs(2),
        );

    let addr = spawn_bridge(svc).await;
    let mut ws = connect_test_ws(addr, &cfg.onebot_token, 9773).await;

    // 1) 空群无人聊天时同行发话 -> 冷群拦截（peer_bot_no_human_context），零调用
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "peer_cold_1", "user_id": 77777, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "BotB" },
        "message": "空群测试大家早安"
    }));
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(grp_vcp.call_count(), 0);
    assert_eq!(
        store.get_ledger_state("group:70001:msg:peer_cold_1").unwrap(),
        Some((
            "filtered".to_string(),
            Some("peer_bot_no_human_context".to_string())
        ))
    );

    // 2) 人类发一条普通短句暖场（不含长文），再由同行 AI 发高梗吐槽 -> 小星自然单轮补刀一句，且 prompt 携带同行单轮禁反问提醒！
    fake_now.fetch_add(10, Ordering::SeqCst);
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "human_warm", "user_id": 20001, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "阿伟" },
        "message": "6"
    }));
    tokio::time::sleep(Duration::from_millis(80)).await;

    fake_now.fetch_add(3, Ordering::SeqCst);
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "peer_funny_1", "user_id": 77777, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "BotB" },
        "message": "算盘珠子都崩阿伟脸上了，你明明想看他钱包放烟花"
    }));
    let r1 = ws.recv_outbound().await;
    assert_eq!(r1["params"]["message"][0]["data"]["text"], "哈哈这句补刀绝了");
    assert_eq!(grp_vcp.call_count(), 1);
    let peer_reqs = grp_vcp.all_requests();
    let peer_sys = peer_reqs[0]["messages"][0]["content"]
        .as_str()
        .unwrap_or_default();
    assert!(
        peer_sys.contains("同行 AI 单轮接梗提醒"),
        "回复同行 AI 时必须注入单轮禁反问提示词"
    );

    // 3) 同行紧接着回嘴（期间无人类插话）-> 断链硬锁 peer_bot_chain_break 拦截，绝不乒乓球！
    fake_now.fetch_add(4, Ordering::SeqCst);
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "peer_pingpong_2", "user_id": 77777, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "BotB" },
        "message": "嘿你别揭我老底呀"
    }));
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(grp_vcp.call_count(), 1);
    assert_eq!(
        store
            .get_ledger_state("group:70001:msg:peer_pingpong_2")
            .unwrap(),
        Some((
            "filtered".to_string(),
            Some("peer_bot_chain_break".to_string())
        ))
    );

    // 4) 推进 95 秒（过了 90s 硬冷却，但仍在 300s 同行接梗 CD 内），人类刚说过话，同行再发高梗 -> 仍被 300s 同行 CD 拦住，而人类消息不受同行禁言可正常回复！
    fake_now.fetch_add(95, Ordering::SeqCst);
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "human_after_peer", "user_id": 20002, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "小林" },
        "message": "今天午饭吃水煮鸡胸肉太惨了"
    }));
    let r2 = ws.recv_outbound().await;
    assert_eq!(r2["params"]["message"][0]["data"]["text"], "哈哈这句补刀绝了");
    assert_eq!(grp_vcp.call_count(), 2);

    // 推进 65 秒，人类说 1 句后同行再说 -> 累计距上次接同行仅 139s < 300s，命中 peer_bot_chime_cooldown！
    fake_now.fetch_add(65, Ordering::SeqCst);
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "human_warm_2", "user_id": 20001, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "阿伟" },
        "message": "6"
    }));
    tokio::time::sleep(Duration::from_millis(60)).await;
    fake_now.fetch_add(2, Ordering::SeqCst);
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "peer_cd_3", "user_id": 77777, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "BotB" },
        "message": "再来一条测试五分钟冷却的高梗吐槽"
    }));
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(grp_vcp.call_count(), 2);
    assert_eq!(
        store.get_ledger_state("group:70001:msg:peer_cd_3").unwrap(),
        Some((
            "filtered".to_string(),
            Some("peer_bot_chime_cooldown".to_string())
        ))
    );
}
