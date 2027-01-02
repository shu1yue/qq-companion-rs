mod common;

use axum::{routing::post, Json, Router};
use common::{
    connect_test_ws, connect_test_ws_with_handler, make_test_config, spawn_bridge,
    spawn_http_router, spawn_mock_png_server, spawn_mock_vcp, MockVcpState,
};
use qq_companion_rs::config::CacheMode;
use qq_companion_rs::models::{Scene, TriggerKind, VcpUsage};
use qq_companion_rs::service::BridgeService;
use qq_companion_rs::store::{ReserveOutcome, ReserveRequest, SleepPolicy, Store};
use rusqlite::Connection;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tempfile::TempDir;

/// 1. v4.6.2 裸 @ 唤醒 + 主人命令精准隔离（@BotB /sleep 不误睡、坏参数不误操作、口语“醒醒”可唤醒、私聊日常“起床了”不劫持、群内 /stats 不泄私聊账单）
#[tokio::test]
async fn test_v462_bare_at_wake_owner_commands_and_group_stats_privacy() {
    let tmp = TempDir::new().unwrap();
    let priv_vcp = MockVcpState::new("早呀阿明，今天精神不错嘛");
    let grp_vcp = MockVcpState::new("在呢在呢，喊我干嘛");
    let priv_url = spawn_mock_vcp(priv_vcp.clone()).await;
    let grp_url = spawn_mock_vcp(grp_vcp.clone()).await;

    let mut cfg = make_test_config(&tmp, priv_url, grp_url);
    cfg.owner_qq = "10056001".to_string();
    cfg.peer_bot_qq = HashSet::from(["77778".to_string()]);
    cfg.allowed_group_ids = HashSet::from(["70001".to_string(), "70002".to_string()]);
    cfg.group_debounce_ms = 0;
    cfg.private_debounce_ms = 0;
    cfg.user_cooldown_seconds = 0;
    cfg.private_cooldown_seconds = 0;
    cfg.group_daily_limit = 30;
    cfg.private_daily_limit = 30;
    cfg.model_call_daily_limit = 60;

    let store = Store::open(&cfg.data_dir, cfg.timezone_offset_hours).unwrap();
    let fake_now = Arc::new(AtomicI64::new(1_772_000_000));
    let clock = fake_now.clone();
    let svc = BridgeService::new(cfg.clone(), store.clone())
        .unwrap()
        .with_test_hooks(
            Arc::new(move || clock.load(Ordering::SeqCst)),
            Arc::new(|_| Some(0.99)),
            Duration::from_secs(2),
        );

    let addr = spawn_bridge(svc).await;
    let mut ws = connect_test_ws(addr, &cfg.onebot_token, 9600).await;

    // 1) 裸 @小星（无文字）不再被 empty_message 吞掉，必须正常响应
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v462_bare_at", "user_id": 20001, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "阿伟" },
        "message": [{ "type": "at", "data": { "qq": "10001" } }]
    }));
    let r_bare = ws.recv_outbound().await;
    assert_eq!(r_bare["params"]["message"][0]["data"]["text"], "在呢在呢，喊我干嘛");

    // 2) 主人私聊发日常“起床了”（当前没有任何群在深睡）-> 走正常私聊，绝不被唤醒指令劫持
    fake_now.fetch_add(10, Ordering::SeqCst);
    ws.send_event(json!({
        "post_type": "message", "message_type": "private",
        "message_id": "v462_priv_morning", "user_id": 10056001, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "nickname": "阿明" },
        "message": "起床了"
    }));
    let r_priv = ws.recv_outbound().await;
    assert_eq!(r_priv["params"]["message"][0]["data"]["text"], "早呀阿明，今天精神不错嘛");
    assert_eq!(priv_vcp.call_count(), 1, "无群深睡时私聊“起床了”必须正常进入私聊模型");

    // 3) 主人在群里 @同行Bot(BotB) + /sleep -> 绝不误睡小星
    fake_now.fetch_add(10, Ordering::SeqCst);
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v462_at_other_sleep", "user_id": 10056001, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "阿明" },
        "message": [
            { "type": "at", "data": { "qq": "77778" } },
            { "type": "text", "data": { "text": " /sleep" } }
        ]
    }));
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert!(
        !store
            .is_group_deep_sleeping("70001", fake_now.load(Ordering::SeqCst))
            .unwrap(),
        "主人 @其他Bot 发 /sleep 绝不能误睡小星"
    );

    // 4) 主人在群 70001 发 /sleep -> 深睡生效；接着发 /wake bad_arg -> 拒绝非法参数且不误唤醒
    fake_now.fetch_add(10, Ordering::SeqCst);
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v462_real_sleep", "user_id": 10056001, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "阿明" },
        "message": "/sleep"
    }));
    let r_sleep = ws.recv_outbound().await;
    assert!(r_sleep.to_string().contains("深睡") || r_sleep.to_string().contains("歇"));
    assert!(store
        .is_group_deep_sleeping("70001", fake_now.load(Ordering::SeqCst))
        .unwrap());

    fake_now.fetch_add(10, Ordering::SeqCst);
    ws.send_event(json!({
        "post_type": "message", "message_type": "private",
        "message_id": "v462_bad_wake", "user_id": 10056001, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "nickname": "阿明" },
        "message": "/wake bad_group_xyz"
    }));
    let r_bad = ws.recv_outbound().await;
    assert!(
        r_bad.to_string().contains("参数") || r_bad.to_string().contains("无法识别"),
        "非法 /wake 参数必须明确提示: {r_bad}"
    );
    assert!(
        store
            .is_group_deep_sleeping("70001", fake_now.load(Ordering::SeqCst))
            .unwrap(),
        "非法 /wake 参数绝不能静默误唤醒全部群"
    );

    // 5) 主人在深睡群 70001 直接口语喊“醒醒”（不 @、不写全名）-> 必须成功唤醒
    fake_now.fetch_add(10, Ordering::SeqCst);
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v462_oral_wake", "user_id": 10056001, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "阿明" },
        "message": "醒醒"
    }));
    let r_wake = ws.recv_outbound().await;
    assert!(
        r_wake.to_string().contains("醒") || r_wake.to_string().contains("营业"),
        "深睡群口语喊醒醒应返回唤醒确认: {r_wake}"
    );
    assert!(
        !store
            .is_group_deep_sleeping("70001", fake_now.load(Ordering::SeqCst))
            .unwrap(),
        "口语喊醒醒必须解除本群深睡"
    );

    // 6) 群内执行 /stats 绝不泄露私聊调用数与估算 RMB 总账单
    fake_now.fetch_add(10, Ordering::SeqCst);
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v462_group_stats", "user_id": 10056001, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "阿明" },
        "message": "/stats"
    }));
    let r_stats = ws.recv_outbound().await;
    let stats_text = r_stats["params"]["message"][0]["data"]["text"]
        .as_str()
        .unwrap_or("");
    assert!(
        !stats_text.contains("私聊") && !stats_text.contains("估算"),
        "群内 /stats 严禁泄露私聊明细与估算账单: {stats_text}"
    );
}

/// 2. v4.6.2 私聊引用走 get_msg 附带旧图 + 表情包不覆盖 last_private_images + 显式“别发语音”覆盖所有语音出口
#[tokio::test]
async fn test_v462_private_quote_get_msg_and_reject_voice_override() {
    let pic_url = spawn_mock_png_server("/quoted_priv.png").await;
    let tmp = TempDir::new().unwrap();
    let priv_vcp = MockVcpState::new("[VOICE]收到啦，我看看你引用的旧图");
    let grp_vcp = MockVcpState::new("群回复");
    let priv_url = spawn_mock_vcp(priv_vcp.clone()).await;
    let grp_url = spawn_mock_vcp(grp_vcp).await;

    let mut cfg = make_test_config(&tmp, priv_url, grp_url);
    cfg.enable_image = true;
    cfg.enable_tts = true;
    cfg.tts_endpoint = "http://127.0.0.1:9/tts".to_string();
    cfg.private_debounce_ms = 0;
    cfg.private_cooldown_seconds = 0;
    cfg.private_daily_limit = 20;
    cfg.model_call_daily_limit = 30;

    let store = Store::open(&cfg.data_dir, cfg.timezone_offset_hours).unwrap();
    let now_ts = 1_772_100_000i64;
    let svc = BridgeService::new(cfg.clone(), store)
        .unwrap()
        .with_test_hooks(
            Arc::new(move || now_ts),
            Arc::new(|_| None),
            Duration::from_secs(2),
        );
    let addr = spawn_bridge(svc).await;

    let get_msg_calls = Arc::new(AtomicUsize::new(0));
    let gmc = get_msg_calls.clone();
    let pic_for_ws = pic_url.clone();
    let id_gen = Arc::new(AtomicI64::new(9700));
    let mut ws = connect_test_ws_with_handler(addr, &cfg.onebot_token, move |frame| {
        let action = frame.get("action").and_then(|v| v.as_str()).unwrap_or("");
        if action == "get_msg" {
            gmc.fetch_add(1, Ordering::SeqCst);
            return (
                json!({
                    "message_id": 55501,
                    "sender": { "user_id": 88888, "nickname": "阿明" },
                    "message": [
                        { "type": "text", "data": { "text": "旧账单截图在这" } },
                        { "type": "image", "data": { "file": "old.png", "url": pic_for_ws, "sub_type": 0 } }
                    ]
                }),
                false,
            );
        }
        let mid = id_gen.fetch_add(1, Ordering::SeqCst);
        (json!({ "message_id": mid }), true)
    })
    .await;

    // 私聊引用历史消息 55501，同时显式要求“不要发语音”
    ws.send_event(json!({
        "post_type": "message", "message_type": "private",
        "message_id": "v462_priv_quote", "user_id": 88888, "time": now_ts,
        "sender": { "nickname": "阿明" },
        "message": [
            { "type": "reply", "data": { "id": "55501" } },
            { "type": "text", "data": { "text": "帮我核对下这张图，不要发语音" } }
        ]
    }));
    let out = ws.recv_outbound().await;
    assert_eq!(get_msg_calls.load(Ordering::SeqCst), 1, "私聊引用必须调 OneBot get_msg 解析原消息");
    assert_eq!(
        out["params"]["message"][0]["type"], "text",
        "用户明确说“不要发语音”时必须覆盖 [VOICE] 指令改发纯文字: {out}"
    );
    let req = priv_vcp.last_request().unwrap();
    let req_str = req.to_string();
    assert!(
        req_str.contains("对方本条引用的历史消息") && req_str.contains("旧账单截图在这"),
        "私聊 Prompt 必须注入引用原文: {req_str}"
    );
    assert!(
        req_str.contains("data:image/png;base64,"),
        "私聊引用旧图必须通过 base64 送进多模态模型: {req_str}"
    );
}

/// 3. v4.6.2 SQLite v4 迁移 + 第 15 条 imp=5 笔记动态兜底召回 + 冒号切词 + 体力按比例回蓝 + ENABLE_LONG_TERM_MEMORY=false 封堵 lookup_meme 泄漏
#[tokio::test]
async fn test_v462_sqlite_v4_memory_eviction_stamina_and_meme_memory_flag() {
    let tmp = TempDir::new().unwrap();
    let now_ts = 1_772_200_000i64;

    // A) 模拟 v4.6.0 -> v4.6.1 升级后 bot_self_messages 中存在 recent_msg_id=0 且顺序混杂的旧行，验证 v4 迁移按时间正序重建并回填
    {
        let pre = Store::open(tmp.path(), 8).unwrap();
        pre.append_group_recent_message("70001", "m_bot_1", "10001", "小星", now_ts - 200, "较早的发言", true, 300)
            .unwrap();
        pre.append_group_recent_message("70001", "m_bot_2", "10001", "小星", now_ts - 100, "较晚的发言", true, 300)
            .unwrap();
        drop(pre);
        let db_path = tmp.path().join("bridge_state.db");
        let conn = Connection::open(&db_path).unwrap();
        conn.execute("DELETE FROM bot_self_messages", []).unwrap();
        // 故意先插较晚、再插较早，且 recent_msg_id 置 0，模拟旧版迁移乱序脏行
        conn.execute(
            "INSERT INTO bot_self_messages (group_id, message_id, recent_msg_id, timestamp, content) VALUES ('70001', 'm_bot_2', 0, ?1, '较晚的发言')",
            rusqlite::params![now_ts - 100],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO bot_self_messages (group_id, message_id, recent_msg_id, timestamp, content) VALUES ('70001', 'm_bot_1', 0, ?1, '较早的发言')",
            rusqlite::params![now_ts - 200],
        )
        .unwrap();
        conn.execute("PRAGMA user_version = 3", []).unwrap();
    }

    let store = Store::open(tmp.path(), 8).unwrap();
    let ver: i64 = {
        let conn = Connection::open(tmp.path().join("bridge_state.db")).unwrap();
        conn.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap()
    };
    assert!(ver >= 5, "SQLite Schema 必须升级至 v5+, actual={ver}");
    let self_msgs = store.list_bot_self_messages_asc("70001", None, 20).unwrap();
    assert_eq!(self_msgs.len(), 2);
    assert_eq!(self_msgs[0].message_id, "m_bot_1", "v4 迁移后必须严格按时间正序重建");
    assert_eq!(self_msgs[1].message_id, "m_bot_2");
    let recent_ids: Vec<i64> = {
        let conn = Connection::open(tmp.path().join("bridge_state.db")).unwrap();
        let mut stmt = conn
            .prepare("SELECT recent_msg_id FROM bot_self_messages WHERE group_id = '70001' ORDER BY id ASC")
            .unwrap();
        stmt.query_map([], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    assert_eq!(recent_ids.len(), 2);
    assert!(recent_ids[0] > 0 && recent_ids[1] > recent_ids[0]);

    // B) 写入 15 条 importance=5 核心笔记，前 14 条进 Layer 1，第 15 条被挤出后必须在 Layer 3 动态召回（不再进黑洞），且支持冒号切词“群梗:量子猫”
    for i in 1..=14 {
        store
            .upsert_memory_note(
                "group_70001",
                &format!("A核心_{i:02}"),
                &format!("静态核心内容{i}"),
                &format!("静态{i}"),
                5,
                now_ts,
            )
            .unwrap();
    }
    store
        .upsert_memory_note(
            "group_70001",
            "Z群梗:量子猫",
            "被挤出前14条的重要群梗，群里提量子猫是在调侃薛定谔的服务器",
            "量子猫,服务器",
            5,
            now_ts,
        )
        .unwrap();
    let (_static_block, core_keys) = store
        .build_static_memory_block_with_keys("group_70001", 18)
        .unwrap();
    assert_eq!(core_keys.len(), 14);
    assert!(!core_keys.contains("Z群梗:量子猫"), "第 15 条按字母序排在后面，不在 Layer 1 静态前缀中");
    let dyn_block = store
        .recall_dynamic_notes_excluding(
            "group_70001",
            "今天又聊到量子猫了",
            now_ts,
            4,
            &["小星".to_string()],
            &core_keys,
        )
        .unwrap()
        .expect("被挤出前 14 条的 imp=5 笔记必须在 Layer 3 动态兜底召回！");
    assert!(dyn_block.contains("薛定谔的服务器"), "got: {dyn_block}");

    // C) 体力按比例浅睡：当前体力 0.96（距 1.0 仅差 0.04 格 * 3600s = 144s），浅睡时长应约 144s 而不是硬睡 25 分钟！
    let policy = SleepPolicy {
        stamina_max: 4.0,
        stamina_refill_secs: 3600,
        overheat_window_secs: 1800,
        overheat_chime_threshold: 5,
        light_sleep_min_secs: 1500,
        light_sleep_max_secs: 2700,
    };
    store
        .register_or_get_event(
            "group:70009:msg:stamina_test_1",
            "stamina_test_1",
            "hash_stamina_1",
            Scene::Group,
            "70009",
            "20001",
            now_ts,
        )
        .unwrap();
    {
        let conn = Connection::open(tmp.path().join("bridge_state.db")).unwrap();
        conn.execute(
            "INSERT INTO group_sleep_state (group_id, stamina, last_refill_ts, light_sleep_until_ts, deep_sleep_until_ts, updated_ts)
             VALUES ('70009', 0.96, ?1, 0, 0, ?1)",
            rusqlite::params![now_ts],
        )
        .unwrap();
    }
    let outcome = store
        .check_and_reserve_dispatch(ReserveRequest {
            dedup_key: "group:70009:msg:stamina_test_1",
            scene: Scene::Group,
            trigger: TriggerKind::GroupRandom,
            target_id: "70009",
            sender_id: "20001",
            now_ts,
            user_cooldown_secs: 0,
            group_random_cooldown_secs: 0,
            group_random_daily_limit: 0,
            sleep_policy: Some(policy),
            private_daily_limit: 50,
            group_daily_limit: 50,
            group_random_soft_stop_calls: 0,
            global_daily_limit: 100,
        })
        .unwrap();
    assert!(
        matches!(outcome, ReserveOutcome::CooldownBlocked("group_stamina_depleted_light_sleep")),
        "体力不足 1.0 应拦截本次随机冒泡并进入按比例浅睡: {outcome:?}"
    );
    let snap = store.get_group_sleep_snapshot("70009", now_ts, policy).unwrap();
    assert!(
        snap.light_sleep_remaining_secs >= 60 && snap.light_sleep_remaining_secs <= 200,
        "体力 0.96 时浅睡应按剩余回蓝时间（~144s）计算，而非写死 1500s: got {}",
        snap.light_sleep_remaining_secs
    );
}

/// 4. v4.6.2 私聊 12 轮自动提炼注入真实主人昵称（绝不写死“熟人”）+ 连发 2 张纯图拉图失败干净中止（绝不泄包装语/脑补看图）
#[tokio::test]
async fn test_v462_private_12_turn_auto_distill_owner_name_and_coalesced_pure_photo_failure() {
    let tmp = TempDir::new().unwrap();
    let priv_vcp = MockVcpState::new("嗯嗯我知道啦");
    let grp_vcp = MockVcpState::new(
        r#"{"profiles":[{"user_id":"88888","display_name":"阿明","aliases":"阿远","summary":"喜欢深夜聊架构的主人"}],"notes":[]}"#,
    );
    let priv_url = spawn_mock_vcp(priv_vcp.clone()).await;
    let grp_url = spawn_mock_vcp(grp_vcp.clone()).await;

    let mut cfg = make_test_config(&tmp, priv_url, grp_url);
    cfg.enable_long_term_memory = true;
    cfg.enable_image = true;
    cfg.memory_distill_batch_size = 60; // 群聊 60 条阈值，但私聊必须独立 12 轮自动触发！
    cfg.private_debounce_ms = 0;
    cfg.group_debounce_ms = 80;
    cfg.private_cooldown_seconds = 0;
    cfg.user_cooldown_seconds = 0;
    cfg.private_daily_limit = 50;
    cfg.group_daily_limit = 50;
    cfg.model_call_daily_limit = 100;

    let store = Store::open(&cfg.data_dir, cfg.timezone_offset_hours).unwrap();
    let fake_now = Arc::new(AtomicI64::new(1_772_300_000));
    let clock = fake_now.clone();
    let svc = BridgeService::new(cfg.clone(), store.clone())
        .unwrap()
        .with_test_hooks(
            Arc::new(move || clock.load(Ordering::SeqCst)),
            Arc::new(|_| Some(0.99)),
            Duration::from_secs(2),
        );
    let addr = spawn_bridge(svc).await;
    let mut ws = connect_test_ws(addr, &cfg.onebot_token, 9800).await;

    // A) 连续发送 12 轮私聊对话（每轮带真实昵称“阿明”）-> 第 12 轮即刻自动触发后台提炼，绝不傻等 60 轮，且 transcript 用“阿明”不用“熟人”
    for i in 1..=12 {
        fake_now.fetch_add(15, Ordering::SeqCst);
        ws.send_event(json!({
            "post_type": "message", "message_type": "private",
            "message_id": format!("v462_p12_{i}"), "user_id": 88888, "time": fake_now.load(Ordering::SeqCst),
            "sender": { "nickname": "阿明" },
            "message": format!("今天第{i}轮私聊聊聊服务器架构和咖啡口味")
        }));
        let _ = ws.recv_outbound().await;
    }

    // 等待异步后台私聊提炼完成（Scene::Private 提炼走 priv_vcp，12 轮对话后应出现第 13 次提炼请求）
    let mut distill_req = None;
    for _ in 0..40 {
        let reqs = priv_vcp.all_requests();
        if let Some(r) = reqs
            .into_iter()
            .find(|r| r.to_string().contains("档案提炼") || r.to_string().contains("阿明(QQ:88888)"))
        {
            distill_req = Some(r);
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let distill_req = distill_req.expect("私聊满 12 轮必须自动触发后台记忆提炼（独立于群聊 60 条阈值）");
    let distill_str = distill_req.to_string();
    assert!(
        distill_str.contains("阿明(QQ:88888)") && !distill_str.contains("熟人(QQ:88888)"),
        "私聊提炼记录必须使用真实主人称呼而非硬编码“熟人”: {distill_str}"
    );

    // B) 群聊连发 2 张均拉取失败的纯图片（@小星）-> 合并后纯文本为空，拉图失败干净中止记 image_fetch_failed，绝不把包装语喂给模型脑补！
    let before_grp_calls = grp_vcp.call_count();
    fake_now.fetch_add(20, Ordering::SeqCst);
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v462_bad_img_1", "user_id": 20001, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "阿伟" },
        "message": [
            { "type": "at", "data": { "qq": "10001" } },
            { "type": "image", "data": { "file": "bad1.png", "url": "http://127.0.0.1:9/bad1.png", "sub_type": 0 } }
        ]
    }));
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v462_bad_img_2", "user_id": 20001, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "阿伟" },
        "message": [
            { "type": "image", "data": { "file": "bad2.png", "url": "http://127.0.0.1:9/bad2.png", "sub_type": 0 } }
        ]
    }));
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        grp_vcp.call_count(),
        before_grp_calls,
        "连发纯图全部下载失败时，合并后不得凭包装语调用主脑瞎编看图"
    );
    let ledger_state = store
        .get_ledger_state("group:70001:msg:v462_bad_img_2")
        .unwrap();
    assert_eq!(
        ledger_state.as_ref().map(|(s, _)| s.as_str()),
        Some("failed"),
        "纯图拉图失败必须记为 failed: {ledger_state:?}"
    );
}

/// 7. v4.6.5 Jev 语义路由自动补捞近期历史图片（不靠关键词词表打地鼠）+ 2MP 高清视觉上限：
///    1) 群友发图后 45s（超 25s 隐式窗）用无“图”字口语提问“你认识这三个都是谁吗” -> Jev 收到 refers_to_recent_image 维度且判 yes -> 自动补捞原图以 max_pixels=2073600 喂给 qwen4-max；
///    2) 随后 10s 内聊无关文字话题“晚上吃点啥好呢” -> Jev 判 refers_to_recent_image=no -> 绝不误附带旧图！
#[tokio::test]
async fn test_v465_jev_semantic_recent_image_recall_and_2mp_vision() {
    let tmp = TempDir::new().unwrap();
    let pic_url = spawn_mock_png_server("/three_maids.png").await;
    let priv_vcp = MockVcpState::new("ok");
    let grp_vcp = MockVcpState::new("ok");
    let priv_url = spawn_mock_vcp(priv_vcp.clone()).await;
    let grp_url = spawn_mock_vcp(grp_vcp.clone()).await;

    let jev_reqs: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let jev_reqs_c = jev_reqs.clone();
    let jev_app = Router::new().route(
        "/v1beta/decisions",
        post(move |Json(body): Json<Value>| {
            let log = jev_reqs_c.clone();
            async move {
                log.lock().unwrap().push(body.clone());
                let questions = &body["questions"];
                if questions.get("worth_group_comment").is_some() {
                    return Json(json!({
                        "answers": {
                            "is_low_effort_sticker": { "probabilities": { "yes": 0.05, "no": 0.95 } },
                            "worth_group_comment": { "probabilities": { "yes": 0.20, "no": 0.80 } },
                            "needs_fact_check": { "probabilities": { "yes": 0.05, "no": 0.95 } },
                            "polarizing_value_risk": { "probabilities": { "yes": 0.01, "no": 0.99 } },
                            "has_hidden_meme": { "probabilities": { "yes": 0.05, "no": 0.95 } }
                        }
                    }));
                }
                let latest_line = body["input"]
                    .as_str()
                    .and_then(|s| s.lines().last())
                    .unwrap_or("");
                let refers_img_yes = if latest_line.contains("这三个都是谁") {
                    0.92
                } else {
                    0.04
                };
                Json(json!({
                    "answers": {
                        "needs_fact_check": { "probabilities": { "yes": 0.10, "no": 0.90 } },
                        "use_flagship_max": { "probabilities": { "yes": 0.15, "no": 0.85 } },
                        "wants_voice_reply": { "probabilities": { "yes": 0.02, "no": 0.98 } },
                        "polarizing_value_risk": { "probabilities": { "yes": 0.01, "no": 0.99 } },
                        "has_hidden_meme": { "probabilities": { "yes": 0.05, "no": 0.95 } },
                        "refers_to_recent_image": {
                            "probabilities": { "yes": refers_img_yes, "no": 1.0 - refers_img_yes }
                        }
                    }
                }))
            }
        }),
    );
    let jev_addr = spawn_http_router(jev_app).await;

    let mut cfg = make_test_config(&tmp, priv_url, grp_url);
    cfg.vcp_private_agent = "qwen4-max".to_string();
    cfg.vcp_group_agent = "qwen4-max".to_string();
    cfg.vcp_group_casual_agent = "qwen4-max".to_string();
    cfg.jev_google_endpoint = format!("http://{jev_addr}/v1beta/decisions");
    cfg.enable_image = true;
    cfg.enable_long_term_memory = false;
    cfg.group_debounce_ms = 0;
    cfg.user_cooldown_seconds = 0;
    cfg.random_reply_rate = 1.0;

    let store = Store::open(&cfg.data_dir, cfg.timezone_offset_hours).unwrap();
    let fake_now = Arc::new(AtomicI64::new(1_766_800_000));
    let clock = fake_now.clone();
    let svc = BridgeService::new(cfg.clone(), store)
        .unwrap()
        .with_test_hooks(
            Arc::new(move || clock.load(Ordering::SeqCst)),
            Arc::new(|_| Some(0.01)),
            Duration::from_secs(2),
        );

    let addr = spawn_bridge(svc).await;
    let mut ws = connect_test_ws(addr, &cfg.onebot_token, 10001).await;

    // 1) 群友发出正经图片，晒图门禁判不接话 -> 图片留在群缓存中
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v465_photo_1", "user_id": 88888, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "阿明" },
        "message": [{ "type": "image", "data": { "file": "three_maids.png", "url": pic_url, "sub_type": 0 } }]
    }));
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(grp_vcp.call_count(), 0, "晒图门禁未放行时不应唤醒主脑");

    // 2) 45 秒后（超 25s 隐式窗）@小星 问“你认识这三个都是谁吗”（刻意不含任何视觉词表词）
    fake_now.fetch_add(45, Ordering::SeqCst);
    grp_vcp.enqueue_reply("深寻鲸、智谱和 Kimi 呀");
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v465_ask_img", "user_id": 88888, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "阿明" },
        "message": [
            { "type": "at", "data": { "qq": "10001" } },
            { "type": "text", "data": { "text": " 你认识这三个都是谁吗" } }
        ]
    }));
    let out1 = ws.recv_outbound().await;
    assert!(out1.to_string().contains("深寻鲸"));

    let reqs = grp_vcp.all_requests();
    assert_eq!(reqs.len(), 1);
    let user_content_1 = reqs[0]["messages"][1]["content"].to_string();
    assert!(
        user_content_1.contains("image_url") && user_content_1.contains("2073600"),
        "Jev 判 refers_to_recent_image=yes 后必须自动补捞历史原图并附带 max_pixels=2073600: {user_content_1}"
    );
    {
        let jreqs = jev_reqs.lock().unwrap();
        let intent_req = jreqs
            .iter()
            .find(|r| r["questions"].get("refers_to_recent_image").is_some())
            .expect("有近期候选图片时，Jev 意图路由必须附带 refers_to_recent_image 问题");
        assert!(
            intent_req["input"].to_string().contains("[未查看的历史图片]"),
            "Jev 意图路由上下文应包含前文 [未查看的历史图片] 记录以便语义判断: {}",
            intent_req["input"]
        );
    }

    // 3) 再过 10 秒聊无关日常“晚上吃点啥好呢” -> Jev 判 refers_to_recent_image=no -> 绝不误附带旧图
    fake_now.fetch_add(10, Ordering::SeqCst);
    grp_vcp.enqueue_reply("吃碗热乎牛肉面呗");
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v465_unrelated", "user_id": 88888, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "阿明" },
        "message": [
            { "type": "at", "data": { "qq": "10001" } },
            { "type": "text", "data": { "text": " 晚上吃点啥好呢" } }
        ]
    }));
    let _out2 = ws.recv_outbound().await;
    let reqs2 = grp_vcp.all_requests();
    assert_eq!(reqs2.len(), 2);
    assert!(
        reqs2[1]["messages"][1]["content"].is_string()
            && !reqs2[1]["messages"][1]["content"]
                .to_string()
                .contains("image_url"),
        "Jev 判 refers_to_recent_image=no 时绝不能把旧图塞进无关聊天请求: {}",
        reqs2[1]["messages"][1]["content"]
    );
}

/// 8. v4.6.6 去打地鼠与断语气词惯性回归：
///    1) 启用 Jev 时，“帮我翻译一下 hello”命中旧视觉词表中的“翻译”，但 Jev 判 refers_to_recent_image=no -> 绝不抢跑误附带旧图；
///    2) 群友无 `@` 直呼同行 Bot（如“BotB整一个”），Jev 读空气自动携带动态解析的同行 Bot 名单（BotB），无需 31 动词死表；
///    3) `bot_self_memory_max = 0`（新默认）时，Layer 1 绝不注入【你此前在本群说过的话】原句以免自我示范固化旧口癖，但 Jev 读空气仍保留近 3 条防复读。
#[tokio::test]
async fn test_v466_no_whack_a_mole_visual_race_peer_names_and_zero_self_quote_inertia() {
    let tmp = TempDir::new().unwrap();
    let pic_url = spawn_mock_png_server("/unrelated_prev.png").await;
    let priv_vcp = MockVcpState::new("ok");
    let grp_vcp = MockVcpState::new("ok");
    let priv_url = spawn_mock_vcp(priv_vcp.clone()).await;
    let grp_url = spawn_mock_vcp(grp_vcp.clone()).await;

    let jev_reqs: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let jev_reqs_c = jev_reqs.clone();
    let jev_app = Router::new().route(
        "/v1beta/decisions",
        post(move |Json(body): Json<Value>| {
            let log = jev_reqs_c.clone();
            async move {
                log.lock().unwrap().push(body.clone());
                let questions = &body["questions"];
                if questions.get("worth_group_comment").is_some() {
                    return Json(json!({
                        "answers": {
                            "is_low_effort_sticker": { "probabilities": { "yes": 0.05, "no": 0.95 } },
                            "worth_group_comment": { "probabilities": { "yes": 0.15, "no": 0.85 } },
                            "needs_fact_check": { "probabilities": { "yes": 0.05, "no": 0.95 } },
                            "polarizing_value_risk": { "probabilities": { "yes": 0.01, "no": 0.99 } },
                            "has_hidden_meme": { "probabilities": { "yes": 0.05, "no": 0.95 } }
                        }
                    }));
                }
                if questions.get("talking_to_bot").is_some() {
                    return Json(json!({
                        "answers": {
                            "talking_to_bot": { "probabilities": { "yes": 0.03, "no": 0.97 } },
                            "private_peer_chat": { "probabilities": { "yes": 0.05, "no": 0.95 } },
                            "closing_ack": { "probabilities": { "yes": 0.05, "no": 0.95 } },
                            "open_hook": { "probabilities": { "yes": 0.08, "no": 0.92 } },
                            "polarizing_value_risk": { "probabilities": { "yes": 0.01, "no": 0.99 } },
                            "has_hidden_meme": { "probabilities": { "yes": 0.02, "no": 0.98 } }
                        }
                    }));
                }
                Json(json!({
                    "answers": {
                        "needs_fact_check": { "probabilities": { "yes": 0.05, "no": 0.95 } },
                        "use_flagship_max": { "probabilities": { "yes": 0.10, "no": 0.90 } },
                        "wants_voice_reply": { "probabilities": { "yes": 0.01, "no": 0.99 } },
                        "polarizing_value_risk": { "probabilities": { "yes": 0.01, "no": 0.99 } },
                        "has_hidden_meme": { "probabilities": { "yes": 0.02, "no": 0.98 } },
                        "refers_to_recent_image": { "probabilities": { "yes": 0.03, "no": 0.97 } }
                    }
                }))
            }
        }),
    );
    let jev_addr = spawn_http_router(jev_app).await;

    let mut cfg = make_test_config(&tmp, priv_url, grp_url);
    cfg.vcp_private_agent = "qwen4-max".to_string();
    cfg.vcp_group_agent = "qwen4-max".to_string();
    cfg.vcp_group_casual_agent = "qwen4-max".to_string();
    cfg.jev_google_endpoint = format!("http://{jev_addr}/v1beta/decisions");
    cfg.peer_bot_qq = HashSet::from(["77778".to_string()]);
    cfg.bot_self_memory_min = 0;
    cfg.bot_self_memory_max = 0;
    cfg.enable_image = true;
    cfg.enable_long_term_memory = true;
    cfg.group_debounce_ms = 0;
    cfg.user_cooldown_seconds = 0;
    cfg.random_reply_rate = 1.0;

    let store = Store::open(&cfg.data_dir, cfg.timezone_offset_hours).unwrap();
    let fake_now = Arc::new(AtomicI64::new(1_766_900_000));
    let t0 = fake_now.load(Ordering::SeqCst);
    // 预置一条热窗之外的旧口癖自身发言（满嘴“嘛/呀”），验证 bot_self_memory_max=0 绝不把它灌进 Layer 1
    store
        .append_group_recent_message(
            "70001",
            "old_bot_tic_1",
            &cfg.bot_qq,
            "我自己",
            t0 - 3600,
            "旧口癖测试句子呀嘛呢",
            true,
            200,
        )
        .unwrap();

    let clock = fake_now.clone();
    let svc = BridgeService::new(cfg.clone(), store)
        .unwrap()
        .with_test_hooks(
            Arc::new(move || clock.load(Ordering::SeqCst)),
            Arc::new(|_| Some(0.01)),
            Duration::from_secs(2),
        );

    let addr = spawn_bridge(svc).await;
    let mut ws = connect_test_ws(addr, &cfg.onebot_token, 10001).await;

    // 1) 同行 Bot（BotB）在群里发过言（建立 QQ -> 昵称映射），随后群友无 @ 喊“BotB整一个”
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v466_peer_hi", "user_id": 77778, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "BotB" },
        "message": "BotB 上线摸鱼了"
    }));
    tokio::time::sleep(Duration::from_millis(80)).await;
    fake_now.fetch_add(10, Ordering::SeqCst);
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v466_call_peer", "user_id": 88888, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "阿明" },
        "message": "BotB整一个"
    }));
    tokio::time::sleep(Duration::from_millis(260)).await;
    assert_eq!(grp_vcp.call_count(), 0, "Jev 读空气知晓BotB为同行 AI 后应静音不抢答");
    {
        let jreqs = jev_reqs.lock().unwrap();
        let air_req = jreqs
            .iter()
            .find(|r| r["questions"].get("talking_to_bot").is_some() && r["input"].to_string().contains("BotB整一个"))
            .expect("无 @ 喊同行 Bot 应进入 Jev 读空气语义裁决");
        assert!(
            air_req["questions"]["talking_to_bot"]["instructions"]
                .as_str()
                .unwrap_or("")
                .contains("BotB")
                && air_req["questions"]["open_hook"]["instructions"]
                    .as_str()
                    .unwrap_or("")
                    .contains("BotB"),
            "Jev 读空气必须携带动态解析的同行 Bot 名单: {}",
            air_req["questions"]
        );
        assert!(
            air_req["input"].to_string().contains("旧口癖测试句子呀嘛呢"),
            "Jev 读空气防复读摘要仍应保留近期 bot_self_messages: {}",
            air_req["input"]
        );
    }

    // 2) 群友发图后 10 秒，@小星 说“帮我翻译一下 hello”（含旧 31 词表里的“翻译”）-> Jev 判 refers_to_recent_image=no -> 绝不抢跑误附带旧图，且 Layer 1 不含旧口癖原句！
    fake_now.fetch_add(15, Ordering::SeqCst);
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v466_img", "user_id": 88888, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "阿明" },
        "message": [{ "type": "image", "data": { "file": "random.png", "url": pic_url, "sub_type": 0 } }]
    }));
    tokio::time::sleep(Duration::from_millis(200)).await;
    fake_now.fetch_add(10, Ordering::SeqCst);
    grp_vcp.enqueue_reply("就是你好的意思");
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v466_translate", "user_id": 88888, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "阿明" },
        "message": [
            { "type": "at", "data": { "qq": "10001" } },
            { "type": "text", "data": { "text": " 帮我翻译一下 hello" } }
        ]
    }));
    let _out = ws.recv_outbound().await;
    let reqs = grp_vcp.all_requests();
    assert_eq!(reqs.len(), 1);
    assert!(
        reqs[0]["messages"][1]["content"].is_string()
            && !reqs[0]["messages"][1]["content"]
                .to_string()
                .contains("image_url"),
        "启用 Jev 时，旧词表里的“翻译”绝不能抢跑误带旧图: {}",
        reqs[0]["messages"][1]["content"]
    );
    let sys_prompt = reqs[0]["messages"][0]["content"].as_str().unwrap_or("");
    let layer1_part = sys_prompt.split("【近期群聊上下文").next().unwrap_or("");
    assert!(
        !layer1_part.contains("你此前在本群说过的话") && !layer1_part.contains("旧口癖测试句子呀嘛呢"),
        "bot_self_memory_max=0 时 Layer 1 严禁灌入旧口癖自言自语原句: {layer1_part}"
    );
}

/// 9. v4.6.7 1h 显式滚动缓存 + Layer 1a/1b 解耦（热窗裁切折叠胶囊绝不打碎 1h 缓存）+ 百炼 qwen4-max 真实北京单价校准：
///    1) `CacheMode::Explicit1h` 下群聊 system 拆为 3 段：Part 0 (Layer 0) 与 Part 1 (Layer 1a 档案/群梗) 均挂 `ttl: "1h"`，
///       而随热窗变动的阶段记忆胶囊（Layer 1b）与热窗（Layer 2）置于 Part 2 且绝不挂 `cache_control`；
///    2) 私聊 `Explicit1h` 仅在 system Part 0 挂 `ttl: "1h"`，滚动的 `private_history` 不挂 1h 写费断点；
///    3) `/stats` 按 qwen4-max 真实单价（¥10/¥0.5/¥12.5/¥20/¥30）准确核算 1h 缓存写入与命中费用。
#[tokio::test]
async fn test_v467_explicit_1h_cache_layer1a_1b_split_and_calibrated_cost() {
    let tmp = TempDir::new().unwrap();
    let priv_vcp = MockVcpState::new("私聊收到");
    let grp_vcp = MockVcpState::new("群聊收到");
    let priv_url = spawn_mock_vcp(priv_vcp.clone()).await;
    let grp_url = spawn_mock_vcp(grp_vcp.clone()).await;

    let mut cfg = make_test_config(&tmp, priv_url, grp_url);
    cfg.owner_qq = "10056001".to_string();
    cfg.vcp_private_agent = "qwen4-max".to_string();
    cfg.vcp_group_agent = "qwen4-max".to_string();
    cfg.vcp_group_casual_agent = "qwen4-max".to_string();
    cfg.cache_mode = CacheMode::Explicit1h;
    cfg.enable_long_term_memory = true;
    cfg.memory_distill_batch_size = 999;
    cfg.user_cooldown_seconds = 0;
    cfg.private_cooldown_seconds = 0;

    let store = Store::open(&cfg.data_dir, cfg.timezone_offset_hours).unwrap();
    let fake_now = Arc::new(AtomicI64::new(1_772_000_000));
    let t0 = fake_now.load(Ordering::SeqCst);
    store
        .upsert_memory_profile("group_70001", "20001", "阿伟", "伟哥", "显卡发烧友", t0)
        .unwrap();
    store
        .append_memory_episode(
            "group_70001",
            t0 - 1800,
            t0 - 1200,
            0,
            "大家聊了显卡显存与散热对比",
            "显卡,散热",
            t0 - 1200,
        )
        .unwrap();
    store
        .upsert_memory_profile("private_10056001", "10056001", "阿明", "阿远", "主人", t0)
        .unwrap();
    store
        .append_memory_episode(
            "private_10056001",
            t0 - 1800,
            t0 - 1200,
            0,
            "私聊讨论了服务器账单优化",
            "账单,优化",
            t0 - 1200,
        )
        .unwrap();

    // 预写入一笔精确的用量账本：1M 未命中(¥10) + 1M 命中(¥0.5) + 100K 1h写(¥2.0) + 100K 输出(¥3.0) = ¥15.50
    store
        .record_model_segments_for_scope(
            "group:70001:msg:seed_cost",
            Some("group_70001"),
            &["ok".to_string()],
            &VcpUsage {
                input_tokens: 2_100_000,
                output_tokens: 100_000,
                cache_hit_tokens: 1_000_000,
                cache_miss_tokens: 1_100_000,
                cache_write_tokens: 100_000,
                cache_write_1h_tokens: 100_000,
                relay_input_tokens: 0,
                relay_output_tokens: 0,
                relay_cache_hit_tokens: 0,
            },
            false,
            t0,
        )
        .unwrap();

    let clock = fake_now.clone();
    let svc = BridgeService::new(cfg.clone(), store)
        .unwrap()
        .with_test_hooks(
            Arc::new(move || clock.load(Ordering::SeqCst)),
            Arc::new(|_| Some(0.99)),
            Duration::from_secs(2),
        );
    let addr = spawn_bridge(svc).await;
    let mut ws = connect_test_ws(addr, &cfg.onebot_token, 10001).await;

    // 1) 群聊 Explicit1h：Part 0 (Layer 0) 与 Part 1 (Layer 1a 档案) 挂 ttl="1h"，胶囊放在 Part 2 无 cache_control
    grp_vcp.enqueue_reply("显卡散热我熟");
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v467_g1", "user_id": 20001, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "阿伟" },
        "message": [
            { "type": "at", "data": { "qq": "10001" } },
            { "type": "text", "data": { "text": " 聊聊机箱风道" } }
        ]
    }));
    let _ = ws.recv_outbound().await;

    let g_req = grp_vcp.last_request().unwrap();
    let g_sys = g_req["messages"][0]["content"].as_array().unwrap();
    assert_eq!(g_sys.len(), 3, "Explicit1h 群聊 system 应分为 3 段: {g_sys:?}");
    assert_eq!(g_sys[0]["cache_control"]["type"], "ephemeral");
    assert_eq!(g_sys[0]["cache_control"]["ttl"], "1h");
    assert_eq!(g_sys[1]["cache_control"]["type"], "ephemeral");
    assert_eq!(g_sys[1]["cache_control"]["ttl"], "1h");
    assert!(
        g_sys[1]["text"].as_str().unwrap_or("").contains("显卡发烧友")
            && !g_sys[1]["text"].as_str().unwrap_or("").contains("阶段记忆胶囊"),
        "Layer 1a 1h 断点内只能含稳定档案/群梗，绝不能混入易变的阶段胶囊: {}",
        g_sys[1]
    );
    assert!(
        g_sys[2].get("cache_control").is_none()
            && g_sys[2]["text"].as_str().unwrap_or("").contains("大家聊了显卡显存与散热对比"),
        "阶段记忆胶囊(Layer 1b)应置于普通文本段，不付 2x 重写费且不打碎 1h 缓存: {}",
        g_sys[2]
    );

    // 2) 私聊 Explicit1h 两轮：仅 system Part 0 挂 1h 断点，private_history 不挂 1h 写费断点
    for round in 1..=2 {
        fake_now.fetch_add(10, Ordering::SeqCst);
        priv_vcp.enqueue_reply(&format!("私聊第{round}句回你"));
        ws.send_event(json!({
            "post_type": "message", "message_type": "private",
            "message_id": format!("v467_p{round}"), "user_id": 10056001,
            "time": fake_now.load(Ordering::SeqCst),
            "sender": { "nickname": "阿明" },
            "message": format!("私聊聊聊优化第{round}句")
        }));
        let _ = ws.recv_outbound().await;
    }
    let p_req = priv_vcp.last_request().unwrap();
    let p_msgs = p_req["messages"].as_array().unwrap();
    let p_sys = p_msgs[0]["content"].as_array().unwrap();
    assert_eq!(p_sys[0]["cache_control"]["ttl"], "1h");
    assert!(
        p_sys[1].get("cache_control").is_none()
            && p_sys[1]["text"].as_str().unwrap_or("").contains("私聊讨论了服务器账单优化"),
        "私聊阶段胶囊应置于 1h 断点之后: {p_sys:?}"
    );
    let last_hist = &p_msgs[p_msgs.len() - 2];
    assert!(
        last_hist["content"].is_string(),
        "Explicit1h 模式下滚动的私聊历史绝不能挂 1h 断点白交 2x 写费: {last_hist}"
    );

    // 3) 主人私聊 /stats -> 校验真实 qwen4-max 北京单价估算（包含 15.50 基础账单）
    fake_now.fetch_add(10, Ordering::SeqCst);
    ws.send_event(json!({
        "post_type": "message", "message_type": "private",
        "message_id": "v467_stats", "user_id": 10056001,
        "time": fake_now.load(Ordering::SeqCst),
        "sender": { "nickname": "阿明" },
        "message": "/stats"
    }));
    let stats_out = ws.recv_outbound().await;
    let stats_txt = stats_out["params"]["message"][0]["data"]["text"]
        .as_str()
        .unwrap_or("");
    assert!(
        stats_txt.contains("¥15.5"),
        "/stats 必须按 qwen4-max 真实北京单价(¥10/¥0.5/¥20/¥30)准确核算账单: {stats_txt}"
    );
}

/// 10. v4.6.8 冷群 `MENTION_ONLY_GROUP_IDS`（禁自动冒泡/跟进/随机晒图 + 跳过冷群 Layer 1a 1h 写费，仅白嫖共享 Layer 0）：
///     1) 冷群普通闲聊与随手晒图零 Jev 调用、零主脑调用，但照常入缓冲保留上下文；
///     2) 冷群 `@小星` 立即带全量前文上下文回复，且 `Explicit1h` 下仅 Layer 0 挂 `ttl="1h"`，Layer 1a 放普通段免交 2x 写费；
///     3) `@` 回复后的跟进窗内，非 `@` 非引用消息依然静默不自动插嘴。
#[tokio::test]
async fn test_v468_mention_only_cold_group_blocks_ambient_and_skips_layer1a_1h_write() {
    let tmp = TempDir::new().unwrap();
    let pic_url = spawn_mock_png_server("/cold_group_pic.png").await;
    let priv_vcp = MockVcpState::new("私聊回复");
    let grp_vcp = MockVcpState::new("冷群回复");
    let priv_url = spawn_mock_vcp(priv_vcp).await;
    let grp_url = spawn_mock_vcp(grp_vcp.clone()).await;

    let jev_calls = Arc::new(AtomicUsize::new(0));
    let jev_calls_c = jev_calls.clone();
    let jev_app = Router::new().route(
        "/v1beta/decisions",
        post(move |Json(_body): Json<Value>| {
            let cnt = jev_calls_c.clone();
            async move {
                cnt.fetch_add(1, Ordering::SeqCst);
                Json(json!({
                    "answers": {
                        "needs_fact_check": { "probabilities": { "yes": 0.05, "no": 0.95 } },
                        "use_flagship_max": { "probabilities": { "yes": 0.10, "no": 0.90 } },
                        "wants_voice_reply": { "probabilities": { "yes": 0.01, "no": 0.99 } },
                        "polarizing_value_risk": { "probabilities": { "yes": 0.01, "no": 0.99 } },
                        "has_hidden_meme": { "probabilities": { "yes": 0.02, "no": 0.98 } }
                    }
                }))
            }
        }),
    );
    let jev_addr = spawn_http_router(jev_app).await;

    let mut cfg = make_test_config(&tmp, priv_url, grp_url);
    cfg.allowed_group_ids = HashSet::from(["70001".to_string(), "70002".to_string()]);
    cfg.mention_only_group_ids = HashSet::from(["70002".to_string()]);
    cfg.vcp_group_agent = "qwen4-max".to_string();
    cfg.vcp_group_casual_agent = "qwen4-max".to_string();
    cfg.jev_google_endpoint = format!("http://{jev_addr}/v1beta/decisions");
    cfg.cache_mode = CacheMode::Explicit1h;
    cfg.enable_image = true;
    cfg.enable_long_term_memory = true;
    cfg.memory_distill_batch_size = 999;
    cfg.group_debounce_ms = 0;
    cfg.user_cooldown_seconds = 0;
    cfg.random_reply_rate = 1.0;

    let store = Store::open(&cfg.data_dir, cfg.timezone_offset_hours).unwrap();
    let fake_now = Arc::new(AtomicI64::new(1_772_100_000));
    let t0 = fake_now.load(Ordering::SeqCst);
    store
        .upsert_memory_profile("group_70002", "20001", "方哥", "老方", "爱喝椰子水", t0)
        .unwrap();

    let clock = fake_now.clone();
    let svc = BridgeService::new(cfg.clone(), store.clone())
        .unwrap()
        .with_test_hooks(
            Arc::new(move || clock.load(Ordering::SeqCst)),
            Arc::new(|_| Some(0.01)),
            Duration::from_secs(2),
        );
    let addr = spawn_bridge(svc).await;
    let mut ws = connect_test_ws(addr, &cfg.onebot_token, 10001).await;

    // 1) 冷群发普通闲聊 + 随手晒图 -> 零 Jev 调用、零主脑调用，记为 mention_only_group_skip
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70002,
        "message_id": "v468_cold_chat", "user_id": 20001, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "方哥" },
        "message": "今晚椰子水买一送一好爽啊"
    }));
    fake_now.fetch_add(5, Ordering::SeqCst);
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70002,
        "message_id": "v468_cold_pic", "user_id": 20001, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "方哥" },
        "message": [{ "type": "image", "data": { "file": "coco.png", "url": pic_url, "sub_type": 0 } }]
    }));
    tokio::time::sleep(Duration::from_millis(220)).await;
    assert_eq!(grp_vcp.call_count(), 0, "冷群非 @ 闲聊与晒图绝不能唤醒主脑");
    assert_eq!(jev_calls.load(Ordering::SeqCst), 0, "冷群非 @ 消息连 Jev 读空气都不应白跑");
    assert_eq!(
        store.get_ledger_state("group:70002:msg:v468_cold_chat").unwrap(),
        Some(("filtered".to_string(), Some("mention_only_group_skip".to_string())))
    );

    // 2) 冷群 @小星 -> 携带前文椰子水上下文正常回复，且 Explicit1h 仅 Layer 0 挂 1h，Layer 1a 放普通段免 2x 写费
    fake_now.fetch_add(10, Ordering::SeqCst);
    grp_vcp.enqueue_reply("椰子水买一送一确实香");
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70002,
        "message_id": "v468_cold_at", "user_id": 20001, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "方哥" },
        "message": [
            { "type": "at", "data": { "qq": "10001" } },
            { "type": "text", "data": { "text": " 你觉得划算吗" } }
        ]
    }));
    let out = ws.recv_outbound().await;
    assert!(out.to_string().contains("椰子水"));

    let req = grp_vcp.last_request().unwrap();
    let sys = req["messages"][0]["content"].as_array().unwrap();
    assert_eq!(sys.len(), 2, "冷群 Explicit1h 应只分 2 段(共享 Layer 0 1h + 其余普通段): {sys:?}");
    assert_eq!(sys[0]["cache_control"]["ttl"], "1h");
    assert!(
        sys[1].get("cache_control").is_none()
            && sys[1]["text"].as_str().unwrap_or("").contains("爱喝椰子水")
            && sys[1]["text"].as_str().unwrap_or("").contains("今晚椰子水买一送一好爽啊"),
        "冷群 Layer 1a 档案与近期上下文应合并在普通段(0 写入加价)，且保留被忽略前文: {sys:?}"
    );

    // 3) @ 回复后 5 秒内再发普通跟进句（不 @ 不引用）-> 依然静默不自动跟进插嘴
    fake_now.fetch_add(5, Ordering::SeqCst);
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70002,
        "message_id": "v468_cold_followup", "user_id": 20001, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "方哥" },
        "message": "那我再囤两箱去"
    }));
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(grp_vcp.call_count(), 1, "冷群回复后非 @ 跟进句也应保持安静");
}

/// 11. v4.7.0 混合 `1h+5m` 四断点显式缓存 + Layer 1a/1b 刷新解耦 + 工具轮 BP4(5m) + 65/80 软硬双闸门 + 混合写费精准核算：
#[tokio::test]
async fn test_v470_hybrid_1h_5m_4bp_tool_cache_layer1_decouple_and_soft_stop() {
    let tmp = TempDir::new().unwrap();
    let captured_reqs: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let req_sink = captured_reqs.clone();
    let call_idx = Arc::new(AtomicUsize::new(0));
    let idx_clone = call_idx.clone();

    let grp_router = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(body): Json<Value>| {
            let sink = req_sink.clone();
            let cidx = idx_clone.clone();
            async move {
                sink.lock().unwrap().push(body);
                let n = cidx.fetch_add(1, Ordering::SeqCst);
                if n == 2 {
                    // 第 3 次请求（Call 3 Round 0）返回一个 web_search 工具调用，驱动 Round 1 挂 BP4(5m)
                    Json(json!({
                        "id": "mock-v470-tool",
                        "choices": [{
                            "index": 0,
                            "message": {
                                "role": "assistant",
                                "content": "",
                                "tool_calls": [{
                                    "id": "call_ws_1",
                                    "type": "function",
                                    "function": {
                                        "name": "web_search",
                                        "arguments": "{\"query\":\"唐糖 什么梗\"}"
                                    }
                                }]
                            },
                            "finish_reason": "tool_calls"
                        }],
                        "usage": {
                            "prompt_tokens": 5000,
                            "completion_tokens": 40,
                            "prompt_tokens_details": {
                                "cached_tokens": 4000,
                                "cache_creation_input_tokens": 0
                            }
                        }
                    }))
                } else {
                    Json(json!({
                        "id": format!("mock-v470-{n}"),
                        "choices": [{
                            "index": 0,
                            "message": { "role": "assistant", "content": format!("收到第{n}轮") },
                            "finish_reason": "stop"
                        }],
                        "usage": {
                            "prompt_tokens": 5000,
                            "completion_tokens": 30,
                            "prompt_tokens_details": {
                                "cached_tokens": if n == 0 { 0 } else { 4000 },
                                "cache_creation_input_tokens": 0
                            }
                        }
                    }))
                }
            }
        }),
    );
    let grp_addr = spawn_http_router(grp_router).await;
    let grp_url = format!("http://{grp_addr}/v1");

    let priv_vcp = MockVcpState::new("私聊收到");
    let priv_url = spawn_mock_vcp(priv_vcp.clone()).await;

    let serper_router = Router::new().route(
        "/search",
        post(|| async {
            Json(json!({
                "organic": [{ "title": "唐糖梗", "link": "https://example.com/tang", "snippet": "测试词条" }]
            }))
        }),
    );
    let serper_addr = spawn_http_router(serper_router).await;

    let mut cfg = make_test_config(&tmp, priv_url, grp_url);
    cfg.owner_qq = "10056001".to_string();
    cfg.vcp_private_agent = "qwen4-max".to_string();
    cfg.vcp_group_agent = "qwen4-max".to_string();
    cfg.vcp_group_casual_agent = "qwen4-max".to_string();
    cfg.cache_mode = CacheMode::Explicit1h;
    cfg.enable_long_term_memory = true;
    cfg.enable_web_search = true;
    cfg.serper_api_key = "test-serper".to_string();
    cfg.serper_endpoint = format!("http://{serper_addr}/search");
    cfg.enable_web_fetch = false;
    cfg.group_window_min = 6;
    cfg.group_window_max = 12;
    cfg.group_context_messages = 12;
    cfg.group_daily_limit = 20;
    cfg.model_call_daily_limit = 30;
    cfg.user_cooldown_seconds = 0;
    cfg.memory_distill_batch_size = 999;

    let store = Store::open(&cfg.data_dir, cfg.timezone_offset_hours).unwrap();
    let fake_now = Arc::new(AtomicI64::new(1_773_000_000));
    let t0 = fake_now.load(Ordering::SeqCst);
    store
        .upsert_memory_profile("group_70001", "20001", "阿伟", "伟哥", "初代显卡老哥", t0)
        .unwrap();
    store
        .append_memory_episode(
            "group_70001", t0 - 3600, t0 - 3000, 0, "旧胶囊：讨论了散热器", "散热器", t0 - 3000,
        )
        .unwrap();
    // 预灌 7 条群历史（>= group_window_min=6），且写一笔纯 5m 写费(cache_write_1h=0)用于验证 /stats 核算
    for i in 1..=7 {
        let _ = store.append_group_recent_message(
            "70001", &format!("seed_m{i}"), "20002", "老王", t0 - 600 + i * 10, &format!("预灌群消息第{i}条"), false, 100,
        );
    }
    // 1M 命中(¥0.5) + 100K 纯5m写(¥1.25) + 0 1h写 + 0 未命中 + 0 输出 = ¥1.75（绝不能误算成 ¥2.50！）
    store
        .record_model_segments_for_scope(
            "group:70001:msg:seed_5m_cost",
            Some("group_70001"),
            &["ok".to_string()],
            &VcpUsage {
                input_tokens: 1_100_000,
                output_tokens: 0,
                cache_hit_tokens: 1_000_000,
                cache_miss_tokens: 100_000,
                cache_write_tokens: 100_000,
                cache_write_1h_tokens: 0,
                relay_input_tokens: 0,
                relay_output_tokens: 0,
                relay_cache_hit_tokens: 0,
            },
            false,
            t0,
        )
        .unwrap();

    let clock = fake_now.clone();
    let svc = BridgeService::new(cfg.clone(), store.clone())
        .unwrap()
        .with_test_hooks(
            Arc::new(move || clock.load(Ordering::SeqCst)),
            Arc::new(|_| Some(0.99)),
            Duration::from_secs(2),
        );
    let svc_handle = svc.clone();
    let addr = spawn_bridge(svc).await;
    let mut ws = connect_test_ws(addr, &cfg.onebot_token, 10001).await;

    // A) Call 1（冷启动）：必须发纯 2 断点 1h（3 段 system），确保 1h 缓存正确钉住不被降级为 5m
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v470_c1", "user_id": 20001, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "阿伟" },
        "message": [
            { "type": "at", "data": { "qq": "10001" } },
            { "type": "text", "data": { "text": " 第一轮冷启动" } }
        ]
    }));
    let _ = ws.recv_outbound().await;

    // B) 模拟「后台提炼改了档案（非强制）+ 热窗折叠新落盘一条胶囊（仅标脏 1b）」
    fake_now.fetch_add(30, Ordering::SeqCst);
    store
        .upsert_memory_profile("group_70001", "20009", "新群友", "萌新", "刚提炼的新档案绝不能中途击穿1a", t0 + 20)
        .unwrap();
    svc_handle.mark_static_memory_dirty("group_70001", false);
    store
        .append_memory_episode(
            "group_70001", t0 - 2000, t0 - 100, 0, "新胶囊：刚折叠的机箱测评", "机箱", t0 + 25,
        )
        .unwrap();
    svc_handle.mark_episodes_dirty("group_70001");

    // Call 2（1h 温热期内）：必须变为 4 段 system（BP1=1h, BP2=1h 未变动, BP3=5m 含新胶囊+前5行冻结前缀, Part3 无 cache_control）
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v470_c2", "user_id": 20001, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "阿伟" },
        "message": [
            { "type": "at", "data": { "qq": "10001" } },
            { "type": "text", "data": { "text": " 第二轮温热期命中BP3" } }
        ]
    }));
    let _ = ws.recv_outbound().await;

    // C) Call 3（多轮工具调用）：Round 0 触发 lookup_meme -> Round 1 的 tool 结果必须挂 BP4(5m) 且总断点数 <= 4
    fake_now.fetch_add(15, Ordering::SeqCst);
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v470_c3", "user_id": 20001, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "阿伟" },
        "message": [
            { "type": "at", "data": { "qq": "10001" } },
            { "type": "text", "data": { "text": " 唐糖是什么梗" } }
        ]
    }));
    let _ = ws.recv_outbound().await;

    let reqs = captured_reqs.lock().unwrap().clone();
    assert_eq!(reqs.len(), 4, "应捕获 4 次模型请求(C1 + C2 + C3_R0 + C3_R1): {}", reqs.len());

    // 校验 Call 1（冷启动纯 1h 钉桩）
    let s1 = reqs[0]["messages"][0]["content"].as_array().unwrap();
    assert_eq!(s1.len(), 3, "Call 1 冷启动必须为纯 1h 3 段: {s1:?}");
    assert_eq!(s1[0]["cache_control"]["ttl"], "1h");
    assert_eq!(s1[1]["cache_control"]["ttl"], "1h");
    assert!(s1[2].get("cache_control").is_none());

    // 校验 Call 2（1h 温热期 + 1a/1b 解耦 + BP3 5m）
    let s2 = reqs[1]["messages"][0]["content"].as_array().unwrap();
    assert_eq!(s2.len(), 4, "Call 2 温热期必须展开为 4 段(含 BP3 5m 冻结前缀): {s2:?}");
    assert_eq!(s2[0]["cache_control"]["ttl"], "1h");
    assert_eq!(s2[1]["cache_control"]["ttl"], "1h");
    assert_eq!(
        s2[1]["text"], s1[1]["text"],
        "热窗胶囊折叠与后台非强制提炼绝不能改动 Layer 1a(1h 缓存必须字节不变)"
    );
    assert!(
        !s2[1]["text"].as_str().unwrap_or("").contains("刚提炼的新档案"),
        "Explicit1h 温热期内后台提炼应延后至 1h 到期再刷 1a"
    );
    assert_eq!(s2[2]["cache_control"]["ttl"], "5m");
    let bp3_txt = s2[2]["text"].as_str().unwrap_or("");
    assert!(
        bp3_txt.contains("新胶囊：刚折叠的机箱测评")
            && bp3_txt.contains("预灌群消息第2条")
            && !bp3_txt.contains("预灌群消息第7条"),
        "BP3(5m) 必须立即可见新折叠胶囊并精确截停在冻结前缀(不含活尾巴第7条): {bp3_txt}"
    );
    assert!(s2[3].get("cache_control").is_none(), "Part 3 活尾巴绝不能挂 cache_control");

    // 校验 Call 3 Round 1（工具结果挂 BP4 5m，且全请求总断点严格 == 4）
    let c3_r1_msgs = reqs[3]["messages"].as_array().unwrap();
    let tool_msg = c3_r1_msgs.iter().find(|m| m["role"] == "tool").expect("Round 1 必须包含 tool 消息");
    let tool_parts = tool_msg["content"].as_array().expect("Explicit1h Round 1 末条 tool 结果应转为 Parts 挂 BP4(5m)");
    assert_eq!(tool_parts[0]["cache_control"]["ttl"], "5m");
    let total_bps: usize = c3_r1_msgs
        .iter()
        .filter_map(|m| m["content"].as_array())
        .flatten()
        .filter(|p| p.get("cache_control").is_some())
        .count();
    assert!(total_bps <= 4, "全请求显式缓存断点绝不能超过百炼上限 4 个，当前={total_bps}");

    // D) 校验 /stats 精准按 5m(¥12.5/M) 核算纯 5m 写入（¥1.75，不会误按 1h ¥20/M 算成 ¥2.50）
    fake_now.fetch_add(10, Ordering::SeqCst);
    ws.send_event(json!({
        "post_type": "message", "message_type": "private",
        "message_id": "v470_stats", "user_id": 10056001,
        "time": fake_now.load(Ordering::SeqCst),
        "sender": { "nickname": "阿明" },
        "message": "/stats"
    }));
    let stats_out = ws.recv_outbound().await;
    let stats_txt = stats_out["params"]["message"][0]["data"]["text"].as_str().unwrap_or("");
    assert!(
        stats_txt.contains("¥1.7") || stats_txt.contains("¥1.8"),
        "Explicit1h 下的 5m 写费应按 ¥12.5/M 精准核算（~¥1.75~1.8x），绝不能误按 1h ¥20/M 虚报: {stats_txt}"
    );

    // E) 校验 65/80 软硬双闸门（软闸门仅拦截 GroupRandom 且不扣体力，放行 @ 与 FollowUp；硬上限拦截全部）
    let gate_tmp = TempDir::new().unwrap();
    let gate_store = Store::open(gate_tmp.path(), 8).unwrap();
    let sp = SleepPolicy {
        stamina_max: 10.0,
        stamina_refill_secs: 1440,
        overheat_window_secs: 1800,
        overheat_chime_threshold: 5,
        light_sleep_min_secs: 2700,
        light_sleep_max_secs: 3300,
    };
    for i in 1..=2 {
        let r = gate_store
            .check_and_reserve_dispatch(ReserveRequest {
                dedup_key: &format!("group:70001:msg:gate_m{i}"),
                scene: Scene::Group,
                trigger: TriggerKind::GroupMention,
                target_id: "70001",
                sender_id: "20001",
                now_ts: t0 + i,
                user_cooldown_secs: 0,
                group_random_cooldown_secs: 0,
                group_random_daily_limit: 50,
                sleep_policy: Some(sp),
                private_daily_limit: 20,
                group_daily_limit: 4,
                group_random_soft_stop_calls: 2,
                global_daily_limit: 20,
            })
            .unwrap();
        assert!(matches!(r, ReserveOutcome::Reserved(_)));
    }
    // 达软闸门 2 次 -> GroupRandom 立即被挡且体力仍保持满格 10.0
    let soft_blk = gate_store
        .check_and_reserve_dispatch(ReserveRequest {
            dedup_key: "group:70001:msg:gate_rand_blocked",
            scene: Scene::Group,
            trigger: TriggerKind::GroupRandom,
            target_id: "70001",
            sender_id: "20002",
            now_ts: t0 + 10,
            user_cooldown_secs: 0,
            group_random_cooldown_secs: 0,
            group_random_daily_limit: 50,
            sleep_policy: Some(sp),
            private_daily_limit: 20,
            group_daily_limit: 4,
            group_random_soft_stop_calls: 2,
            global_daily_limit: 20,
        })
        .unwrap();
    assert_eq!(soft_blk, ReserveOutcome::QuotaBlocked("group_random_soft_stop"));
    assert!(
        (gate_store.get_group_sleep_snapshot("70001", t0 + 10, sp).unwrap().stamina - 10.0).abs() < 0.01,
        "软闸门拦截 GroupRandom 绝不能白扣体力"
    );
    // 软闸门期间 @ 与 FollowUp 照常放行直到触达硬上限 4
    for (idx, trig) in [(3, TriggerKind::GroupMention), (4, TriggerKind::GroupFollowUp)] {
        let ok = gate_store
            .check_and_reserve_dispatch(ReserveRequest {
                dedup_key: &format!("group:70001:msg:gate_ok_{idx}"),
                scene: Scene::Group,
                trigger: trig,
                target_id: "70001",
                sender_id: "20003",
                now_ts: t0 + 20 + idx,
                user_cooldown_secs: 0,
                group_random_cooldown_secs: 0,
                group_random_daily_limit: 50,
                sleep_policy: Some(sp),
                private_daily_limit: 20,
                group_daily_limit: 4,
                group_random_soft_stop_calls: 2,
                global_daily_limit: 20,
            })
            .unwrap();
        assert!(matches!(ok, ReserveOutcome::Reserved(_)));
    }
    // 达硬上限 4 次 -> 连 @ 也被硬上限熔断
    let hard_blk = gate_store
        .check_and_reserve_dispatch(ReserveRequest {
            dedup_key: "group:70001:msg:gate_hard_blocked",
            scene: Scene::Group,
            trigger: TriggerKind::GroupMention,
            target_id: "70001",
            sender_id: "20004",
            now_ts: t0 + 30,
            user_cooldown_secs: 0,
            group_random_cooldown_secs: 0,
            group_random_daily_limit: 50,
            sleep_policy: Some(sp),
            private_daily_limit: 20,
            group_daily_limit: 4,
            group_random_soft_stop_calls: 2,
            global_daily_limit: 20,
        })
        .unwrap();
    assert_eq!(hard_blk, ReserveOutcome::QuotaBlocked("group_daily_limit"));
}

/// 12. v4.7.1 废除 25 词快讯白名单（无引号搜索默认并发 Serper `/news`）+ `/news` 带 `tbs` 空返自动退无 `tbs` 兜底 + 砍掉英文次轮 Tavily 抢跑：
#[tokio::test]
async fn test_v471_universal_serper_news_tbs_fallback_and_no_tavily_hijack() {
    let tmp = TempDir::new().unwrap();
    let news_bodies: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let nb = news_bodies.clone();
    let tavily_hits = Arc::new(AtomicUsize::new(0));
    let th = tavily_hits.clone();

    let serper_app = Router::new()
        .route(
            "/search",
            post(|Json(body): Json<Value>| async move {
                let q = body["q"].as_str().unwrap_or("");
                Json(json!({
                    "organic": [{
                        "title": format!("旧网页结果: {q}"),
                        "link": "https://example.com/old-page",
                        "snippet": "Steam 页面仍显示 2027 年"
                    }]
                }))
            }),
        )
        .route(
            "/news",
            post(move |Json(body): Json<Value>| {
                let nb = nb.clone();
                async move {
                    nb.lock().unwrap().push(body.clone());
                    let q = body["q"].as_str().unwrap_or("");
                    let has_tbs = body.get("tbs").is_some();
                    if q.contains("昭和米国物语") && has_tbs {
                        // 复现中文 Google News 带 qdr:w 返回 0 条的真实怪癖 -> 应触发无 tbs 兜底！
                        Json(json!({ "news": [] }))
                    } else if q.contains("昭和米国物语") {
                        Json(json!({
                            "news": [{
                                "title": "《昭和米国物语》延期至27年10月28日发售",
                                "link": "https://www.gcores.com/articles/v471",
                                "snippet": "铃空游戏正式公布发售日为 2027年10月28日",
                                "date": "9分钟前",
                                "source": "机核GCORES"
                            }]
                        }))
                    } else {
                        Json(json!({
                            "news": [{
                                "title": "Showa American Story delayed to October 28, 2027",
                                "link": "https://www.gematsu.com/2026/11/showa-american-story",
                                "snippet": "NEKCOM announces October 28, 2027 release date.",
                                "date": "42 minutes ago",
                                "source": "Gematsu"
                            }]
                        }))
                    }
                }
            }),
        );
    let serper_addr = spawn_http_router(serper_app).await;

    let tav_app = Router::new().route(
        "/search",
        post(move |Json(_body): Json<Value>| {
            let th = th.clone();
            async move {
                th.fetch_add(1, Ordering::SeqCst);
                Json(json!({ "answer": "stale wiki", "results": [] }))
            }
        }),
    );
    let tav_addr = spawn_http_router(tav_app).await;

    let captured_tool_msgs: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let tm = captured_tool_msgs.clone();
    let step = Arc::new(AtomicUsize::new(0));
    let st = step.clone();
    let grp_app = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(body): Json<Value>| {
            let tm = tm.clone();
            let st = st.clone();
            async move {
                let n = st.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    // Round 0：不含任何快讯白名单词、不传 time_range -> 仍必须并发打 /news 并触发无 tbs 兜底！
                    Json(json!({
                        "choices": [{
                            "message": {
                                "role": "assistant",
                                "content": "",
                                "tool_calls": [{
                                    "id": "call_zh",
                                    "type": "function",
                                    "function": {
                                        "name": "web_search",
                                        "arguments": "{\"query\":\"昭和米国物语 10月28日\"}"
                                    }
                                }]
                            }
                        }]
                    }))
                } else if n == 1 {
                    let last_tool = body["messages"].as_array().unwrap().last().unwrap()["content"]
                        .as_str()
                        .unwrap_or("")
                        .to_string();
                    tm.lock().unwrap().push(last_tool);
                    // Round 1：纯英文次轮查询 -> 绝不能被 Tavily 抢跑，必须直走 Serper /search + /news！
                    Json(json!({
                        "choices": [{
                            "message": {
                                "role": "assistant",
                                "content": "",
                                "tool_calls": [{
                                    "id": "call_en",
                                    "type": "function",
                                    "function": {
                                        "name": "web_search",
                                        "arguments": "{\"query\":\"Showa American Story October 28 2027\",\"time_range\":\"week\"}"
                                    }
                                }]
                            }
                        }]
                    }))
                } else {
                    let last_tool = body["messages"].as_array().unwrap().last().unwrap()["content"]
                        .as_str()
                        .unwrap_or("")
                        .to_string();
                    tm.lock().unwrap().push(last_tool);
                    Json(json!({
                        "choices": [{
                            "message": { "role": "assistant", "content": "查到了，机核和 Gematsu 都发了 2027年10月28日。" }
                        }]
                    }))
                }
            }
        }),
    );
    let grp_addr = spawn_http_router(grp_app).await;
    let priv_url = spawn_mock_vcp(MockVcpState::new("ok")).await;

    let mut cfg = make_test_config(&tmp, priv_url, format!("http://{grp_addr}/v1"));
    cfg.vcp_group_agent = "qwen4-max".to_string();
    cfg.vcp_group_casual_agent = "qwen4-max".to_string();
    cfg.enable_web_search = true;
    cfg.serper_api_key = "serper-k".to_string();
    cfg.serper_endpoint = format!("http://{serper_addr}/search");
    cfg.tavily_api_key = "tav-k".to_string();
    cfg.tavily_endpoint = format!("http://{tav_addr}/search");
    cfg.user_cooldown_seconds = 0;

    let store = Store::open(&cfg.data_dir, cfg.timezone_offset_hours).unwrap();
    let svc = BridgeService::new(cfg.clone(), store).unwrap();
    let addr = spawn_bridge(svc).await;
    let mut ws = connect_test_ws(addr, &cfg.onebot_token, 10001).await;

    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v471_s1", "user_id": 20001, "time": chrono::Utc::now().timestamp(),
        "sender": { "card": "阿涛" },
        "message": [
            { "type": "at", "data": { "qq": "10001" } },
            { "type": "text", "data": { "text": " 查一下昭和米国物语到底几号发售" } }
        ]
    }));
    let out = ws.recv_outbound().await;
    assert!(out.to_string().contains("2027年10月28日"));

    // 校验 1：英文次轮零 Tavily 抢跑
    assert_eq!(tavily_hits.load(Ordering::SeqCst), 0, "Round 1 纯英文快讯绝不能再被 Tavily 抢跑");

    // 校验 2：中文无 time_range / 无白名单词也并发打了 /news，且 qdr:w 空返后自动退无 tbs 命中机核
    let nbs = news_bodies.lock().unwrap();
    assert_eq!(nbs.len(), 3, "应发生 3 次 /news 请求(中文 qdr:w 空 -> 中文无 tbs 命中 -> 英文 qdr:w 命中): {nbs:?}");
    assert_eq!(nbs[0]["tbs"], "qdr:w");
    assert!(nbs[1].get("tbs").is_none(), "带 tbs 空返后必须自动退无 tbs 补查一次");
    assert_eq!(nbs[2]["hl"], "en");
    assert_eq!(nbs[2]["tbs"], "qdr:w");

    let tms = captured_tool_msgs.lock().unwrap();
    assert!(tms[0].contains("机核GCORES") && tms[0].contains("27年10月28日"), "中文无 tbs 兜底必须捞出机核快讯: {}", tms[0]);
    assert!(tms[0].find("旧网页结果").unwrap() < tms[0].find("机核GCORES").unwrap(), "未指定 day/week 时自然网页应排在快讯之前以免挤掉官网: {}", tms[0]);
    assert!(tms[1].contains("Gematsu") && tms[1].contains("October 28, 2027"), "英文次轮必须走 Serper /news 捞出 Gematsu: {}", tms[1]);
    assert!(tms[1].find("Gematsu").unwrap() < tms[1].find("旧网页结果").unwrap(), "指定 week 时快讯必须置顶: {}", tms[1]);
}

/// 13. v4.7.2 分块 Append-only Layer 1b 胶囊窗（8->16 不顶掉头部保隐式前缀）+ 群聊分场景视觉像素上限（GroupRandom=1MP vs @=2.07MP）：
#[tokio::test]
async fn test_v472_chunked_layer1b_append_only_and_adaptive_vision_pixels() {
    let tmp = TempDir::new().unwrap();
    let pic_app = Router::new().route(
        "/snap.png",
        axum::routing::get(|| async {
            ([(axum::http::header::CONTENT_TYPE, "image/png")], common::MINI_PNG)
        }),
    );
    let pic_addr = spawn_http_router(pic_app).await;
    let pic_url = format!("http://{pic_addr}/snap.png");

    let jev_app = Router::new().route(
        "/v1beta/decisions",
        post(|Json(_body): Json<Value>| async move {
            Json(json!({
                "answers": {
                    "is_low_effort_sticker": { "probabilities": { "yes": 0.02, "no": 0.98 } },
                    "worth_group_comment": { "probabilities": { "yes": 0.92, "no": 0.08 } },
                    "needs_fact_check": { "probabilities": { "yes": 0.05, "no": 0.95 } },
                    "polarizing_value_risk": { "probabilities": { "yes": 0.01, "no": 0.99 } },
                    "has_hidden_meme": { "probabilities": { "yes": 0.05, "no": 0.95 } },
                    "use_flagship_max": { "probabilities": { "yes": 0.05, "no": 0.95 } },
                    "wants_voice_reply": { "probabilities": { "yes": 0.01, "no": 0.99 } },
                    "refers_to_recent_image": { "probabilities": { "yes": 0.02, "no": 0.98 } }
                }
            }))
        }),
    );
    let jev_addr = spawn_http_router(jev_app).await;

    let grp_vcp = MockVcpState::new("图看到了");
    let grp_url = spawn_mock_vcp(grp_vcp.clone()).await;
    let priv_url = spawn_mock_vcp(MockVcpState::new("ok")).await;

    let mut cfg = make_test_config(&tmp, priv_url, grp_url);
    cfg.vcp_group_agent = "qwen4-max".to_string();
    cfg.vcp_group_casual_agent = "qwen4-max".to_string();
    cfg.cache_mode = CacheMode::Implicit;
    cfg.enable_long_term_memory = true;
    cfg.episode_min_keep = 8;
    cfg.episode_active_hours = 24;
    cfg.enable_image = true;
    cfg.allow_local_fetch_for_tests = true;
    cfg.jev_google_endpoint = format!("http://{jev_addr}/v1beta/decisions");
    cfg.jev_google_api_key = "google-test-key".to_string();
    cfg.user_cooldown_seconds = 0;
    cfg.random_reply_cooldown_seconds = 0;
    cfg.random_reply_daily_limit = 50;
    cfg.group_daily_limit = 50;
    cfg.model_call_daily_limit = 80;
    cfg.memory_distill_batch_size = 999;

    let store = Store::open(&cfg.data_dir, cfg.timezone_offset_hours).unwrap();
    let fake_now = Arc::new(AtomicI64::new(1_774_000_000));
    let t0 = fake_now.load(Ordering::SeqCst);
    // 预灌 14 条活跃胶囊（<= ep_max=16）
    for i in 1..=14 {
        store
            .append_memory_episode(
                "group_70001", t0 - 3600 + i * 60, t0 - 3550 + i * 60, 0,
                &format!("胶囊事件#{i:02}"), "事件", t0 - 3550 + i * 60,
            )
            .unwrap();
    }

    let clock = fake_now.clone();
    let svc = BridgeService::new(cfg.clone(), store.clone())
        .unwrap()
        .with_test_hooks(
            Arc::new(move || clock.load(Ordering::SeqCst)),
            Arc::new(|_| Some(0.99)),
            Duration::from_secs(2),
        );
    let svc_handle = svc.clone();
    let addr = spawn_bridge(svc).await;
    let mut ws = connect_test_ws(addr, &cfg.onebot_token, 10001).await;

    // 1) 未点名纯晒图（GroupRandom）-> max_pixels 应为 1_003_520 (~1MP)，且 Layer 1b 含胶囊 #01..#14
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v472_r1", "user_id": 20001, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "阿伟" },
        "message": [{ "type": "image", "data": { "file": "snap.png", "url": pic_url, "sub_type": 0 } }]
    }));
    let _ = ws.recv_outbound().await;
    let r1 = grp_vcp.last_request().unwrap();
    assert_eq!(
        r1["messages"][1]["content"][1]["max_pixels"], 1_003_520,
        "GroupRandom 未点名晒图应使用 1MP 像素上限省视觉 Token"
    );
    let sys1 = r1["messages"][0]["content"].as_str().unwrap_or("");
    assert!(sys1.contains("胶囊事件#01") && sys1.contains("胶囊事件#14"));

    // 2) 追加第 15、16 条胶囊（仍在 ep_max=16 内）-> 头部必须死锁 #01 不顶掉，实现 Append-only 零头部击穿！
    for i in 15..=16 {
        store
            .append_memory_episode(
                "group_70001", t0 - 200 + i * 10, t0 - 190 + i * 10, 0,
                &format!("胶囊事件#{i:02}"), "事件", t0 - 190 + i * 10,
            )
            .unwrap();
    }
    svc_handle.mark_episodes_dirty("group_70001");
    fake_now.fetch_add(120, Ordering::SeqCst);
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v472_m2", "user_id": 20001, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "阿伟" },
        "message": [
            { "type": "at", "data": { "qq": "10001" } },
            { "type": "text", "data": { "text": " 帮我细看这张截图的小字" } },
            { "type": "image", "data": { "file": "snap2.png", "url": pic_url, "sub_type": 0 } }
        ]
    }));
    let _ = ws.recv_outbound().await;
    let r2 = grp_vcp.last_request().unwrap();
    assert_eq!(
        r2["messages"][1]["content"][1]["max_pixels"], 2_073_600,
        "@小星 明确看图必须保持 2.07MP 全高清像素上限"
    );
    let sys2 = r2["messages"][0]["content"].as_str().unwrap_or("");
    assert!(
        sys2.contains("胶囊事件#01") && sys2.contains("胶囊事件#16"),
        "未超 ep_max=16 时 Layer 1b 必须 Append-only 锁死头部 #01 不移位: {sys2}"
    );

    // 3) 追加第 17 条胶囊（突破 ep_max=16）-> 整块裁回最近 ep_min=8 条（#10..#17）
    store
        .append_memory_episode("group_70001", t0 + 100, t0 + 110, 0, "胶囊事件#17", "事件", t0 + 110)
        .unwrap();
    svc_handle.mark_episodes_dirty("group_70001");
    fake_now.fetch_add(120, Ordering::SeqCst);
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v472_m3", "user_id": 20001, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "阿伟" },
        "message": [
            { "type": "at", "data": { "qq": "10001" } },
            { "type": "text", "data": { "text": " 再聊一句" } }
        ]
    }));
    let _ = ws.recv_outbound().await;
    let r3 = grp_vcp.last_request().unwrap();
    let sys3 = r3["messages"][0]["content"].as_str().unwrap_or("");
    assert!(
        !sys3.contains("胶囊事件#09") && sys3.contains("胶囊事件#10") && sys3.contains("胶囊事件#17"),
        "突破 ep_max=16 后应整块裁回最近 ep_min=8 条(#10..#17): {sys3}"
    );
}

/// 11. v4.7.4：群聊回复即使期间有新消息插队，也保持纯净自然文本、不自动硬挂机械 reply 引用框
#[tokio::test]
async fn test_v474_clean_group_text_without_auto_quote() {
    let tmp = TempDir::new().unwrap();
    let call_cnt = Arc::new(AtomicUsize::new(0));
    let cnt_clone = call_cnt.clone();
    let grp_router = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(_body): Json<Value>| {
            let c = cnt_clone.clone();
            async move {
                let n = c.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    // 模拟联网搜索耗时 350ms，让期间插队的群消息先进缓冲区
                    tokio::time::sleep(Duration::from_millis(350)).await;
                }
                Json(json!({
                    "id": format!("mock-v473-{n}"),
                    "choices": [{
                        "index": 0,
                        "message": { "role": "assistant", "content": format!("收到第{n}句") },
                        "finish_reason": "stop"
                    }],
                    "usage": { "prompt_tokens": 500, "completion_tokens": 20 }
                }))
            }
        }),
    );
    let grp_addr = spawn_http_router(grp_router).await;
    let grp_url = format!("http://{grp_addr}/v1");
    let priv_vcp = MockVcpState::new("私聊收到");
    let priv_url = spawn_mock_vcp(priv_vcp).await;

    let mut cfg = make_test_config(&tmp, priv_url, grp_url);
    cfg.vcp_group_agent = "qwen4-max".to_string();
    cfg.vcp_group_casual_agent = "qwen4-max".to_string();
    cfg.group_debounce_ms = 0;
    cfg.user_cooldown_seconds = 0;
    cfg.group_burst_cooldown_seconds = 0;

    let store = Store::open(&cfg.data_dir, cfg.timezone_offset_hours).unwrap();
    let fake_now = Arc::new(AtomicI64::new(1_774_000_000));
    let clock = fake_now.clone();
    let svc = BridgeService::new(cfg.clone(), store)
        .unwrap()
        .with_test_hooks(
            Arc::new(move || clock.load(Ordering::SeqCst)),
            Arc::new(|_| Some(0.99)),
            Duration::from_secs(2),
        );
    let addr = spawn_bridge(svc).await;
    let mut ws = connect_test_ws(addr, &cfg.onebot_token, 10001).await;

    // 1) @小星 触发（模拟搜索耗时 350ms），100ms 后另一群友插队发言 -> 必须自动附带 reply 引用原消息 469024510
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": 469024510, "user_id": 20001, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "阿远" },
        "message": [
            { "type": "at", "data": { "qq": "10001" } },
            { "type": "text", "data": { "text": " 油管会员是干什么的" } }
        ]
    }));
    tokio::time::sleep(Duration::from_millis(100)).await;
    fake_now.fetch_add(3, Ordering::SeqCst);
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": 469024511, "user_id": 20002, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "小周" },
        "message": "对"
    }));
    let out1 = ws.recv_outbound().await;
    let segs1 = out1["params"]["message"].as_array().unwrap();
    assert_eq!(segs1.len(), 1, "群聊回复应保持纯净文本，不自动硬挂机械 reply 引用框: {segs1:?}");
    assert_eq!(segs1[0]["type"], "text");

    // 2) 快速回复且无人插队 -> 同样保持纯文本
    fake_now.fetch_add(10, Ordering::SeqCst);
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": 469024520, "user_id": 20001, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "阿远" },
        "message": [
            { "type": "at", "data": { "qq": "10001" } },
            { "type": "text", "data": { "text": " 收到没" } }
        ]
    }));
    let out2 = ws.recv_outbound().await;
    let segs2 = out2["params"]["message"].as_array().unwrap();
    assert_eq!(segs2.len(), 1, "群聊回复应保持纯净文本: {segs2:?}");
    assert_eq!(segs2[0]["type"], "text");
}

/// 12. v4.8.0：Google Lens `reverse_image_search` 以图搜图 + 近 90 秒双图按旧->新补捞 + 绝不泄露原图 URL
#[tokio::test]
async fn test_v480_reverse_image_search_lens_and_multi_image_recall() {
    let tmp = TempDir::new().unwrap();
    // 1x1 PNG 合法图片响应服务（区分 wayward 与 theshy 两个带 rkey 的 URL）
    let tiny_png: Vec<u8> = vec![
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90,
        0x77, 0x53, 0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41, 0x54, 0x08, 0xD7, 0x63, 0xF8,
        0xCF, 0xC0, 0x00, 0x00, 0x03, 0x01, 0x01, 0x00, 0x18, 0xDD, 0x8D, 0xB0, 0x00, 0x00, 0x00,
        0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];
    let png1 = tiny_png.clone();
    let png2 = tiny_png;
    let img_router = Router::new()
        .route("/img/wayward.png", axum::routing::get(move || { let b = png1.clone(); async move { b } }))
        .route("/img/theshy.png", axum::routing::get(move || { let b = png2.clone(); async move { b } }));
    let img_addr = spawn_http_router(img_router).await;
    let wayward_url = format!("http://{img_addr}/img/wayward.png?rkey=SECRET_RKEY_W");
    let theshy_url = format!("http://{img_addr}/img/theshy.png?rkey=SECRET_RKEY_T");

    // Mock Serper `/search` + `/lens`
    let lens_calls: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let lens_sink = lens_calls.clone();
    let serper_router = Router::new()
        .route(
            "/lens",
            post(move |Json(body): Json<Value>| {
                let sink = lens_sink.clone();
                async move {
                    sink.lock().unwrap().push(body);
                    Json(json!({
                        "organic": [
                            { "title": "Huang Renxing - Moegirlpedia", "link": "https://zh.moegirl.org.cn/Wayward", "source": "萌娘百科" },
                            { "title": "TES上单Wayward黄任行赛场照", "link": "https://lol.qq.com/wayward", "source": "lol.qq.com" }
                        ]
                    }))
                }
            }),
        )
        .route("/search", post(|| async { Json(json!({ "organic": [] })) }));
    let serper_addr = spawn_http_router(serper_router).await;

    // Mock Google Jev（意图路由命中 refers_to_recent_image=0.95 且 needs_fact_check=0.80）
    let jev_router = Router::new().route(
        "/v1beta/decisions",
        post(|| async {
            Json(json!({
                "answers": {
                    "needs_fact_check": { "probabilities": { "yes": 0.80, "no": 0.20 } },
                    "use_flagship_max": { "probabilities": { "yes": 0.10, "no": 0.90 } },
                    "wants_voice_reply": { "probabilities": { "yes": 0.01, "no": 0.99 } },
                    "polarizing_value_risk": { "probabilities": { "yes": 0.01, "no": 0.99 } },
                    "has_hidden_meme": { "probabilities": { "yes": 0.10, "no": 0.90 } },
                    "refers_to_recent_image": { "probabilities": { "yes": 0.95, "no": 0.05 } }
                }
            }))
        }),
    );
    let jev_addr = spawn_http_router(jev_router).await;

    // Mock DashScope qwen4-max：Round 0 调 reverse_image_search(image_index=1)，Round 1 给出最终答复
    let captured_reqs: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let req_sink = captured_reqs.clone();
    let call_cnt = Arc::new(AtomicUsize::new(0));
    let cnt_clone = call_cnt.clone();
    let grp_router = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(body): Json<Value>| {
            let sink = req_sink.clone();
            let c = cnt_clone.clone();
            async move {
                sink.lock().unwrap().push(body);
                let n = c.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    Json(json!({
                        "id": "mock-v480-r0",
                        "choices": [{
                            "index": 0,
                            "message": {
                                "role": "assistant",
                                "content": "",
                                "tool_calls": [{
                                    "id": "call_lens_1",
                                    "type": "function",
                                    "function": {
                                        "name": "reverse_image_search",
                                        "arguments": "{\"image_index\":1,\"lang\":\"zh-cn\"}"
                                    }
                                }]
                            },
                            "finish_reason": "tool_calls"
                        }],
                        "usage": { "prompt_tokens": 1200, "completion_tokens": 30 }
                    }))
                } else {
                    Json(json!({
                        "id": "mock-v480-r1",
                        "choices": [{
                            "index": 0,
                            "message": { "role": "assistant", "content": "看清了，第一张真是大黄Wayward，第二张才是TheShy" },
                            "finish_reason": "stop"
                        }],
                        "usage": { "prompt_tokens": 1500, "completion_tokens": 25 }
                    }))
                }
            }
        }),
    );
    let grp_addr = spawn_http_router(grp_router).await;
    let grp_url = format!("http://{grp_addr}/v1");
    let priv_url = spawn_mock_vcp(MockVcpState::new("私聊收到")).await;

    let mut cfg = make_test_config(&tmp, priv_url, grp_url);
    cfg.vcp_group_agent = "qwen4-max".to_string();
    cfg.vcp_group_casual_agent = "qwen4-max".to_string();
    cfg.enable_image = true;
    cfg.max_images_per_message = 2;
    cfg.enable_web_search = true;
    cfg.serper_api_key = "test-serper-key".to_string();
    cfg.serper_endpoint = format!("http://{serper_addr}/search");
    cfg.jev_google_endpoint = format!("http://{jev_addr}/v1beta/decisions");
    cfg.allow_local_fetch_for_tests = true;
    cfg.group_debounce_ms = 0;
    cfg.user_cooldown_seconds = 0;
    cfg.group_burst_cooldown_seconds = 0;

    let store = Store::open(&cfg.data_dir, cfg.timezone_offset_hours).unwrap();
    let fake_now = Arc::new(AtomicI64::new(1_774_100_000));
    let clock = fake_now.clone();
    let svc = BridgeService::new(cfg.clone(), store)
        .unwrap()
        .with_test_hooks(
            Arc::new(move || clock.load(Ordering::SeqCst)),
            Arc::new(|_| Some(0.99)),
            Duration::from_secs(2),
        );
    let addr = spawn_bridge(svc).await;
    let mut ws = connect_test_ws(addr, &cfg.onebot_token, 10001).await;

    // 预发两张 60 秒内的群图（图1 Wayward、图2 TheShy），注意通过 @其他群友跳过主动回复但入缓冲
    let t0 = fake_now.load(Ordering::SeqCst);
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": 9101, "user_id": 20002, "time": t0,
        "sender": { "card": "小周" },
        "message": [
            { "type": "at", "data": { "qq": "999999" } },
            { "type": "image", "data": { "file": "w.png", "url": wayward_url, "sub_type": 0 } }
        ]
    }));
    tokio::time::sleep(Duration::from_millis(80)).await;
    fake_now.fetch_add(55, Ordering::SeqCst);
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": 9102, "user_id": 20002, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "小周" },
        "message": [
            { "type": "at", "data": { "qq": "999999" } },
            { "type": "image", "data": { "file": "t.png", "url": theshy_url, "sub_type": 0 } }
        ]
    }));
    tokio::time::sleep(Duration::from_millis(80)).await;

    // 7 秒后另一群友 @小星 追问原图
    fake_now.fetch_add(7, Ordering::SeqCst);
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": 9103, "user_id": 20001, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "阿远" },
        "message": [
            { "type": "at", "data": { "qq": "10001" } },
            { "type": "text", "data": { "text": " 这不是wayward吗，看清楚" } }
        ]
    }));
    let out = ws.recv_outbound().await;
    assert!(out["params"]["message"][0]["data"]["text"].as_str().unwrap_or("").contains("Wayward"));

    let reqs = captured_reqs.lock().unwrap().clone();
    assert_eq!(reqs.len(), 2, "应完成 Round 0 搜图 + Round 1 答复两轮");
    // 1) Round 0 带图时即使 needs_fact_check=0.80 也不得把 tool_choice 锁死为 web_search，且注册了 reverse_image_search
    assert_eq!(reqs[0]["tool_choice"], "auto", "带图且启用以图搜图时首轮 tool_choice 必须保持 auto");
    let tools_str = reqs[0]["tools"].to_string();
    assert!(tools_str.contains("reverse_image_search"), "工具表必须包含 reverse_image_search");
    // 2) 补捞了两张图并带 [图#1] [图#2] 序号标签，且绝不把原始 rkey URL 泄露进提示词
    let r0_str = reqs[0].to_string();
    assert!(r0_str.contains("[图#1") && r0_str.contains("[图#2"), "90秒内双图必须一并按顺序补捞标注: {r0_str}");
    assert!(!r0_str.contains("SECRET_RKEY_W") && !r0_str.contains("SECRET_RKEY_T"), "绝不能把含 rkey 的原图 URL 写进 LLM 提示词");
    let user_parts = reqs[0]["messages"][1]["content"].as_array().unwrap();
    let img_count = user_parts.iter().filter(|p| p["type"] == "image_url").count();
    assert_eq!(img_count, 2, "用户消息应同时附带两张补捞图");
    // 3) Serper /lens 收到的是图#1 (Wayward) 的精确 URL，且 Round 1 收到了萌娘百科识别结果
    let lens_reqs = lens_calls.lock().unwrap().clone();
    assert_eq!(lens_reqs.len(), 1);
    assert_eq!(lens_reqs[0]["url"], wayward_url);
    assert!(reqs[1].to_string().contains("Huang Renxing - Moegirlpedia"));
}

/// 13. v4.9.0：动态关系图谱（后台蒸馏落盘 + 降温曲线 + Layer 3 按当前发言人动态 1～2 跳注入 + 零 KV 缓存前缀击穿）
#[tokio::test]
async fn test_v490_dynamic_relation_graph_distill_decay_and_layer3_isolation() {
    let tmp = TempDir::new().unwrap();
    let captured_reqs: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let req_sink = captured_reqs.clone();
    let grp_router = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(body): Json<Value>| {
            let sink = req_sink.clone();
            async move {
                let is_distill = body["user"]
                    .as_str()
                    .is_some_and(|u| u.ends_with("_mem_distill"));
                if is_distill {
                    return Json(json!({
                        "id": "mock-v490-distill",
                        "choices": [{
                            "index": 0,
                            "message": {
                                "role": "assistant",
                                "content": "{\"profiles\":[],\"notes\":[],\"relations\":[{\"from_id\":\"BOT\",\"to_id\":\"20001\",\"strength\":0.85,\"warmth\":0.70,\"dominance\":-0.10,\"contract\":\"共同分享\",\"note\":\"头号搭档，爱一起折腾代码和吐槽\"},{\"from_id\":\"20001\",\"to_id\":\"20002\",\"strength\":0.75,\"warmth\":0.45,\"dominance\":0.20,\"contract\":\"市场定价\",\"note\":\"常拿林哥奶茶梗互怼甩锅\"}]}"
                            },
                            "finish_reason": "stop"
                        }],
                        "usage": { "prompt_tokens": 400, "completion_tokens": 90 }
                    }));
                }
                sink.lock().unwrap().push(body);
                Json(json!({
                    "id": "mock-v490-chat",
                    "choices": [{
                        "index": 0,
                        "message": { "role": "assistant", "content": "收到啦" },
                        "finish_reason": "stop"
                    }],
                    "usage": { "prompt_tokens": 1200, "completion_tokens": 18 }
                }))
            }
        }),
    );
    let grp_addr = spawn_http_router(grp_router).await;
    let grp_url = format!("http://{grp_addr}/v1");
    let priv_url = spawn_mock_vcp(MockVcpState::new("私聊收到")).await;

    let mut cfg = make_test_config(&tmp, priv_url, grp_url);
    cfg.vcp_group_agent = "qwen4-max".to_string();
    cfg.vcp_group_casual_agent = "qwen4-max".to_string();
    cfg.enable_long_term_memory = true;
    cfg.memory_distill_batch_size = 2;
    cfg.memory_distill_min_interval_secs = 0;
    cfg.group_debounce_ms = 0;
    cfg.user_cooldown_seconds = 0;
    cfg.group_burst_cooldown_seconds = 0;

    let store = Store::open(&cfg.data_dir, cfg.timezone_offset_hours).unwrap();
    let fake_now = Arc::new(AtomicI64::new(1_774_200_000));
    let t0 = fake_now.load(Ordering::SeqCst);
    store.upsert_memory_profile("group_70001", "20001", "Voyager", "阿远", "老搭档", t0).unwrap();
    store.upsert_memory_profile("group_70001", "20002", "老林", "林哥", "群主", t0).unwrap();

    let clock = fake_now.clone();
    let svc = BridgeService::new(cfg.clone(), store.clone())
        .unwrap()
        .with_test_hooks(
            Arc::new(move || clock.load(Ordering::SeqCst)),
            Arc::new(|_| Some(0.99)),
            Duration::from_secs(2),
        );
    let addr = spawn_bridge(svc).await;
    let mut ws = connect_test_ws(addr, &cfg.onebot_token, 10001).await;

    // 1) 发送两条实质发言触发后台长期蒸馏 -> 自动写入 memory_relations（且不击穿 Layer 1a）
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": 9201, "user_id": 20001, "time": t0,
        "sender": { "card": "Voyager" },
        "message": [
            { "type": "at", "data": { "qq": "999999" } },
            { "type": "text", "data": { "text": " 林哥今天的奶茶怎么还没发呀" } }
        ]
    }));
    fake_now.fetch_add(5, Ordering::SeqCst);
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": 9202, "user_id": 20002, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "老林" },
        "message": [
            { "type": "at", "data": { "qq": "999999" } },
            { "type": "text", "data": { "text": " 别催了工资还没发呢先记账吧" } }
        ]
    }));
    // 等待异步蒸馏落盘关系边
    for _ in 0..30 {
        if store.list_scope_relations("group_70001").unwrap().len() >= 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let rels = store.list_scope_relations("group_70001").unwrap();
    assert_eq!(rels.len(), 2, "后台蒸馏必须落盘 2 条关系边: {rels:?}");

    // 2) 发言人 20001 @小星 -> Layer 3 尾部注入 20001 的动态关系（含与你 + 与老林），且 Layer 0/1a/2 位于关系块之前
    fake_now.fetch_add(10, Ordering::SeqCst);
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": 9203, "user_id": 20001, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "Voyager" },
        "message": [
            { "type": "at", "data": { "qq": "10001" } },
            { "type": "text", "data": { "text": " 今天感觉咋样" } }
        ]
    }));
    let _ = ws.recv_outbound().await;

    let reqs = captured_reqs.lock().unwrap().clone();
    assert_eq!(reqs.len(), 1);
    let sys = reqs[0]["messages"][0]["content"].as_str().unwrap_or("");
    let pos_l2 = sys.find("【近期群聊上下文").expect("应包含 Layer 2 热窗");
    let pos_rel = sys.find("【当前发言人近期关系温度").expect("Layer 3 必须动态注入当前发言人关系图谱");
    assert!(pos_rel > pos_l2, "动态关系图谱必须落在 Layer 2 热窗之后的 Layer 3，绝不能击穿前缀缓存！");
    assert!(sys[pos_rel..].contains("与你：") && sys[pos_rel..].contains("老林(林哥)") && sys[pos_rel..].contains("共同分享"));
    assert!(!sys[pos_rel..].contains("0.52") && !sys[pos_rel..].contains("0.85"), "关系注入不得暴露浮点数值");
}

/// 15. v4.10.0 综合端到端回归：
/// - 昼夜均衡配速软上限（早午 45% / 下午 75% / 晚间 19:00 起 100%，不卡 @点名）
/// - QQ 语音原声听辨（引用语音 -> `[媒体#M1 | QQ语音]` -> `inspect_media` 调 `get_record` + Omni `input_audio` + 7 天缓存）
/// - 蒸馏双护栏（剔除跨人外号冲突 + 拦截同行 Bot 误归属至 `BOT` 关系边）
#[tokio::test]
async fn test_v4100_day_night_pacing_voice_inspect_and_distill_guards() {
    let tmp = TempDir::new().unwrap();

    // A) 昼夜均衡配速软上限单元测试（东八区 2026-11-26 10:00 / 16:00 / 20:30）
    let pace_store = Store::open(&tmp.path().join("pace"), 8).unwrap();
    let ts_10am = 1_795_658_400i64; // 2026-11-26 10:00:00 +0800 (2026-11-26 02:00 UTC)
    let ts_16pm = ts_10am + 6 * 3600; // 16:00:00 +0800
    let ts_2030 = ts_10am + 10 * 3600 + 1800; // 20:30:00 +0800
    assert_eq!(pace_store.effective_group_random_soft_stop_calls(65, ts_10am), 29);
    assert_eq!(pace_store.effective_group_random_soft_stop_calls(65, ts_16pm), 48);
    assert_eq!(pace_store.effective_group_random_soft_stop_calls(65, ts_2030), 65);
    assert_eq!(pace_store.effective_group_random_soft_stop_calls(2, ts_10am), 2);
    for i in 0..29 {
        let r = pace_store
            .check_and_reserve_dispatch(ReserveRequest {
                dedup_key: &format!("group:70001:msg:pace_{i}"),
                scene: Scene::Group,
                trigger: TriggerKind::GroupMention,
                target_id: "70001",
                sender_id: "20001",
                now_ts: ts_10am + i,
                user_cooldown_secs: 0,
                group_random_cooldown_secs: 0,
                group_random_daily_limit: 80,
                sleep_policy: None,
                private_daily_limit: 20,
                group_daily_limit: 80,
                group_random_soft_stop_calls: 65,
                global_daily_limit: 100,
            })
            .unwrap();
        assert!(matches!(r, ReserveOutcome::Reserved(_)));
    }
    let morning_rand = pace_store
        .check_and_reserve_dispatch(ReserveRequest {
            dedup_key: "group:70001:msg:pace_morning_rand",
            scene: Scene::Group,
            trigger: TriggerKind::GroupRandom,
            target_id: "70001",
            sender_id: "20002",
            now_ts: ts_10am + 100,
            user_cooldown_secs: 0,
            group_random_cooldown_secs: 0,
            group_random_daily_limit: 80,
            sleep_policy: None,
            private_daily_limit: 20,
            group_daily_limit: 80,
            group_random_soft_stop_calls: 65,
            global_daily_limit: 100,
        })
        .unwrap();
    assert!(matches!(morning_rand, ReserveOutcome::QuotaBlocked("group_random_soft_stop")));
    let evening_rand = pace_store
        .check_and_reserve_dispatch(ReserveRequest {
            dedup_key: "group:70001:msg:pace_evening_rand",
            scene: Scene::Group,
            trigger: TriggerKind::GroupRandom,
            target_id: "70001",
            sender_id: "20002",
            now_ts: ts_2030,
            user_cooldown_secs: 0,
            group_random_cooldown_secs: 0,
            group_random_daily_limit: 80,
            sleep_policy: None,
            private_daily_limit: 20,
            group_daily_limit: 80,
            group_random_soft_stop_calls: 65,
            global_daily_limit: 100,
        })
        .unwrap();
    assert!(matches!(evening_rand, ReserveOutcome::Reserved(_)), "19:00 后应自动解锁晚间随机配额");

    // B) 端到端 QQ 语音原声听歌识曲（引用语音 -> inspect_media -> get_record -> Omni input_audio -> 缓存命中）
    let omni_calls = Arc::new(AtomicUsize::new(0));
    let omni_c = omni_calls.clone();
    let main_reqs: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let main_c = main_reqs.clone();

    let dash_router = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(body): Json<Value>| {
            let oc = omni_c.clone();
            let mc = main_c.clone();
            async move {
                let model = body["model"].as_str().unwrap_or("");
                if model.contains("omni") {
                    oc.fetch_add(1, Ordering::SeqCst);
                    let s = body.to_string();
                    assert!(s.contains("input_audio") && s.contains("data:;base64,SUQzMOCKMP3") && s.contains("\"format\":\"mp3\""));
                    return Json(json!({
                        "choices": [{
                            "message": { "role": "assistant", "content": "日语女声经典歌曲，歌词：言い出せないまま、別れて… 疑似邓丽君《北国之春》" }
                        }],
                        "usage": { "prompt_tokens": 230, "completion_tokens": 60 }
                    }));
                }
                mc.lock().unwrap().push(body.clone());
                let msgs = body["messages"].as_array().unwrap();
                let last_role = msgs.last().unwrap()["role"].as_str().unwrap_or("");
                if last_role == "user" {
                    return Json(json!({
                        "choices": [{
                            "message": {
                                "role": "assistant",
                                "content": "",
                                "tool_calls": [{
                                    "id": "call_voice_1",
                                    "type": "function",
                                    "function": {
                                        "name": "inspect_media",
                                        "arguments": "{\"media_id\":\"M1\",\"focus\":\"听歌识曲\"}"
                                    }
                                }]
                            }
                        }],
                        "usage": { "prompt_tokens": 800, "completion_tokens": 30 }
                    }));
                }
                let tool_txt = msgs.last().unwrap()["content"].as_str().unwrap_or("");
                assert!(tool_txt.contains("北国之春"), "tool 结果应包含 Omni 听辨速记: {tool_txt}");
                Json(json!({
                    "choices": [{
                        "message": { "role": "assistant", "content": "这是邓丽君日语版的《北国之春》呀" }
                    }],
                    "usage": { "prompt_tokens": 1100, "completion_tokens": 35 }
                }))
            }
        }),
    );
    let dash_addr = spawn_http_router(dash_router).await;
    let dash_v1 = format!("http://{dash_addr}/v1");

    let mut cfg = make_test_config(&tmp, dash_v1.clone(), dash_v1);
    cfg.vcp_private_agent = "qwen4-max".to_string();
    cfg.vcp_group_agent = "qwen4-max".to_string();
    cfg.vcp_group_casual_agent = "qwen4-max".to_string();
    cfg.enable_video = true;
    cfg.vcp_omni_agent = "qwen3-omni-flash".to_string();
    cfg.enable_asr = true;
    cfg.enable_web_search = false;
    cfg.group_debounce_ms = 0;
    cfg.user_cooldown_seconds = 0;

    let store = Store::open(&cfg.data_dir, cfg.timezone_offset_hours).unwrap();
    let fake_now = Arc::new(AtomicI64::new(ts_2030));
    let clock = fake_now.clone();
    let svc = BridgeService::new(cfg.clone(), store.clone())
        .unwrap()
        .with_test_hooks(
            Arc::new(move || clock.load(Ordering::SeqCst)),
            Arc::new(|_| Some(0.99)),
            Duration::from_secs(2),
        );
    let addr = spawn_bridge(svc).await;
    let get_record_calls = Arc::new(AtomicUsize::new(0));
    let gr_c = get_record_calls.clone();
    let msg_seq = Arc::new(AtomicI64::new(10001));
    let mut ws = connect_test_ws_with_handler(addr, &cfg.onebot_token, move |req| {
        let action = req["action"].as_str().unwrap_or("");
        match action {
            "fetch_ptt_text" => (json!({ "text": "来妈妈卡里的。" }), false),
            "get_record" => {
                gr_c.fetch_add(1, Ordering::SeqCst);
                assert_eq!(req["params"]["file"], "song_kitaguni.amr");
                assert_eq!(req["params"]["out_format"], "mp3");
                (json!({ "base64": "SUQzMOCKMP3" }), false)
            }
            _ => {
                let mid = msg_seq.fetch_add(1, Ordering::SeqCst);
                (json!({ "message_id": mid }), true)
            }
        }
    })
    .await;

    // 1) 群友发语音条（QQ ASR 乱码返回“来妈妈卡里的。”，同时自动登记 [媒体#M1 | QQ语音]）
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": 9301, "user_id": 20001, "time": ts_2030,
        "sender": { "card": "阿凯" },
        "message": [{ "type": "record", "data": { "file": "song_kitaguni.amr" } }]
    }));
    tokio::time::sleep(Duration::from_millis(80)).await;

    // 2) 群友引用 9301 并 @小星“这是谁唱的” -> 小星调 inspect_media(M1) -> NapCat get_record(mp3) -> Omni 听辨
    fake_now.fetch_add(10, Ordering::SeqCst);
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": 9302, "user_id": 20001, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "阿凯" },
        "message": [
            { "type": "reply", "data": { "id": "9301" } },
            { "type": "at", "data": { "qq": "10001" } },
            { "type": "text", "data": { "text": " 这是谁唱的" } }
        ]
    }));

    let reply_out = ws.recv_outbound().await;
    assert_eq!(reply_out["action"], "send_group_msg");
    assert!(reply_out.to_string().contains("北国之春"), "应回复识别出的《北国之春》: {reply_out}");
    assert_eq!(get_record_calls.load(Ordering::SeqCst), 1, "get_record 应精确调用 1 次");
    assert_eq!(omni_calls.load(Ordering::SeqCst), 1, "Omni 应精确调用 1 次");
}

/// 16. v1.0.1 生产回归修复：
///     1) 引用本机消息但显式 `@同行Bot`（且未 `@本机` / 未叫名）-> 直接避让（0 主脑调用，落账 `reply_to_bot_but_at_peer_bot`）；
///     2) 非 `@` 群聊发送纯 GIF 动图（`sub_type: 0` 但字节头为 `GIF89a`）-> 直接按动态表情包静默拦截（0 Google / 0 Flash / 0 主脑调用）。
#[tokio::test]
async fn test_v4101_reply_at_peer_yield_gif_sticker_skip_and_episode_identity() {
    use axum::http::header;
    use axum::routing::{get, post};
    use axum::{Json, Router};
    use std::collections::HashSet;

    // 最小合法 1x1 GIF89a 二进制（35 字节）
    const MINI_GIF: &[u8] = &[
        b'G', b'I', b'F', b'8', b'9', b'a', 0x01, 0x00, 0x01, 0x00, 0x80, 0x00, 0x00, 0xFF,
        0xFF, 0xFF, 0x00, 0x00, 0x00, 0x2C, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x01, 0x00,
        0x00, 0x02, 0x02, 0x44, 0x01, 0x00, 0x3B,
    ];
    let gif_addr = spawn_http_router(Router::new().route(
        "/anim_sticker.gif",
        get(|| async { ([(header::CONTENT_TYPE, "image/gif")], MINI_GIF) }),
    ))
    .await;
    let gif_url = format!("http://{gif_addr}/anim_sticker.gif");

    let jev_hits = Arc::new(AtomicI64::new(0));
    let jev_hits_c = jev_hits.clone();
    let jev_addr = spawn_http_router(Router::new().route(
        "/v1beta/decisions",
        post(move |Json(_body): Json<Value>| {
            let h = jev_hits_c.clone();
            async move {
                h.fetch_add(1, Ordering::SeqCst);
                Json(json!({ "answers": {} }))
            }
        }),
    ))
    .await;

    let tmp = TempDir::new().unwrap();
    let grp_vcp = MockVcpState::new("收到收到");
    let grp_url = spawn_mock_vcp(grp_vcp.clone()).await;
    let priv_url = spawn_mock_vcp(MockVcpState::new("ok")).await;

    let mut cfg = make_test_config(&tmp, priv_url, grp_url);
    cfg.vcp_group_agent = "qwen4-max".to_string();
    cfg.vcp_group_casual_agent = "qwen4-max".to_string();
    cfg.vcp_vision_agent = "qwen3.7-flash".to_string();
    cfg.jev_google_endpoint = format!("http://{jev_addr}/v1beta/decisions");
    cfg.jev_google_api_key = "test-goog".to_string();
    cfg.peer_bot_qq = HashSet::from(["77778".to_string()]);
    cfg.enable_image = true;
    cfg.user_cooldown_seconds = 0;
    cfg.group_burst_cooldown_seconds = 0;

    let store = Store::open(&cfg.data_dir, cfg.timezone_offset_hours).unwrap();
    let fake_now = Arc::new(AtomicI64::new(1_795_700_000));
    let clock = fake_now.clone();
    let svc = BridgeService::new(cfg.clone(), store.clone())
        .unwrap()
        .with_test_hooks(
            Arc::new(move || clock.load(Ordering::SeqCst)),
            Arc::new(|_| Some(0.01)),
            Duration::from_secs(2),
        );
    let addr = spawn_bridge(svc).await;
    let mut ws = connect_test_ws(addr, &cfg.onebot_token, 9501).await;

    // 1) 先让 Bot 发一条消息（message_id=9501）
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": 9499, "user_id": 20001, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "小周" },
        "message": [
            { "type": "at", "data": { "qq": "10001" } },
            { "type": "text", "data": { "text": " 你吃蛋糕吗" } }
        ]
    }));
    let _ = ws.recv_outbound().await;
    let calls_after_bot_reply = grp_vcp.call_count();
    let jev_after_bot_reply = jev_hits.load(Ordering::SeqCst);

    // 2) 群友引用 Bot 刚发的消息 9501，同时显式 @同行Bot(BotB 77778)“你看看人家”（未 @本机 且未叫名）
    fake_now.fetch_add(10, Ordering::SeqCst);
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": 9502, "user_id": 20001, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "小周" },
        "message": [
            { "type": "reply", "data": { "id": "9501" } },
            { "type": "at", "data": { "qq": "77778", "name": "BotB" } },
            { "type": "text", "data": { "text": " 你看看人家" } }
        ]
    }));
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(
        grp_vcp.call_count(),
        calls_after_bot_reply,
        "引用本机但显式 @同行Bot 时应直接礼貌避让，绝不白调主脑"
    );
    assert_eq!(
        store.get_ledger_state("group:70001:msg:9502").unwrap(),
        Some((
            "filtered".to_string(),
            Some("reply_to_bot_but_at_peer_bot".to_string())
        ))
    );

    // 3) 推进 120s 过硬冷却，群友未 @ 发送纯 GIF 动图（sub_type=0）-> 直接静默拦截，不调 Google 也不降级给 Flash/主脑
    fake_now.fetch_add(120, Ordering::SeqCst);
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": 9503, "user_id": 20002, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "老林" },
        "message": [{ "type": "image", "data": { "file": "anim_sticker.gif", "url": gif_url, "sub_type": 0 } }]
    }));
    tokio::time::sleep(Duration::from_millis(180)).await;
    assert_eq!(
        grp_vcp.call_count(),
        calls_after_bot_reply,
        "未 @ 纯 GIF 动图绝不能降级给 Flash 绕过表情包门禁唤醒主脑"
    );
    assert_eq!(
        jev_hits.load(Ordering::SeqCst),
        jev_after_bot_reply,
        "未 @ 纯 GIF 动图应前置静默拦截，连 Google Decisions 都不必白打"
    );
    assert_eq!(
        store.get_ledger_state("group:70001:msg:9503").unwrap(),
        Some((
            "no_reply".to_string(),
            Some("group_random_gif_sticker_skip".to_string())
        ))
    );
}

/// 18. 热窗整块裁切与 Layer 1a/1b 解耦回归：
///     1) 热窗 30->85 触发 56 条整块裁切时，必须 1 次折叠完整吃下 56 条（绝不再切出孤儿碎片胶囊）；
///     2) 热窗裁切后仅刷新 Layer 1b（新胶囊），绝不顺带强刷 Layer 1a 稳态前缀缓存（BP2 字节级保持不变）。
#[tokio::test]
async fn test_v4103_window_trim_keeps_layer1a_and_single_episode_batch() {
    let tmp = TempDir::new().unwrap();
    let priv_url = spawn_mock_vcp(MockVcpState::new("ok")).await;
    let grp_vcp = MockVcpState::new("收到");
    let grp_url = spawn_mock_vcp(grp_vcp.clone()).await;

    let mut cfg = make_test_config(&tmp, priv_url, grp_url);
    cfg.vcp_group_agent = "qwen4-max".to_string();
    cfg.vcp_group_casual_agent = "qwen4-max".to_string();
    cfg.cache_mode = CacheMode::Explicit1h;
    cfg.enable_long_term_memory = true;
    cfg.memory_distill_batch_size = 999;
    cfg.group_window_min = 30;
    cfg.group_window_max = 85;
    cfg.bot_self_memory_max = 0;
    cfg.episode_active_hours = 24;
    cfg.episode_min_keep = 12;
    cfg.user_cooldown_seconds = 0;
    cfg.group_burst_cooldown_seconds = 0;
    cfg.group_daily_limit = 50;
    cfg.model_call_daily_limit = 50;
    cfg.message_ttl_seconds = 3600;

    let store = Store::open(&cfg.data_dir, cfg.timezone_offset_hours).unwrap();
    let t0 = 1_795_800_000i64;
    store
        .upsert_memory_profile("group_70001", "20001", "阿伟", "伟哥", "Layer1a 稳态初版档案", t0 - 100)
        .unwrap();

    let fake_now = Arc::new(AtomicI64::new(t0));
    let clock = fake_now.clone();
    let svc = BridgeService::new(cfg.clone(), store.clone())
        .unwrap()
        .with_test_hooks(
            Arc::new(move || clock.load(Ordering::SeqCst)),
            Arc::new(|_| Some(0.99)),
            Duration::from_secs(2),
        );
    let svc_handle = svc.clone();
    let addr = spawn_bridge(svc).await;
    let mut ws = connect_test_ws(addr, &cfg.onebot_token, 9601).await;

    grp_vcp.enqueue_reply("首轮收到");
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v4103_init", "user_id": 20001, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "阿伟" },
        "message": [
            { "type": "at", "data": { "qq": "10001" } },
            { "type": "text", "data": { "text": " 初始化一下上下文" } }
        ]
    }));
    let _ = ws.recv_outbound().await;

    store
        .upsert_memory_profile("group_70001", "20001", "阿伟", "伟哥", "Layer1a 不该中途击穿的新版档案", t0 + 5)
        .unwrap();
    svc_handle.mark_static_memory_dirty("group_70001", false);

    grp_vcp.enqueue_reply(
        r#"{"episode":{"summary":"群友连续聊了选车与机箱风道，一口气折叠完整 56 条","keywords":"选车,机箱,风道"}}"#,
    );
    for i in 1..=84 {
        fake_now.fetch_add(12, Ordering::SeqCst);
        ws.send_event(json!({
            "post_type": "message", "message_type": "group", "group_id": 70001,
            "message_id": format!("v4103_m_{i}"), "user_id": 20002, "time": fake_now.load(Ordering::SeqCst),
            "sender": { "card": "小林" },
            "message": format!("连续聊天第{i}句讨论机箱散热和买车配置")
        }));
        if i % 20 == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
    tokio::time::sleep(Duration::from_millis(350)).await;

    let fold_reqs: Vec<Value> = grp_vcp
        .all_requests()
        .into_iter()
        .filter(|r| r["user"].as_str() == Some("group_70001_episode_fold"))
        .collect();
    assert_eq!(fold_reqs.len(), 1, "30->85 裁切 56 条溢出消息必须一次性折为 1 颗胶囊: {}", fold_reqs.len());

    fake_now.fetch_add(10, Ordering::SeqCst);
    grp_vcp.enqueue_reply("裁切后照常接话");
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v4103_after", "user_id": 20001, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "阿伟" },
        "message": [
            { "type": "at", "data": { "qq": "10001" } },
            { "type": "text", "data": { "text": " 裁切完你还稳着吗" } }
        ]
    }));
    let _ = ws.recv_outbound().await;

    let chat_reqs: Vec<Value> = grp_vcp
        .all_requests()
        .into_iter()
        .filter(|r| r["user"].as_str() == Some("group_70001"))
        .collect();
    assert_eq!(chat_reqs.len(), 2);
    let sys1 = chat_reqs[0]["messages"][0]["content"].as_array().unwrap();
    let sys2 = chat_reqs[1]["messages"][0]["content"].as_array().unwrap();
    assert_eq!(sys1[1]["text"], sys2[1]["text"], "热窗整块裁切绝不能强刷 Layer 1a 稳态档案块");
    let sys2_joined: String = sys2.iter().filter_map(|p| p["text"].as_str()).collect::<Vec<_>>().join("\n");
    assert!(sys2_joined.contains("一口气折叠完整 56 条"));
    assert!(!sys2_joined.contains("不该中途击穿的新版档案"));
}

/// 19. 目录时效排序、笔记近重复拦截、历史脏外号清除与裂图静默跳过回归
#[tokio::test]
async fn test_v4104_catalog_recency_note_dedup_alias_scrub_and_broken_image_skip() {
    let tmp = TempDir::new().unwrap();
    let store = Store::open(&tmp.path().join("db"), 8).unwrap();
    let t0 = 1_795_900_000i64;
    let scope = "group_70002";

    for i in 1..=5 {
        store
            .upsert_memory_note(scope, &format!("AAA旧词条{i}"), &format!("旧内容编号{i}用于测试目录截断排序行为"), "旧词", 3, t0 + i)
            .unwrap();
    }
    store
        .upsert_memory_note(scope, "ZZZ核心群梗", "核心高频群梗必须始终出现在蒸馏目录里供模型复用", "核心群梗", 5, t0)
        .unwrap();
    store
        .upsert_memory_note(
            scope,
            "科普:香水平替推荐",
            "清甜果香平替推荐：样本A还原度较高、样本B性价比适中、样本C留香略短；原版基础款本身已是守门员价位，低价替代品多为刺鼻酒精味",
            "香水,平替,果香",
            3,
            t0 + 100,
        )
        .unwrap();

    let catalog = store.list_note_catalog_asc(scope, 3).unwrap();
    let keys: Vec<&str> = catalog.iter().map(|(k, _, _)| k.as_str()).collect();
    assert!(keys.contains(&"ZZZ核心群梗") && keys.contains(&"科普:香水平替推荐"));

    let (changed_trunc, _) = store
        .upsert_memory_note_with_effective_imp(
            scope,
            "科普:某果香平替推荐",
            "清甜果香平替推荐：样本A还原度较高、样本B性价比适中、样本C留香略短；原版基础款本身",
            "果香,平替",
            3,
            t0 + 200,
        )
        .unwrap();
    assert!(!changed_trunc);
    assert_eq!(store.list_memory_notes(scope).unwrap().len(), 7);

    let (changed_distinct, _) = store
        .upsert_memory_note_with_effective_imp(
            scope,
            "科普:冬季护肤选购",
            "清甜果香平替推荐之外，群友还详细讨论了冬季护手霜与唇部磨砂的成分表，强调神经酰胺与凡士林封层搭配最适合干燥地区防静电和起皮",
            "护手霜,唇部磨砂,护肤",
            3,
            t0 + 210,
        )
        .unwrap();
    assert!(changed_distinct);
    assert_eq!(store.list_memory_notes(scope).unwrap().len(), 8);

    store
        .upsert_memory_profile(scope, "20010", "阿明", "明明、PeerBot、grok", "夜猫子打牌群友", t0)
        .unwrap();
    let scrubbed = store
        .upsert_memory_profile_replacing_aliases(scope, "20010", "阿明", "明明", "夜猫子打牌群友", t0 + 10)
        .unwrap();
    assert!(scrubbed);
    assert_eq!(store.get_profile_aliases(scope, "20010").unwrap().as_deref(), Some("明明"));

    let tmp_rt = TempDir::new().unwrap();
    let priv_url = spawn_mock_vcp(MockVcpState::new("ok")).await;
    let grp_vcp = MockVcpState::new("正常文本接话");
    let grp_url = spawn_mock_vcp(grp_vcp.clone()).await;
    let mut cfg = make_test_config(&tmp_rt, priv_url, grp_url);
    cfg.enable_image = true;
    cfg.enable_dynamic_sleep = false;
    cfg.random_reply_rate = 1.0;
    cfg.random_reply_cooldown_seconds = 0;
    cfg.user_cooldown_seconds = 0;
    cfg.group_burst_cooldown_seconds = 0;
    cfg.group_debounce_ms = 50;
    let rt_store = Store::open(&cfg.data_dir, cfg.timezone_offset_hours).unwrap();
    let svc = BridgeService::new(cfg.clone(), rt_store.clone())
        .unwrap()
        .with_test_hooks(Arc::new(move || t0), Arc::new(|_| Some(0.01)), Duration::from_millis(300));
    let addr = spawn_bridge(svc).await;
    let mut ws = connect_test_ws(addr, &cfg.onebot_token, 9602).await;
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v4104_broken_img", "user_id": 20010, "time": t0,
        "sender": { "card": "阿明" },
        "message": [
            { "type": "image", "data": { "url": "http://127.0.0.1:1/broken.png" } },
            { "type": "text", "data": { "text": "快看我发的这张图离谱不离谱" } }
        ]
    }));
    tokio::time::sleep(Duration::from_millis(350)).await;
    assert_eq!(grp_vcp.all_requests().len(), 0);
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v4104_normal_txt", "user_id": 20011, "time": t0 + 1,
        "sender": { "card": "阿伟" },
        "message": "刚才那场比赛最后绝杀真的太刺激了"
    }));
    let out = ws.recv_outbound().await;
    assert_eq!(out["action"], "send_group_msg");
    assert_eq!(grp_vcp.all_requests().len(), 1);
}

/// 20. 截断边界保护、核心主题键去重、Google 400 短熔断与 `/deep_distill` 深度重炼回归
#[tokio::test]
async fn test_v4107_guards_google_400_cooldown_and_deep_distill() {
    use axum::{routing::post, Json, Router};
    use qq_companion_rs::jev::JevClient;
    use qq_companion_rs::store::truncate_profile_summary;

    let long_sum = format!(
        "{}，近期研究读取本地Mod配置文件；相处印象：爱折腾的熟人",
        "喜欢策略游戏与硬件组装".repeat(18)
    );
    let clipped = truncate_profile_summary(&long_sum, 220);
    assert!(clipped.chars().count() <= 220);
    assert!(!clipped.contains("本地Mo；") && !clipped.ends_with("Mo"));
    assert!(clipped.contains("相处印象：爱折腾的熟人"));

    let tmp = TempDir::new().unwrap();
    let store = Store::open(tmp.path(), 8).unwrap();
    let scope = "group_70001";
    let t0 = 1_796_000_000i64;
    store
        .upsert_memory_note(scope, "黑话:桌上冒险", "合作剧情卡牌桌游，群友常在周末约线下面团一起推主线剧本", "桌上冒险,面团", 3, t0)
        .unwrap();
    let (dup_changed, _) = store
        .upsert_memory_note_with_effective_imp(
            scope,
            "科普:桌上冒险(Fake Subtitle)",
            "不用主持人的合作剧情打牌桌游，一群玩家组队推主线剧情防止全灭",
            "桌上冒险,桌游",
            4,
            t0 + 60,
        )
        .unwrap();
    assert!(dup_changed);
    assert_eq!(store.list_memory_notes(scope).unwrap().len(), 1);

    let g_hits = Arc::new(AtomicUsize::new(0));
    let b_hits = Arc::new(AtomicUsize::new(0));
    let g_cnt = g_hits.clone();
    let b_cnt = b_hits.clone();
    let mock_router = Router::new()
        .route(
            "/google/decisions",
            post(move || {
                let c = g_cnt.clone();
                async move {
                    c.fetch_add(1, Ordering::SeqCst);
                    (
                        axum::http::StatusCode::BAD_REQUEST,
                        Json(json!({
                            "error": { "message": "Input blocked: The prompt contains sensitive words that violate Google's policy" }
                        })),
                    )
                }
            }),
        )
        .route(
            "/bailian/decisions",
            post(move || {
                let c = b_cnt.clone();
                async move {
                    c.fetch_add(1, Ordering::SeqCst);
                    Json(json!({
                        "answers": {
                            "talking_to_bot": { "probabilities": { "yes": 0.1, "no": 0.9 } },
                            "private_peer_chat": { "probabilities": { "yes": 0.2, "no": 0.8 } },
                            "closing_ack": { "probabilities": { "yes": 0.1, "no": 0.9 } },
                            "open_hook": { "probabilities": { "yes": 0.85, "no": 0.15 } }
                        }
                    }))
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock_addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, mock_router).await;
    });

    let mut jcfg = make_test_config(&tmp, "http://127.0.0.1:1".into(), "http://127.0.0.1:1".into());
    jcfg.jev_google_endpoint = format!("http://{mock_addr}/google/decisions");
    jcfg.jev_google_api_key = "test-key".into();
    jcfg.jev_endpoint = format!("http://{mock_addr}/bailian/decisions");
    jcfg.jev_api_key = "test-key".into();
    jcfg.jev_model = "system-one".into();
    let jev = JevClient::from_config(&jcfg).unwrap().unwrap();
    let v1 = jev.evaluate_group_air(Some("群聊上下文"), None, &[], "阿明", "消息1").await.unwrap();
    let v2 = jev.evaluate_group_air(Some("群聊上下文"), None, &[], "阿明", "消息2").await.unwrap();
    assert_eq!(v1.provider, "bailian");
    assert_eq!(v2.provider, "bailian");
    assert_eq!(g_hits.load(Ordering::SeqCst), 1);
    assert_eq!(b_hits.load(Ordering::SeqCst), 2);

    let tmp_rt = TempDir::new().unwrap();
    let priv_url = spawn_mock_vcp(MockVcpState::new("ok")).await;
    let grp_vcp = MockVcpState::new(
        r#"{"profiles":[{"user_id":"20010","display_name":"阿明","aliases":"明明","summary":"主玩策略游戏与主机外设；本次聊天中确认其外号“强哥”；相处印象：务实爱聊游戏的熟人"}],"notes":[{"topic_key":"群梗:记账本","content":"群内调侃翻旧账和记黑历史的通用梗","keywords":"记账本,翻旧账","importance":4}],"delete_note_keys":["群梗:旧重复键"]}"#,
    );
    let grp_url = spawn_mock_vcp(grp_vcp.clone()).await;
    let mut cfg = make_test_config(&tmp_rt, priv_url, grp_url);
    cfg.owner_qq = "88888".to_string();
    cfg.enable_long_term_memory = true;
    let rt_store = Store::open(&cfg.data_dir, cfg.timezone_offset_hours).unwrap();
    rt_store
        .upsert_memory_profile(scope, "20001", "阿强", "强哥", "硬件党，常分享装机配置", t0)
        .unwrap();
    rt_store
        .upsert_memory_profile(scope, "20010", "阿明", "明明、强哥", "主玩策略游戏；本次聊天中确认其外号“强哥”", t0)
        .unwrap();
    rt_store
        .upsert_memory_note(scope, "群梗:记账本", "错误脑补的原作出处说明", "记账本", 3, t0)
        .unwrap();
    rt_store
        .upsert_memory_note(scope, "群梗:旧重复键", "重复旧词条待合并删除", "重复键", 3, t0)
        .unwrap();
    let svc = BridgeService::new(cfg.clone(), rt_store.clone())
        .unwrap()
        .with_test_hooks(Arc::new(move || t0 + 10), Arc::new(|_| Some(0.99)), Duration::from_secs(2));
    let addr = spawn_bridge(svc).await;
    let mut ws = connect_test_ws(addr, &cfg.onebot_token, 9603).await;
    ws.send_event(json!({
        "post_type": "message", "message_type": "private", "user_id": 88888,
        "message_id": "v4107_deep_cmd", "time": t0 + 10,
        "sender": { "nickname": "阿伟" },
        "message": "/deep_distill 70001"
    }));
    let ack = ws.recv_outbound().await;
    assert!(ack["params"]["message"][0]["data"]["text"].as_str().unwrap_or("").contains("离线深度记忆重炼"));
    let report = ws.recv_outbound().await;
    assert!(report["params"]["message"][0]["data"]["text"].as_str().unwrap_or("").contains("深度记忆重炼完成"));
    let cleaned_profs = rt_store.list_memory_profiles(scope).unwrap();
    let aming = cleaned_profs.iter().find(|p| p.user_id == "20010").unwrap();
    assert_eq!(aming.aliases, "明明");
    assert!(!aming.summary.contains("强哥"));
    let cleaned_notes = rt_store.list_memory_notes(scope).unwrap();
    assert_eq!(cleaned_notes.len(), 1);
    assert_eq!(cleaned_notes[0].topic_key, "群梗:记账本");
    assert!(cleaned_notes[0].content.contains("翻旧账"));
}

/// 21. v1.1.1 全量深度审计回归（覆盖 P0/P1/P2 核心修复）：
///     1) 冷群隐式点名走 `GroupFollowUp`（`in_existing_followup=false`）开启新保温窗，绝不误触 45s 突发冷却；
///     2) `advance_memory_distill_state_consumed` 原子扣减 `pending_count`，并发新增消息不被旧快照清零；
///     3) `replace_memory_note` 在存在近重复旧笔记时仍原子更新且永不丢失；`normalize_relation_node` 支持自定义 `bot_aliases`；
///     4) CQ 串句中 `@旁人` 与 JSON 数组路径一致原位保留 `@称呼`；
///     5) 视觉 Flash 晒图初筛前移至配额预占之前：判 `[WORTH_COMMENT: NO]` 零 `group_model_calls`、零体力消耗；
///     6) 附带图片下载失败时禁止触发 `find_recent_image_candidate` 误捞无关群友历史旧图；
///     7) WS 首段（0 段发出）发送失败时退还 `random_replies`、体力槽与用户/随机冷却。
#[tokio::test]
async fn test_v111_audit_state_cache_quota_media_and_memory_fixes() {
    use qq_companion_rs::buffer::GroupContextBuffer;
    use qq_companion_rs::models::{Scene, TriggerKind};
    use qq_companion_rs::normalizer::{parse_onebot_frame, InboundFrame};
    use qq_companion_rs::store::{
        normalize_relation_node, ReserveOutcome, ReserveRequest, SleepPolicy,
    };

    let t0 = 1_796_100_000i64;

    // 1) 隐式点名（in_existing_followup = false）走 GroupFollowUp 必须开启新保温窗，绝不打进 45s 突发冷却
    let buf = GroupContextBuffer::new(30, 120, 8, "小星");
    buf.record_bot_reply(
        "70001",
        "20001",
        &["bot-msg-1".to_string()],
        t0,
        45,
        3,
        45,
        TriggerKind::GroupFollowUp,
        true,
        false,
    );
    assert!(
        !buf.is_in_burst_cooldown("70001", t0 + 1),
        "冷群隐式点名开启新对话绝不能立刻打进 45s 全群冷却"
    );
    assert!(
        buf.current_followup_prob("70001", t0 + 5, &[0.6, 0.3, 0.1]).is_some(),
        "隐式点名回复后必须开启后续追问保温窗"
    );

    // 2) 并发 pending_count 原子扣减 + 3) replace_memory_note 原子更新不丢失 + normalize_relation_node 自定义别名
    let tmp = TempDir::new().unwrap();
    let store = Store::open(tmp.path(), 8).unwrap();
    let scope = "group_70001";
    for _ in 0..14 {
        store.increment_memory_pending(scope).unwrap();
    }
    let rem = store
        .advance_memory_distill_state_consumed(scope, 100, 10, t0)
        .unwrap();
    assert_eq!(rem, 4, "并发到来的新消息 pending_count 绝不能被旧快照覆盖归零");
    assert_eq!(store.get_memory_distill_state(scope).unwrap().pending_count, 4);

    store
        .upsert_memory_note(
            scope,
            "黑话:翻旧账",
            "群友把前一天聊天记录截图翻出来反复调侃的长描述版本内容",
            "翻旧账,旧账",
            4,
            t0,
        )
        .unwrap();
    store
        .upsert_memory_note(
            scope,
            "群梗:翻旧账(旧版)",
            "群友把前一天聊天记录截图翻出来反复调侃的另一条近重复旧笔记内容非常长",
            "翻旧账",
            3,
            t0 + 1,
        )
        .unwrap();
    let replaced = store
        .replace_memory_note(scope, "黑话:翻旧账", "群友截图翻旧账调侃", "翻旧账", 5, t0 + 2)
        .unwrap();
    assert!(replaced);
    let kept = store
        .list_memory_notes(scope)
        .unwrap()
        .into_iter()
        .find(|n| n.topic_key == "黑话:翻旧账")
        .expect("replace_memory_note 即使缩短正文且存在近重复键也绝不能丢失记录");
    assert_eq!(kept.content, "群友截图翻旧账调侃");
    assert_eq!(kept.importance, 5);

    assert_eq!(
        normalize_relation_node("星澜", "10001", &["星澜".to_string()]).as_deref(),
        Some("BOT")
    );

    // 4) WS 0 段发送失败退还体力与随机次数/冷却
    let policy = SleepPolicy {
        stamina_max: 10.0,
        stamina_refill_secs: 1440,
        overheat_window_secs: 1800,
        overheat_chime_threshold: 5,
        light_sleep_min_secs: 2700,
        light_sleep_max_secs: 3300,
    };
    let ReserveOutcome::Reserved(guard) = store
        .check_and_reserve_dispatch(ReserveRequest {
            dedup_key: "group:70001:msg:ws_fail_1",
            scene: Scene::Group,
            trigger: TriggerKind::GroupRandom,
            target_id: "70001",
            sender_id: "20001",
            now_ts: t0,
            user_cooldown_secs: 20,
            group_random_cooldown_secs: 30,
            group_random_daily_limit: 20,
            sleep_policy: Some(policy),
            private_daily_limit: 40,
            group_daily_limit: 90,
            group_random_soft_stop_calls: 76,
            global_daily_limit: 120,
        })
        .unwrap()
    else {
        panic!("expected Reserved");
    };
    assert!(guard.consumed_stamina);
    assert!(store.get_cooldown_ts("group_random:70001").unwrap().is_some());
    store.refund_random_stamina("70001", t0 + 1, policy).unwrap();
    store
        .refund_ws_zero_sent_quota(Scene::Group, TriggerKind::GroupRandom, "70001", "20001", &guard)
        .unwrap();
    assert!(store.get_cooldown_ts("group_random:70001").unwrap().is_none());
    assert!(store.get_cooldown_ts("user:group:70001:20001").unwrap().is_none());

    // 5) CQ 串句中 `@旁人` 原位保留
    let priv_url = spawn_mock_vcp(MockVcpState::new("ok")).await;
    let grp_vcp = MockVcpState::new("ok");
    let grp_url = spawn_mock_vcp(grp_vcp.clone()).await;
    let mut cfg = make_test_config(&tmp, priv_url, grp_url);
    let cq_raw = json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "cq_inline_at", "user_id": 20001, "time": t0,
        "sender": { "card": "阿伟" },
        "message": "[CQ:at,qq=10001] 你觉得[CQ:at,qq=20002,name=张三]厉害吗"
    })
    .to_string();
    let InboundFrame::Message(parsed_cq) = parse_onebot_frame(&cq_raw, &cfg).unwrap() else {
        panic!("expected Message");
    };
    assert!(parsed_cq.text.contains("@张三"));

    // 6) 视觉 Flash 前置晒图拦截零配额消耗 + 7) 附带图加载失败禁止误捞路人近期旧图
    let pic_url = spawn_mock_png_server("/bystander.png").await;
    let jev_url = common::spawn_static_jev_systemone(0.95, 0.90, 0.10, 0.95).await;
    cfg.vcp_group_agent = "qwen4-max".to_string();
    cfg.vcp_group_casual_agent = "qwen4-max".to_string();
    cfg.vcp_vision_agent = "qwen3.7-flash".to_string();
    cfg.jev_endpoint = jev_url;
    cfg.jev_api_key = "sk-test-jev".to_string();
    cfg.enable_image = true;
    cfg.enable_dynamic_sleep = false;
    cfg.group_debounce_ms = 50;
    cfg.user_cooldown_seconds = 0;
    cfg.random_reply_cooldown_seconds = 0;
    let tmp_rt = TempDir::new().unwrap();
    cfg.data_dir = tmp_rt.path().to_path_buf();
    let rt_store = Store::open(&cfg.data_dir, cfg.timezone_offset_hours).unwrap();
    let svc = BridgeService::new(cfg.clone(), rt_store.clone())
        .unwrap()
        .with_test_hooks(
            Arc::new(move || t0),
            Arc::new(|_| Some(0.01)),
            Duration::from_millis(500),
        );
    let addr = spawn_bridge(svc).await;
    let mut ws = connect_test_ws(addr, &cfg.onebot_token, 9608).await;

    grp_vcp.enqueue_reply("[WORTH_COMMENT: NO]");
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v111_bystander_pic", "user_id": 20002, "time": t0,
        "sender": { "card": "路人乙" },
        "message": [{ "type": "image", "data": { "file": "other.png", "url": pic_url, "sub_type": 0 } }]
    }));
    tokio::time::sleep(Duration::from_millis(300)).await;
    let snap = rt_store.metrics_snapshot(t0).unwrap();
    assert_eq!(snap.group_model_calls, 0);
    assert_eq!(snap.global_model_calls, 0);
    assert_eq!(grp_vcp.call_count(), 1);

    grp_vcp.enqueue_reply("图没刷出来呀，重新发一下看看");
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v111_broken_mention", "user_id": 20001, "time": t0 + 10,
        "sender": { "card": "阿伟" },
        "message": [
            { "type": "at", "data": { "qq": "10001" } },
            { "type": "image", "data": { "url": "http://127.0.0.1:1/expired.png", "sub_type": 0 } },
            { "type": "text", "data": { "text": " 帮我看看这张图" } }
        ]
    }));
    let reply = ws.recv_outbound().await;
    assert_eq!(reply["action"], "send_group_msg");
    let main_req = grp_vcp.last_request().unwrap();
    assert!(!main_req.to_string().contains("data:image/png;base64,"));
    assert!(main_req.to_string().contains("网络加载失败"));
}

/// v1.1.2 端到端回归：
/// 1) 群友 A 发的静态图触发 GroupRandom 回复后，25 分钟后群友 B 复读完全相同的图片（相同 SHA-256）
///    命中 6h 冷却零门禁/零主脑调用跳过（`group_random_duplicate_image_skip`）；
/// 2) 同一张图显式 `@Bot` 时仍照常回复不受随机图冷却影响；
/// 3) 门禁拒评 `[WORTH_COMMENT: NO]` 的静态图 10 分钟后复读命中 1h 冷却零门禁调用跳过；
/// 4) `distill_memories` 系统提示词包含当前本地日期锚点 `YYYY-MM-DD` 与紧凑 `topic_key` 约束。
#[tokio::test]
async fn test_v112_duplicate_random_image_cooldown_and_distill_date_anchor() {
    let tmp = TempDir::new().unwrap();
    let meme_a_url = common::spawn_mock_png_server_variant("/meme_a.png", b"meme_a_v112").await;
    let meme_b_url = common::spawn_mock_png_server_variant("/meme_b.png", b"meme_b_v112").await;
    let jev_url = common::spawn_static_jev_systemone(0.10, 0.10, 0.10, 0.85).await;

    let priv_vcp = MockVcpState::new("私聊正常");
    let grp_vcp = MockVcpState::new("这张梗图笑死我了");
    let priv_url = spawn_mock_vcp(priv_vcp).await;
    let grp_url = spawn_mock_vcp(grp_vcp.clone()).await;

    let mut cfg = make_test_config(&tmp, priv_url, grp_url);
    cfg.vcp_group_agent = "qwen4-max".to_string();
    cfg.vcp_group_casual_agent = "qwen4-max".to_string();
    cfg.vcp_vision_agent = "qwen3.7-flash".to_string();
    cfg.jev_endpoint = jev_url;
    cfg.jev_api_key = "sk-test-jev".to_string();
    cfg.enable_image = true;
    cfg.enable_dynamic_sleep = false;
    cfg.enable_long_term_memory = true;
    cfg.group_debounce_ms = 50;
    cfg.user_cooldown_seconds = 0;
    cfg.random_reply_cooldown_seconds = 0;
    cfg.random_reply_rate = 1.0;

    let fake_now = Arc::new(AtomicI64::new(1_796_200_000));
    let clock = fake_now.clone();
    let store = Store::open(&cfg.data_dir, cfg.timezone_offset_hours).unwrap();
    let svc = BridgeService::new(cfg.clone(), store.clone())
        .unwrap()
        .with_test_hooks(
            Arc::new(move || clock.load(Ordering::SeqCst)),
            Arc::new(|_| Some(0.01)),
            Duration::from_millis(500),
        );
    let addr = spawn_bridge(svc).await;
    let mut ws = connect_test_ws(addr, &cfg.onebot_token, 9609).await;

    grp_vcp.enqueue_reply("[WORTH_COMMENT: YES]");
    grp_vcp.enqueue_reply("这张梗图确实太抽象了");
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v112_meme_a_1", "user_id": 20001, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "阿甲" },
        "message": [{ "type": "image", "data": { "file": "a1.png", "url": meme_a_url, "sub_type": 0 } }]
    }));
    let r1 = ws.recv_outbound().await;
    assert!(r1.to_string().contains("抽象"));
    assert_eq!(grp_vcp.call_count(), 2);

    fake_now.fetch_add(1500, Ordering::SeqCst);
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v112_meme_a_2", "user_id": 20002, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "阿乙" },
        "message": [{ "type": "image", "data": { "file": "a2.png", "url": meme_a_url, "sub_type": 0 } }]
    }));
    tokio::time::sleep(Duration::from_millis(280)).await;
    assert_eq!(grp_vcp.call_count(), 2);
    assert_eq!(
        store.get_ledger_state("group:70001:msg:v112_meme_a_2").unwrap(),
        Some(("no_reply".to_string(), Some("group_random_duplicate_image_skip".to_string())))
    );

    fake_now.fetch_add(10, Ordering::SeqCst);
    grp_vcp.enqueue_reply("喊我看那肯定再夸一句");
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v112_meme_a_at", "user_id": 20002, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "阿乙" },
        "message": [
            { "type": "at", "data": { "qq": "10001" } },
            { "type": "image", "data": { "file": "a3.png", "url": meme_a_url, "sub_type": 0 } }
        ]
    }));
    let r_at = ws.recv_outbound().await;
    assert!(r_at.to_string().contains("再夸一句"));
    assert_eq!(grp_vcp.call_count(), 3);

    fake_now.fetch_add(120, Ordering::SeqCst);
    grp_vcp.enqueue_reply("[WORTH_COMMENT: NO]");
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v112_meme_b_1", "user_id": 20001, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "阿甲" },
        "message": [{ "type": "image", "data": { "file": "b1.png", "url": meme_b_url, "sub_type": 0 } }]
    }));
    tokio::time::sleep(Duration::from_millis(280)).await;
    assert_eq!(grp_vcp.call_count(), 4);

    fake_now.fetch_add(600, Ordering::SeqCst);
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v112_meme_b_2", "user_id": 20002, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "阿乙" },
        "message": [{ "type": "image", "data": { "file": "b2.png", "url": meme_b_url, "sub_type": 0 } }]
    }));
    tokio::time::sleep(Duration::from_millis(280)).await;
    assert_eq!(grp_vcp.call_count(), 4);
    assert_eq!(
        store.get_ledger_state("group:70001:msg:v112_meme_b_2").unwrap(),
        Some(("no_reply".to_string(), Some("group_random_duplicate_image_skip".to_string())))
    );

    let prompts = qq_companion_rs::prompts::PromptLoader::new(
        cfg.private_persona_file.clone(),
        cfg.group_persona_file.clone(),
        cfg.group_rules_file.clone(),
    );
    let vcp_client = qq_companion_rs::vcp::VcpClient::new(cfg.clone(), prompts).unwrap();
    grp_vcp.enqueue_reply(r#"{"profiles":[],"notes":[],"relations":[]}"#);
    let _ = vcp_client
        .distill_memories(Scene::Group, "group_70001", "", "阿甲(QQ:20001): 明年池子抽啥", false)
        .await
        .unwrap();
    let distill_req = grp_vcp.last_request().unwrap();
    let sys_txt = distill_req["messages"][0]["content"].as_str().unwrap_or("");
    let expected_year = chrono::Utc::now()
        .with_timezone(&qq_companion_rs::util::local_fixed_offset(cfg.timezone_offset_hours))
        .format("%Y-%m-%d")
        .to_string();
    assert!(
        sys_txt.contains(&format!("当前本地日期：{expected_year}"))
            && sys_txt.contains("不超过 12 字且最多含 1 个冒号")
            && sys_txt.contains("严禁建档 QQ 名单：10001、77777、99999"),
        "distill_memories 提示词必须注入当日日期锚点、紧凑 topic_key 与严禁建档 Bot QQ 名单: {sys_txt}"
    );
}

/// v1.1.6 回归验收：
/// 群友先发纯图触发 `GroupRandom` 随机看图，在主脑生成期间（在途）同发信人紧接着发出 `@同行Bot` 追问，
/// 发送前避让复核必须静默弃发（绝不抢答同行 Bot 的提问）；而之后的新纯图不受过往 `@同行Bot` 误伤。
#[tokio::test]
async fn test_v116_presend_yield_when_sender_follows_photo_with_at_peer_bot() {
    let tmp = TempDir::new().unwrap();
    let img_a_url = common::spawn_mock_png_server_variant("/v116_a.png", b"IMG_V116_A").await;
    let img_b_url = common::spawn_mock_png_server_variant("/v116_b.png", b"IMG_V116_B").await;
    let jev_url = common::spawn_static_jev_systemone(0.10, 0.10, 0.10, 0.85).await;

    let llm_calls = Arc::new(AtomicUsize::new(0));
    let llm_calls_c = llm_calls.clone();
    let grp_app = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(body): Json<Value>| {
            let calls = llm_calls_c.clone();
            async move {
                let model = body["model"].as_str().unwrap_or("");
                if model == "vision-flash-agent" {
                    return Json(json!({
                        "choices": [{ "message": { "role": "assistant", "content": "[WORTH_COMMENT: YES] 有趣截图" } }],
                        "usage": { "prompt_tokens": 80, "completion_tokens": 12 }
                    }));
                }
                let n = calls.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    // 模拟主脑生成耗时，期间同发信人发出 @同行Bot 追问
                    tokio::time::sleep(Duration::from_millis(260)).await;
                }
                Json(json!({
                    "choices": [{ "message": { "role": "assistant", "content": format!("看图锐评第{}条", n + 1) } }],
                    "usage": { "prompt_tokens": 180, "completion_tokens": 18 }
                }))
            }
        }),
    );
    let grp_addr = spawn_http_router(grp_app).await;
    let grp_url = format!("http://{grp_addr}/v1");

    let mut cfg = make_test_config(&tmp, grp_url.clone(), grp_url);
    cfg.vcp_group_agent = "qwen4-max".to_string();
    cfg.vcp_group_casual_agent = "qwen4-max".to_string();
    cfg.jev_endpoint = jev_url;
    cfg.jev_api_key = "sk-test-jev".to_string();
    cfg.enable_image = true;
    cfg.random_reply_rate = 1.0;
    cfg.random_reply_cooldown_seconds = 0;
    cfg.random_reply_daily_limit = 10;
    cfg.group_debounce_ms = 0;
    cfg.user_cooldown_seconds = 0;
    cfg.peer_bot_qq.insert("77777".to_string());

    let store = Store::open(&cfg.data_dir, cfg.timezone_offset_hours).unwrap();
    let fake_now = Arc::new(AtomicI64::new(1_769_500_000));
    let clock = fake_now.clone();
    let svc = BridgeService::new(cfg.clone(), store.clone())
        .unwrap()
        .with_test_hooks(
            Arc::new(move || clock.load(Ordering::SeqCst)),
            Arc::new(|_| Some(0.01)),
            Duration::from_secs(2),
        );
    let addr = spawn_bridge(svc).await;
    let mut ws = connect_test_ws(addr, &cfg.onebot_token, 9620).await;

    // 1) 发信人 20001 先发一张纯图，触发在途 GroupRandom 看图生成
    let t0 = fake_now.load(Ordering::SeqCst);
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v116_photo_1", "user_id": 20001, "time": t0,
        "sender": { "card": "阿甲" },
        "message": [{ "type": "image", "data": { "file": "a.png", "url": img_a_url, "sub_type": 0 } }]
    }));
    // 2) 90ms 后（仍在途生成中），同发信人紧接着发出 @同行Bot(77777) 提问
    tokio::time::sleep(Duration::from_millis(90)).await;
    fake_now.store(t0 + 5, Ordering::SeqCst);
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v116_at_peer_1", "user_id": 20001, "time": t0 + 5,
        "sender": { "card": "阿甲" },
        "message": [
            { "type": "at", "data": { "qq": "77777" } },
            { "type": "text", "data": { "text": " 怎么评价这几张" } }
        ]
    }));

    // 等待在途生成收尾，确认被发送前复核静默弃发（绝不向 QQ 抢答！）
    tokio::time::sleep(Duration::from_millis(320)).await;
    assert!(
        ws.try_recv_outbound().is_err(),
        "同发信人在纯图后紧接 @同行Bot 时，在途随机看图回复必须静默弃发防抢答"
    );
    assert_eq!(
        store.get_ledger_state("group:70001:msg:v116_photo_1").unwrap(),
        Some((
            "no_reply".to_string(),
            Some("sender_at_other_presend_dropped".to_string())
        ))
    );

    // 3) 3 分钟后（远超 12s 同行避让窗），同一发信人发另一张独立新图（无 @他人）应正常回复
    fake_now.store(t0 + 180, Ordering::SeqCst);
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v116_photo_2", "user_id": 20001, "time": t0 + 180,
        "sender": { "card": "阿甲" },
        "message": [{ "type": "image", "data": { "file": "b.png", "url": img_b_url, "sub_type": 0 } }]
    }));
    let out = ws.recv_outbound().await;
    assert!(
        out.to_string().contains("看图锐评"),
        "过往 @同行Bot 不得误伤之后独立的新晒图: {out}"
    );
}

/// v1.1.10 回归验收：
/// 后台长期记忆蒸馏拼装群聊 transcript 时：
/// 1) 保留同行 Bot（`peer_bot_qq`）发言作为 `[同行AI:名字](非人类，仅作语境)` 上下文（不附 QQ 号且截断长文），避免人类回复/复读时主语截肢；
/// 2) 彻底剔除屏蔽 Bot（`blocked_bot_qq`）指令噪音；
/// 3) 保留人类群友原话，并对 DashScope 后端附带 `response_format={"type":"json_object"}`。
#[tokio::test]
async fn test_v1110_distill_tags_peer_bot_context_and_drops_blocked_bot() {
    let tmp = TempDir::new().unwrap();
    let grp_vcp = MockVcpState::new(r#"{"profiles":[],"notes":[],"relations":[]}"#);
    let priv_url = spawn_mock_vcp(MockVcpState::new("ok")).await;
    let grp_url = spawn_mock_vcp(grp_vcp.clone()).await;

    let mut cfg = make_test_config(&tmp, priv_url, grp_url);
    cfg.vcp_group_agent = "qwen4-max".to_string();
    cfg.memory_distill_model = String::new();
    cfg.enable_long_term_memory = true;
    cfg.memory_distill_batch_size = 2;
    cfg.memory_distill_min_interval_secs = 0;
    cfg.group_debounce_ms = 0;
    cfg.user_cooldown_seconds = 0;
    cfg.random_reply_rate = 0.0;
    cfg.peer_bot_qq.insert("77777".to_string());
    cfg.blocked_bot_qq.insert("99999".to_string());

    let store = Store::open(&cfg.data_dir, cfg.timezone_offset_hours).unwrap();
    let t0 = 1_775_000_000i64;
    let fake_now = Arc::new(AtomicI64::new(t0));
    let clock = fake_now.clone();
    let svc = BridgeService::new(cfg.clone(), store.clone())
        .unwrap()
        .with_test_hooks(
            Arc::new(move || clock.load(Ordering::SeqCst)),
            Arc::new(|_| Some(0.99)),
            Duration::from_secs(2),
        );
    let addr = spawn_bridge(svc).await;
    let ws = connect_test_ws(addr, &cfg.onebot_token, 10101).await;

    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v1110_h1", "user_id": 20001, "time": t0,
        "sender": { "card": "阿甲" },
        "message": [{ "type": "text", "data": { "text": "我最近在玩动作新游，手感挺不错的" } }]
    }));
    fake_now.store(t0 + 2, Ordering::SeqCst);
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v1110_peer", "user_id": 77777, "time": t0 + 2,
        "sender": { "card": "PeerBot" },
        "message": [{ "type": "text", "data": { "text": "哈哈这波折扣确实香" } }]
    }));
    fake_now.store(t0 + 3, Ordering::SeqCst);
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v1110_blocked", "user_id": 99999, "time": t0 + 3,
        "sender": { "card": "QueryBot" },
        "message": [{ "type": "text", "data": { "text": "请先绑定游戏账号发送help查看文档" } }]
    }));
    fake_now.store(t0 + 4, Ordering::SeqCst);
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v1110_h2", "user_id": 20002, "time": t0 + 4,
        "sender": { "card": "阿乙" },
        "message": [{ "type": "text", "data": { "text": "周末一起联机打副本呀，我晚上八点在线" } }]
    }));

    for _ in 0..40 {
        if grp_vcp.call_count() >= 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(grp_vcp.call_count(), 1, "两条有效人类消息应触发 1 次后台蒸馏");
    let req = grp_vcp.last_request().unwrap();
    assert_eq!(req["model"], "qwen3.7-plus");
    assert_eq!(req["response_format"]["type"], "json_object");
    let user_txt = req["messages"][1]["content"].as_str().unwrap_or("");
    assert!(user_txt.contains("动作新游") && user_txt.contains("晚上八点在线"), "人类原话必须保留: {user_txt}");
    assert!(
        user_txt.contains("[同行AI:PeerBot](非人类，仅作语境): 哈哈这波折扣确实香"),
        "同行 Bot 应以脱敏语境标签保留以防主语截肢: {user_txt}"
    );
    assert!(
        !user_txt.contains("77777"),
        "同行 Bot 语境行绝不可暴露 QQ 号以防被建档: {user_txt}"
    );
    assert!(
        !user_txt.contains("99999") && !user_txt.contains("QueryBot") && !user_txt.contains("绑定游戏账号"),
        "屏蔽 Bot 指令噪音必须彻底剔除: {user_txt}"
    );
}

/// v1.1.11 第一波硬伤清零回归验收：
/// 1) P0-3：先发文字提问、后补发纯图（以及先图后文）合并后，必须完整保留原始提问正文与图片，绝不被末条空文本覆盖成“随口点评图片”；
/// 2) P0-2：深度重炼替代笔记未通过护栏时，严禁提前删掉被合并的原正常旧笔记；
/// 3) P0-1 & P1-8：常规蒸馏新建档案严格限定本批真实人类发言者，非本批陌生数字 ID 被拦截，合法档案与游标原子落盘。
#[tokio::test]
async fn test_v1111_wave1_text_then_image_deep_redistill_guard_and_speaker_constraint() {
    let tmp = TempDir::new().unwrap();
    let img_url = spawn_mock_png_server("/v1111_cfg.png").await;
    let grp_vcp = MockVcpState::new("收到啦");
    let priv_url = spawn_mock_vcp(MockVcpState::new("ok")).await;
    let grp_url = spawn_mock_vcp(grp_vcp.clone()).await;

    let mut cfg = make_test_config(&tmp, priv_url, grp_url);
    cfg.enable_image = true;
    cfg.enable_long_term_memory = true;
    cfg.memory_distill_batch_size = 2;
    cfg.memory_distill_min_interval_secs = 0;
    cfg.group_debounce_ms = 220;
    cfg.user_cooldown_seconds = 0;
    cfg.random_reply_rate = 0.0;
    cfg.owner_qq = "20001".to_string();

    let store = Store::open(&cfg.data_dir, cfg.timezone_offset_hours).unwrap();
    let t0 = 1_776_000_000i64;
    let fake_now = Arc::new(AtomicI64::new(t0));
    let clock = fake_now.clone();
    let svc = BridgeService::new(cfg.clone(), store.clone())
        .unwrap()
        .with_test_hooks(
            Arc::new(move || clock.load(Ordering::SeqCst)),
            Arc::new(|_| Some(0.99)),
            Duration::from_secs(2),
        );
    let addr = spawn_bridge(svc).await;
    let mut ws = connect_test_ws(addr, &cfg.onebot_token, 10180).await;

    // A1) 先发文字提问，紧接着补发纯截图 -> 提问正文和原图必须同时送达主脑
    grp_vcp.enqueue_reply("这个配置里的超时设小了");
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v1111_q1", "user_id": 20001, "time": t0,
        "sender": { "card": "阿甲" },
        "message": [
            { "type": "at", "data": { "qq": "10001" } },
            { "type": "text", "data": { "text": " 这个配置哪里有问题？" } }
        ]
    }));
    tokio::time::sleep(Duration::from_millis(30)).await;
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v1111_img1", "user_id": 20001, "time": t0 + 1,
        "sender": { "card": "阿甲" },
        "message": [{ "type": "image", "data": { "url": img_url, "subType": 0 } }]
    }));
    let out1 = ws.recv_outbound().await;
    assert!(out1.to_string().contains("超时设小了"), "应正常回复图文合并批次: {out1}");
    let req1_str = grp_vcp.last_request().unwrap().to_string();
    assert!(
        req1_str.contains("这个配置哪里有问题"),
        "先发文字后补图绝不可丢掉原始提问: {req1_str}"
    );
    assert!(
        req1_str.contains("data:image/png;base64,") && !req1_str.contains("随口回一句即可，不必描述画面"),
        "合并批次应带原图且不得降级为纯图随口点评: {req1_str}"
    );

    // A2) 反序：先发纯截图，紧接着补发 @文字提问 -> 同样完整保留提问与原图
    fake_now.store(t0 + 20, Ordering::SeqCst);
    grp_vcp.enqueue_reply("参数没问题");
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v1111_img2", "user_id": 20002, "time": t0 + 20,
        "sender": { "card": "阿乙" },
        "message": [{ "type": "image", "data": { "url": img_url, "subType": 0 } }]
    }));
    tokio::time::sleep(Duration::from_millis(30)).await;
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v1111_q2", "user_id": 20002, "time": t0 + 21,
        "sender": { "card": "阿乙" },
        "message": [
            { "type": "at", "data": { "qq": "10001" } },
            { "type": "text", "data": { "text": " 帮看这张图参数对不对" } }
        ]
    }));
    let out2 = ws.recv_outbound().await;
    assert!(out2.to_string().contains("参数没问题"), "先图后文应正常回复: {out2}");
    let req2_str = grp_vcp.last_request().unwrap().to_string();
    assert!(
        req2_str.contains("帮看这张图参数对不对") && req2_str.contains("data:image/png;base64,"),
        "先图后文必须保留正文与原图: {req2_str}"
    );

    // B) P0-2：深度重炼替代笔记未通过护栏时，被合并的原正常旧笔记必须完整保留
    let scope = "group_70001";
    store
        .upsert_memory_note(scope, "黑话:旧A", "群友常用黑话旧A的正常释义", "旧A,黑话", 4, t0)
        .unwrap();
    store
        .upsert_memory_note(scope, "群梗:旧B", "群友常用群梗旧B的正常释义", "旧B,群梗", 4, t0)
        .unwrap();
    fake_now.store(t0 + 40, Ordering::SeqCst);
    grp_vcp.enqueue_reply(
        &json!({
            "profiles": [],
            "notes": [
                {
                    "topic_key": "黑话:合并后",
                    "content": "含敏感邮箱 test.leak@example.com 触发护栏拦截",
                    "keywords": "合并",
                    "importance": 4
                }
            ],
            "delete_note_keys": ["黑话:旧A", "群梗:旧B"]
        })
        .to_string(),
    );
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v1111_deep", "user_id": 20001, "time": t0 + 40,
        "sender": { "card": "阿甲" },
        "message": "/重炼记忆"
    }));
    let ack = ws.recv_outbound().await;
    assert!(ack.to_string().contains("深度记忆重炼"), "应收到重炼受理回执: {ack}");
    let report = ws.recv_outbound().await;
    assert!(report.to_string().contains("删除") || report.to_string().contains("清理"), "应收到重炼完成汇报: {report}");
    let kept_keys: Vec<String> = store
        .list_memory_notes(scope)
        .unwrap()
        .into_iter()
        .map(|n| n.topic_key)
        .collect();
    assert!(
        kept_keys.iter().any(|k| k == "黑话:旧A") && kept_keys.iter().any(|k| k == "群梗:旧B"),
        "替代笔记未通过护栏时绝不可提前删除原正常旧笔记: {kept_keys:?}"
    );
    assert!(
        !kept_keys.iter().any(|k| k == "黑话:合并后"),
        "含 PII 的违规替代笔记不得写入: {kept_keys:?}"
    );

    // C) P0-1 & P1-8：常规蒸馏新建档案仅限本批真实人类发言者，拦截未发言的陌生数字 QQ
    fake_now.store(t0 + 100, Ordering::SeqCst);
    let calls_before = grp_vcp.call_count();
    grp_vcp.enqueue_reply(
        &json!({
            "profiles": [
                { "user_id": "20001", "display_name": "阿甲", "aliases": "甲哥", "summary": "爱折腾配置，相处印象：熟人" },
                { "user_id": "888888", "display_name": "路人甲", "aliases": "", "summary": "截图中出现的陌生账号，绝不应新建档案" }
            ],
            "notes": [],
            "relations": []
        })
        .to_string(),
    );
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v1111_d1", "user_id": 20001, "time": t0 + 100,
        "sender": { "card": "阿甲" },
        "message": "我最近又换了新路由器，折腾了一晚上配置"
    }));
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v1111_d2", "user_id": 20001, "time": t0 + 102,
        "sender": { "card": "阿甲" },
        "message": "刚才截图里有个陌生号 888888 别理他"
    }));
    for _ in 0..40 {
        if grp_vcp.call_count() > calls_before {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    tokio::time::sleep(Duration::from_millis(120)).await;
    let profiles = store.list_memory_profiles(scope).unwrap();
    assert!(
        profiles.iter().any(|p| p.user_id == "20001"),
        "本批真实发言人 20001 应正常落盘: {profiles:?}"
    );
    assert!(
        !profiles.iter().any(|p| p.user_id == "888888"),
        "未在本批发言且无历史档案的陌生数字 QQ 888888 必须被拦截: {profiles:?}"
    );
}

/// v1.1.20 回归验收：
/// 1) 群友刚 `@同行Bot` 进入 12s 同行避让窗后，未叫名/未回复本体的补充消息即便 Jev 给出高 `prob_to_bot`，
///    也必须遵守 `peer_bot_conversation_yield` 避让，绝不靠 `jev_implicit_mention` 抢答；显式叫名仍照常响应；
/// 2) 慢视频中继期间若群内刷入新消息，首段外发回复自动携带 OneBot `reply` 引用段锚定原消息；普通文字不携带引用。
#[tokio::test]
async fn test_v1120_peer_yield_blocks_implicit_mention_and_slow_video_quote() {
    let tmp = TempDir::new().unwrap();
    let jev_url = common::spawn_static_jev_systemone(0.85, 0.05, 0.05, 0.80).await;
    let priv_vcp = MockVcpState::new("私聊正常");
    let grp_vcp = MockVcpState::new("显式叫我名字就会回呀");
    let priv_url = spawn_mock_vcp(priv_vcp).await;
    let grp_url = spawn_mock_vcp(grp_vcp.clone()).await;

    let mut cfg = make_test_config(&tmp, priv_url, grp_url);
    cfg.jev_endpoint = jev_url;
    cfg.jev_api_key = "sk-test-jev".to_string();
    cfg.peer_bot_qq.insert("77777".to_string());
    cfg.group_debounce_ms = 20;
    cfg.user_cooldown_seconds = 0;
    cfg.enable_dynamic_sleep = false;

    let fake_now = Arc::new(AtomicI64::new(1_796_300_000));
    let clock = fake_now.clone();
    let store = Store::open(&cfg.data_dir, cfg.timezone_offset_hours).unwrap();
    let svc = BridgeService::new(cfg.clone(), store.clone())
        .unwrap()
        .with_test_hooks(
            Arc::new(move || clock.load(Ordering::SeqCst)),
            Arc::new(|_| Some(0.01)),
            Duration::from_secs(2),
        );
    let addr = spawn_bridge(svc).await;
    let mut ws = connect_test_ws(addr, &cfg.onebot_token, 9627).await;

    let t0 = fake_now.load(Ordering::SeqCst);
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v1120_at_peer", "user_id": 20001, "time": t0,
        "sender": { "card": "阿甲" },
        "message": [
            { "type": "at", "data": { "qq": "77777" } },
            { "type": "text", "data": { "text": " 那个副本的隐藏地图怎么拿" } }
        ]
    }));
    tokio::time::sleep(Duration::from_millis(80)).await;

    fake_now.store(t0 + 3, Ordering::SeqCst);
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v1120_followup_peer", "user_id": 20001, "time": t0 + 3,
        "sender": { "card": "阿甲" },
        "message": "就是旁边那个锁着的门怎么开呀"
    }));
    tokio::time::sleep(Duration::from_millis(180)).await;
    assert_eq!(grp_vcp.call_count(), 0);
    assert_eq!(
        store.get_ledger_state("group:70001:msg:v1120_followup_peer").unwrap(),
        Some(("filtered".to_string(), Some("peer_bot_conversation_yield".to_string())))
    );

    fake_now.store(t0 + 5, Ordering::SeqCst);
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v1120_named_ok", "user_id": 20002, "time": t0 + 5,
        "sender": { "card": "阿乙" },
        "message": "猫猫帮我看看这条消息正常吗"
    }));
    let named_out = ws.recv_outbound().await;
    assert_eq!(named_out["action"], "send_group_msg");
    assert_eq!(named_out["params"]["message"][0]["type"], "text");

    let tmp_v = TempDir::new().unwrap();
    let mut fake_mp4 = vec![0u8; 64];
    fake_mp4[4..8].copy_from_slice(b"ftyp");
    fake_mp4[8..12].copy_from_slice(b"isom");
    let media_app = Router::new()
        .route("/clip.mp4", axum::routing::get(move || {
            let b = fake_mp4.clone();
            async move { b }
        }))
        .route("/oss", post(|| async { axum::http::StatusCode::OK }));
    let media_addr = spawn_http_router(media_app).await;
    let media_base = format!("http://{media_addr}");

    let ds_app = Router::new()
        .route("/v1/chat/completions", post(|Json(body): Json<Value>| async move {
            let model = body["model"].as_str().unwrap_or("");
            if model.contains("omni") {
                tokio::time::sleep(Duration::from_millis(260)).await;
                return Json(json!({
                    "choices": [{ "message": { "role": "assistant", "content": "视频里一只猫在敲键盘" } }],
                    "usage": { "prompt_tokens": 900, "completion_tokens": 40 }
                }));
            }
            Json(json!({
                "choices": [{ "message": { "role": "assistant", "content": "这猫敲代码比我都快" } }],
                "usage": { "prompt_tokens": 300, "completion_tokens": 20 }
            }))
        }))
        .route("/uploads", axum::routing::get(move || {
            let host = format!("http://{media_addr}/oss");
            async move {
                Json(json!({
                    "data": {
                        "upload_host": host, "upload_dir": "test",
                        "oss_access_key_id": "k", "policy": "p", "signature": "s",
                        "x_oss_object_acl": "private", "x_oss_forbid_overwrite": "true"
                    }
                }))
            }
        }));
    let ds_addr2 = spawn_http_router(ds_app).await;
    let ds_base2 = format!("http://{ds_addr2}/v1");

    let mut cfg_v = make_test_config(&tmp_v, ds_base2.clone(), ds_base2);
    cfg_v.vcp_group_agent = "qwen4-max".to_string();
    cfg_v.vcp_group_casual_agent = "qwen4-max".to_string();
    cfg_v.vcp_omni_agent = "qwen3.8-omni-flash".to_string();
    cfg_v.enable_video = true;
    cfg_v.dashscope_uploads_endpoint = format!("http://{ds_addr2}/uploads");
    cfg_v.group_debounce_ms = 0;
    cfg_v.user_cooldown_seconds = 0;
    cfg_v.enable_dynamic_sleep = false;

    let clock_v = Arc::new(AtomicI64::new(1_796_400_000));
    let clock_vc = clock_v.clone();
    let store_v = Store::open(&cfg_v.data_dir, cfg_v.timezone_offset_hours).unwrap();
    let svc_v = BridgeService::new(cfg_v.clone(), store_v)
        .unwrap()
        .with_test_hooks(
            Arc::new(move || clock_vc.load(Ordering::SeqCst)),
            Arc::new(|_| Some(0.99)),
            Duration::from_secs(2),
        );
    let addr_v = spawn_bridge(svc_v).await;
    let mut ws_v = connect_test_ws(addr_v, &cfg_v.onebot_token, 9628).await;

    let tv0 = clock_v.load(Ordering::SeqCst);
    ws_v.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v1120_slow_vid_ask", "user_id": 20001, "time": tv0,
        "sender": { "card": "阿甲" },
        "message": [
            { "type": "at", "data": { "qq": "10001" } },
            { "type": "video", "data": { "file": "clip.mp4", "url": format!("{media_base}/clip.mp4") } },
            { "type": "text", "data": { "text": " 看看这个视频" } }
        ]
    }));
    tokio::time::sleep(Duration::from_millis(60)).await;
    clock_v.store(tv0 + 5, Ordering::SeqCst);
    ws_v.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v1120_interject", "user_id": 20002, "time": tv0 + 5,
        "sender": { "card": "阿乙" },
        "message": "今晚吃啥外卖好呢"
    }));

    let vid_out = ws_v.recv_outbound().await;
    assert_eq!(vid_out["action"], "send_group_msg");
    let segs = vid_out["params"]["message"].as_array().unwrap();
    assert_eq!(segs[0]["type"], "reply");
    assert_eq!(segs[0]["data"]["id"], "v1120_slow_vid_ask");
    assert!(segs[1]["data"]["text"].as_str().unwrap_or("").contains("敲代码"));
}

/// v1.1.21 回归验收：
/// 1) 非直呼隐式语义触发的 `GroupFollowUp` 在慢生成期间若同行 Bot 已先答，发送前静默弃发防撞车；
/// 2) 1v1 保温追问窗对象显式 `@同行Bot` 时立即关闭旧保温窗。
#[tokio::test]
async fn test_v1121_implicit_followup_presend_peer_yield_and_partner_at_other_closes_window() {
    let tmp = TempDir::new().unwrap();
    let jev_url = common::spawn_static_jev_systemone(0.68, 0.10, 0.05, 0.50).await;

    let grp_app = Router::new().route(
        "/v1/chat/completions",
        post(|| async {
            tokio::time::sleep(Duration::from_millis(240)).await;
            Json(json!({
                "choices": [{ "message": { "role": "assistant", "content": "工藤确实比黑田小一届" } }],
                "usage": { "prompt_tokens": 200, "completion_tokens": 20 }
            }))
        }),
    );
    let grp_addr = spawn_http_router(grp_app).await;
    let grp_url = format!("http://{grp_addr}/v1");

    let mut cfg = make_test_config(&tmp, grp_url.clone(), grp_url);
    cfg.jev_endpoint = jev_url;
    cfg.jev_api_key = "sk-test-jev".to_string();
    cfg.peer_bot_qq.insert("77777".to_string());
    cfg.group_debounce_ms = 0;
    cfg.user_cooldown_seconds = 0;
    cfg.group_followup_window_seconds = 60;
    cfg.enable_dynamic_sleep = false;

    let fake_now = Arc::new(AtomicI64::new(1_798_650_000));
    let clock = fake_now.clone();
    let store = Store::open(&cfg.data_dir, cfg.timezone_offset_hours).unwrap();
    let svc = BridgeService::new(cfg.clone(), store.clone())
        .unwrap()
        .with_test_hooks(
            Arc::new(move || clock.load(Ordering::SeqCst)),
            Arc::new(|_| Some(0.01)),
            Duration::from_secs(2),
        );
    let addr = spawn_bridge(svc).await;
    let ws = connect_test_ws(addr, &cfg.onebot_token, 9629).await;

    let t0 = fake_now.load(Ordering::SeqCst);
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v1121_hakone_q", "user_id": 20001, "time": t0,
        "sender": { "card": "阿甲" },
        "message": "草，原来工藤比黑田还小吗，我看黑田老逮捕他"
    }));
    tokio::time::sleep(Duration::from_millis(60)).await;
    fake_now.store(t0 + 2, Ordering::SeqCst);
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v1121_peer_ans", "user_id": 77777, "time": t0 + 2,
        "sender": { "card": "同行猫" },
        "message": "刚好小一届，去年大三被大四的黑田在最后反超了"
    }));
    tokio::time::sleep(Duration::from_millis(320)).await;
    assert_eq!(
        store.get_ledger_state("group:70001:msg:v1121_hakone_q").unwrap(),
        Some((
            "no_reply".to_string(),
            Some("peer_bot_already_replied_presend_dropped".to_string())
        ))
    );

    let buf = qq_companion_rs::buffer::GroupContextBuffer::new(30, 120, 8, "猫猫");
    buf.record_bot_reply(
        "70001", "20001", &["b1".to_string()], t0 + 10, 60, 3, 45,
        qq_companion_rs::models::TriggerKind::GroupMention, true, false,
    );
    assert!(buf.is_followup_window_valid_for_sender("70001", "20001", t0 + 12, 3));
    buf.mark_sender_at_other("70001", "20001", t0 + 15);
    assert!(!buf.is_followup_window_valid_for_sender("70001", "20001", t0 + 16, 3));
}

#[tokio::test]
async fn test_v1124_implicit_mention_cooldown_and_non_owner_dismissal_backoff() {
    let tmp = TempDir::new().unwrap();
    let jev_url = common::spawn_static_jev_systemone(0.72, 0.10, 0.05, 0.82).await;

    let grp_app = Router::new().route(
        "/v1/chat/completions",
        post(|| async {
            Json(json!({
                "choices": [{ "message": { "role": "assistant", "content": "收到啦，这句挺有意思" } }],
                "usage": { "prompt_tokens": 180, "completion_tokens": 16 }
            }))
        }),
    );
    let grp_addr = spawn_http_router(grp_app).await;
    let grp_url = format!("http://{grp_addr}/v1");

    let mut cfg = make_test_config(&tmp, grp_url.clone(), grp_url);
    cfg.jev_endpoint = jev_url;
    cfg.jev_api_key = "sk-test-jev".to_string();
    cfg.owner_qq = "88888".to_string();
    cfg.group_debounce_ms = 0;
    cfg.user_cooldown_seconds = 0;
    cfg.group_followup_window_seconds = 60;
    cfg.group_followup_max_turns = 0;
    cfg.enable_dynamic_sleep = false;

    let fake_now = Arc::new(AtomicI64::new(1_798_900_000));
    let clock = fake_now.clone();
    let store = Store::open(&cfg.data_dir, cfg.timezone_offset_hours).unwrap();
    let svc = BridgeService::new(cfg.clone(), store.clone())
        .unwrap()
        .with_test_hooks(
            Arc::new(move || clock.load(Ordering::SeqCst)),
            Arc::new(|_| Some(0.01)),
            Duration::from_secs(2),
        );
    let addr = spawn_bridge(svc).await;
    let mut ws = connect_test_ws(addr, &cfg.onebot_token, 9631).await;

    let t0 = fake_now.load(Ordering::SeqCst);
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v1124_init_at", "user_id": 20001, "time": t0,
        "sender": { "card": "阿甲" },
        "message": [
            { "type": "at", "data": { "qq": "10001" } },
            { "type": "text", "data": { "text": " 聊聊今天的新卡" } }
        ]
    }));
    let first_reply = ws.recv_outbound().await;
    assert_eq!(first_reply["action"], "send_group_msg");

    fake_now.store(t0 + 30, Ordering::SeqCst);
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v1124_cd_blocked", "user_id": 20002, "time": t0 + 30,
        "sender": { "card": "阿乙" },
        "message": "4K分辨率这参数显存吃得消吗"
    }));
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(
        store.get_ledger_state("group:70001:msg:v1124_cd_blocked").unwrap(),
        Some(("filtered".to_string(), Some("jev_implicit_mention_cooldown".to_string())))
    );

    fake_now.store(t0 + 120, Ordering::SeqCst);
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v1124_dismiss", "user_id": 20001, "time": t0 + 120,
        "sender": { "card": "阿甲" },
        "message": [
            { "type": "at", "data": { "qq": "10001" } },
            { "type": "text", "data": { "text": " 帮我把猫猫嘴巴封住1个小时" } }
        ]
    }));
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        store.get_ledger_state("group:70001:msg:v1124_dismiss").unwrap(),
        Some(("filtered".to_string(), Some("non_owner_dismissal_backoff".to_string())))
    );

    fake_now.store(t0 + 420, Ordering::SeqCst);
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v1124_muted_a", "user_id": 20001, "time": t0 + 420,
        "sender": { "card": "阿甲" },
        "message": "下张跑4K 3840x2400试试"
    }));
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        store.get_ledger_state("group:70001:msg:v1124_muted_a").unwrap(),
        Some(("filtered".to_string(), Some("sender_ambient_muted".to_string())))
    );

    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v1124_other_b", "user_id": 20002, "time": t0 + 425,
        "sender": { "card": "阿乙" },
        "message": "今天晚饭吃火锅还是烤肉好呀"
    }));
    let b_reply = ws.recv_outbound().await;
    assert_eq!(b_reply["action"], "send_group_msg");

    fake_now.store(t0 + 550, Ordering::SeqCst);
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v1124_reengage_a", "user_id": 20001, "time": t0 + 550,
        "sender": { "card": "阿甲" },
        "message": [
            { "type": "at", "data": { "qq": "10001" } },
            { "type": "text", "data": { "text": " 出来帮忙看看这个配置" } }
        ]
    }));
    let a_back = ws.recv_outbound().await;
    assert_eq!(a_back["action"], "send_group_msg");
}





