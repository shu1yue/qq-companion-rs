mod common;

use axum::http::{header, HeaderMap, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use common::{
    connect_test_ws, jev_systemone_response, make_test_config, spawn_bridge, spawn_http_router,
    spawn_mock_vcp, MockVcpState,
};
use qq_companion_rs::config::CacheMode;
use qq_companion_rs::jev::JevClient;
use qq_companion_rs::net::SafeHttpClient;
use qq_companion_rs::service::BridgeService;
use qq_companion_rs::store::{SleepPolicy, Store};
use rusqlite::Connection;
use serde_json::json;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tempfile::TempDir;

/// 1. v4.6.1 冷升级迁移 v3 + 冷启动锚定（绝不折叠历史旧账）+ 正交胶囊折叠不覆写人物档案 + 折叠完成即刻刷新 Layer 1
#[tokio::test]
async fn test_v461_cold_upgrade_migration_v3_anchoring_and_orthogonal_episode_fold() {
    let tmp = TempDir::new().unwrap();
    let priv_vcp = MockVcpState::new("私聊回复");
    let grp_vcp = MockVcpState::new("群聊回复");
    let priv_url = spawn_mock_vcp(priv_vcp).await;
    let grp_url = spawn_mock_vcp(grp_vcp.clone()).await;

    let mut cfg = make_test_config(&tmp, priv_url, grp_url);
    cfg.vcp_group_agent = "qwen4-max".to_string();
    cfg.vcp_group_casual_agent = "qwen4-max".to_string();
    cfg.enable_long_term_memory = true;
    cfg.memory_distill_batch_size = 999;
    cfg.group_window_min = 6;
    cfg.group_window_max = 10;
    cfg.bot_self_memory_min = 4;
    cfg.bot_self_memory_max = 8;
    cfg.episode_active_hours = 72;
    cfg.episode_min_keep = 4;
    cfg.user_cooldown_seconds = 0;
    cfg.group_daily_limit = 30;
    cfg.model_call_daily_limit = 50;

    let base_ts = 1_771_000_000i64;
    {
        // 先打开一次建表，再故意模拟 v4.6.0 升级前现场：25 条历史群聊（含 5 条同秒机器人发言），
        // 清空 bot_self_messages 与 group_context_state，且将 user_version 降回 2
        let pre_store = Store::open(&cfg.data_dir, cfg.timezone_offset_hours).unwrap();
        pre_store
            .upsert_memory_profile("group_70001", "20001", "阿伟", "伟哥", "原本的长期人物档案", base_ts)
            .unwrap();
        for i in 1..=25i64 {
            let is_bot = i % 5 == 0;
            // 故意给相同时间戳，验证 recent_msg_id 边界去重不依赖时间戳
            pre_store
                .append_group_recent_message(
                    "70001",
                    &format!("hist_{i}"),
                    if is_bot { &cfg.bot_qq } else { "20001" },
                    if is_bot { "我自己" } else { "阿伟" },
                    base_ts,
                    &format!("历史第{i}条聊天内容"),
                    is_bot,
                    300,
                )
                .unwrap();
        }
        drop(pre_store);

        let db_path = cfg.data_dir.join("bridge_state.db");
        let conn = Connection::open(&db_path).unwrap();
        conn.execute("DELETE FROM bot_self_messages", []).unwrap();
        conn.execute("DELETE FROM group_context_state", []).unwrap();
        conn.execute("PRAGMA user_version = 2", []).unwrap();
    }

    // 触发 v4.6.1 Schema v3 迁移：必须自动回填 bot_self_messages 且写满 recent_msg_id > 0
    let store = Store::open(&cfg.data_dir, cfg.timezone_offset_hours).unwrap();
    let migrated_ver: i64 = {
        let db_path = cfg.data_dir.join("bridge_state.db");
        let conn = Connection::open(&db_path).unwrap();
        conn.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap()
    };
    assert!(migrated_ver >= 5, "SQLite Schema 应自动升级至最新 v5+, actual={migrated_ver}");
    let backfilled_self = store
        .list_bot_self_messages_asc("70001", None, 20)
        .unwrap();
    assert_eq!(backfilled_self.len(), 5, "v3 迁移必须将历史 is_bot_self=1 发言全量回填至 bot_self_messages");

    // 启动 BridgeService：冷启动热窗必须立即锚定 group_context_state（保留最后 6 条：id 20..=25）
    let fake_now = Arc::new(AtomicI64::new(base_ts + 10));
    let clock = fake_now.clone();
    let svc = BridgeService::new(cfg.clone(), store.clone())
        .unwrap()
        .with_test_hooks(
            Arc::new(move || clock.load(Ordering::SeqCst)),
            Arc::new(|_| Some(0.99)),
            Duration::from_secs(2),
        );
    let addr = spawn_bridge(svc).await;
    let mut ws = connect_test_ws(addr, &cfg.onebot_token, 9101).await;

    let anchored = store.get_context_state("group_70001").unwrap();
    assert_eq!(anchored.window_start_id, 20, "冷启动应将 window_start_id 锚定到热窗最老一条 (20)");
    assert_eq!(anchored.episode_cursor_id, 19, "冷启动应将 episode_cursor_id 锚定到 19，绝不把 1..=19 陈年旧账全折一遍");

    // 灌入 5 条新消息（热窗 6 + 5 = 11 > 10）触发首次分块裁切：溢出段只能是 20..=24，绝不能包含 1..=19
    grp_vcp.enqueue_reply(
        r#"{"episode":{"summary":"大家刚聊了显卡超频与降温方案","keywords":"超频,降温"},"profiles":[{"user_id":"20001","display_name":"被篡改","aliases":"","summary":"不应写入的覆写档案"}]}"#,
    );
    for i in 1..=5 {
        fake_now.fetch_add(3, Ordering::SeqCst);
        ws.send_event(json!({
            "post_type": "message", "message_type": "group", "group_id": 70001,
            "message_id": format!("new_push_{i}"), "user_id": 20001, "time": fake_now.load(Ordering::SeqCst),
            "sender": { "card": "阿伟" },
            "message": format!("新消息第{i}句，显卡超频降温效果不错")
        }));
        tokio::time::sleep(Duration::from_millis(12)).await;
    }
    tokio::time::sleep(Duration::from_millis(260)).await;

    let fold_req = grp_vcp
        .all_requests()
        .into_iter()
        .find(|r| r["user"].as_str() == Some("group_70001_episode_fold"))
        .expect("应触发 1 次溢出胶囊折叠");
    let fold_user_prompt = fold_req["messages"][1]["content"].as_str().unwrap();
    assert!(
        !fold_user_prompt.contains("历史第1条聊天内容") && !fold_user_prompt.contains("历史第19条聊天内容"),
        "冷启动锚定后绝不能折叠 1..=19 的历史旧账: {fold_user_prompt}"
    );
    assert!(
        fold_user_prompt.contains("历史第20条聊天内容") && fold_user_prompt.contains("历史第24条聊天内容"),
        "溢出折叠应精准覆盖 20..=24 溢出段: {fold_user_prompt}"
    );
    assert!(
        !fold_user_prompt.contains("已有群友档案参考"),
        "episode_fold 职责正交，不应再喂入全量人物档案"
    );

    // 验证长期档案未被 episode_fold 污染覆写
    let profiles = store.list_memory_profiles("group_70001").unwrap();
    assert_eq!(profiles[0].summary, "原本的长期人物档案");

    // 紧接着 @ 机器人：即使 Layer 1 此前未重启，胶囊落盘后 force_refresh=true 必须让本轮立即可见新胶囊！
    fake_now.fetch_add(5, Ordering::SeqCst);
    grp_vcp.enqueue_reply("记着呢，超频降温那茬");
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "check_fresh_l1", "user_id": 20001, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "阿伟" },
        "message": [
            { "type": "at", "data": { "qq": "10001" } },
            { "type": "text", "data": { "text": " 刚才聊啥了" } }
        ]
    }));
    let _ = ws.recv_outbound().await;

    let chat_req = grp_vcp
        .all_requests()
        .into_iter()
        .rev()
        .find(|r| r["user"].as_str() == Some("group_70001"))
        .unwrap();
    let sys_txt = chat_req["messages"][0]["content"].as_str().unwrap();
    let l1_part = sys_txt.split("【近期群聊上下文").next().unwrap();
    assert!(
        l1_part.contains("大家刚聊了显卡超频与降温方案"),
        "胶囊折叠落盘后必须标记 force_refresh=true，让下一轮热态 Layer 1 立刻可见新胶囊: {l1_part}"
    );
    // 验证基于 recent_msg_id 的去重：热窗起点是 25，id=25 的自身发言仍在热窗内，不应重复出现在 Layer 1，而 id=20 在热窗外应出现
    assert!(
        l1_part.contains("历史第20条聊天内容") && !l1_part.contains("历史第25条聊天内容"),
        "bot_self_messages 必须按 recent_msg_id < window_start_id 精确去重（即使同秒！）: {l1_part}"
    );
}

/// 2. CACHE_MODE=explicit 精确断点校验：群聊仅 Layer 0/1 挂断点（Layer 2 不挂）；私聊挂在 system + private_history 末轮
#[tokio::test]
async fn test_v461_explicit_cache_breakpoints_group_and_private() {
    let tmp = TempDir::new().unwrap();
    let priv_vcp = MockVcpState::new("私聊回复");
    let grp_vcp = MockVcpState::new("群聊回复");
    let priv_url = spawn_mock_vcp(priv_vcp.clone()).await;
    let grp_url = spawn_mock_vcp(grp_vcp.clone()).await;

    let mut cfg = make_test_config(&tmp, priv_url, grp_url);
    cfg.vcp_private_agent = "qwen4-max".to_string();
    cfg.vcp_group_agent = "qwen4-max".to_string();
    cfg.vcp_group_casual_agent = "qwen4-max".to_string();
    cfg.cache_mode = CacheMode::Explicit;
    cfg.enable_long_term_memory = true;
    cfg.memory_distill_batch_size = 999;
    cfg.user_cooldown_seconds = 0;

    let store = Store::open(&cfg.data_dir, cfg.timezone_offset_hours).unwrap();
    let fake_now = Arc::new(AtomicI64::new(1_771_100_000));
    store
        .upsert_memory_profile("group_70001", "20001", "阿伟", "伟哥", "爱打游戏", 1_771_100_000)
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
    let mut ws = connect_test_ws(addr, &cfg.onebot_token, 9201).await;

    // A) 群聊显式缓存断点：Layer 0 + Layer 1 挂 ephemeral，Layer 2（近期群聊上下文+动态区）绝不挂！
    grp_vcp.enqueue_reply("收到啦");
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "exp_g1", "user_id": 20001, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "阿伟" },
        "message": [
            { "type": "at", "data": { "qq": "10001" } },
            { "type": "text", "data": { "text": " 晚上打两把吗" } }
        ]
    }));
    let _ = ws.recv_outbound().await;

    let g_req = grp_vcp.last_request().unwrap();
    let g_sys = g_req["messages"][0]["content"].as_array().unwrap();
    assert_eq!(g_sys.len(), 3, "有 Layer 1 时群聊显式缓存应为 3 段: {g_sys:?}");
    assert_eq!(g_sys[0]["cache_control"]["type"], "ephemeral");
    assert_eq!(g_sys[1]["cache_control"]["type"], "ephemeral");
    assert!(
        g_sys[2].get("cache_control").is_none(),
        "群聊 Layer 2 含每轮变动时间戳与热窗，绝不能挂 cache_control 白交 125% 写入费: {g_sys:?}"
    );

    // B) 私聊两轮：第 2 轮带 private_history 时，system 与历史末轮均应挂 cache_control.ephemeral
    for round in 1..=2 {
        fake_now.fetch_add(10, Ordering::SeqCst);
        priv_vcp.enqueue_reply(&format!("私聊第{round}轮回复"));
        ws.send_event(json!({
            "post_type": "message", "message_type": "private",
            "message_id": format!("exp_p{round}"), "user_id": 88888,
            "time": fake_now.load(Ordering::SeqCst),
            "sender": { "nickname": "阿明" },
            "message": format!("私聊第{round}句")
        }));
        let _ = ws.recv_outbound().await;
    }

    let p_req = priv_vcp.last_request().unwrap();
    let msgs = p_req["messages"].as_array().unwrap();
    assert_eq!(msgs[0]["content"][0]["cache_control"]["type"], "ephemeral");
    let last_hist = &msgs[msgs.len() - 2];
    assert_eq!(last_hist["role"], "assistant");
    assert_eq!(
        last_hist["content"][0]["cache_control"]["type"], "ephemeral",
        "私聊显式缓存必须在 private_history 末轮挂第二道 cache_control 断点: {last_hist}"
    );
}

/// 3. @同行 AI（带 data.name）触发 12s 避让 + 纯转发卡片不误唤醒 + 发送前深睡清空缓存且退还随机体力
#[tokio::test]
async fn test_v461_peer_bot_at_yield_pure_forward_guard_and_presend_sleep_refund() {
    let vcp_app = Router::new().route(
        "/v1/chat/completions",
        post(|| async {
            tokio::time::sleep(Duration::from_millis(200)).await;
            (
                StatusCode::OK,
                Json(json!({
                    "choices": [{ "index": 0, "message": { "role": "assistant", "content": "不该发出的随机回复" } }],
                    "usage": { "prompt_tokens": 50, "completion_tokens": 12 }
                })),
            )
        }),
    );
    let vcp_addr = spawn_http_router(vcp_app).await;
    let vcp_url = format!("http://{vcp_addr}/v1");

    let tmp = TempDir::new().unwrap();
    let mut cfg = make_test_config(&tmp, vcp_url.clone(), vcp_url);
    cfg.peer_bot_qq.insert("99999".to_string());
    cfg.enable_dynamic_sleep = true;
    cfg.stamina_max = 10;
    cfg.user_cooldown_seconds = 0;
    cfg.random_reply_cooldown_seconds = 0;

    let store = Store::open(&cfg.data_dir, cfg.timezone_offset_hours).unwrap();
    let fake_now = Arc::new(AtomicI64::new(1_771_200_000));
    let clock = fake_now.clone();
    let svc = BridgeService::new(cfg.clone(), store.clone())
        .unwrap()
        .with_test_hooks(
            Arc::new(move || clock.load(Ordering::SeqCst)),
            Arc::new(|_| Some(0.01)),
            Duration::from_secs(2),
        );
    let addr = spawn_bridge(svc).await;
    let mut ws = connect_test_ws(addr, &cfg.onebot_token, 9301).await;

    // A) @同行 AI（带 data.name，不再只依赖 <@99999>）应激活 12s peer yield，紧接着普通发言被避让拦截
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "at_peer_named", "user_id": 20001, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "阿伟" },
        "message": [
            { "type": "at", "data": { "qq": "99999", "name": "BotB" } },
            { "type": "text", "data": { "text": " 帮我算个题" } }
        ]
    }));
    tokio::time::sleep(Duration::from_millis(40)).await;
    fake_now.fetch_add(3, Ordering::SeqCst);
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "during_yield", "user_id": 20002, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "小林" },
        "message": "我也看看这题怎么算"
    }));
    tokio::time::sleep(Duration::from_millis(80)).await;
    let yield_rec = store.get_ledger_record("group:70001:msg:during_yield").unwrap().unwrap();
    assert_eq!(yield_rec.state, "filtered", "@同行AI 后 12s 内普通消息应命中 peer yield 避让");

    // B) 过了 15s 后发纯转发卡片（内含机器人名字），绝不误触发 name_matched 唤醒
    fake_now.fetch_add(15, Ordering::SeqCst);
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "pure_fwd_mention", "user_id": 20001, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "阿伟" },
        "message": [{
            "type": "forward",
            "data": {
                "id": "fwd-99",
                "content": [{ "sender": { "nickname": "路人" }, "raw_message": "小星刚才说得真好" }]
            }
        }]
    }));
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert!(ws.try_recv_outbound().is_err(), "纯转发聊天记录卡片内含机器人名字不应唤醒回复");

    // C) 慢随机回复生成期间主人下达深睡 -> 发送前拦截必须清空 cached_reply_json 并退还随机体力！
    fake_now.fetch_add(5, Ordering::SeqCst);
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "slow_rand_sleep", "user_id": 20001, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "阿伟" },
        "message": "今天午饭吃什么比较好呢大家说说"
    }));
    tokio::time::sleep(Duration::from_millis(50)).await;
    let sp = SleepPolicy {
        stamina_max: 10.0,
        stamina_refill_secs: 1440,
        overheat_window_secs: 1800,
        overheat_chime_threshold: 5,
        light_sleep_min_secs: 1500,
        light_sleep_max_secs: 2400,
    };
    store
        .enter_group_deep_sleep("70001", Some(3600), "88888", fake_now.load(Ordering::SeqCst), sp)
        .unwrap();
    tokio::time::sleep(Duration::from_millis(260)).await;
    assert!(ws.try_recv_outbound().is_err());
    let rec = store
        .get_ledger_record("group:70001:msg:slow_rand_sleep")
        .unwrap()
        .unwrap();
    assert!(
        rec.cached_reply_json.is_none(),
        "发送前命中深睡必须清空 cached_reply_json，防止 NapCat 重投时僵尸复活"
    );
    let snap = store
        .get_group_sleep_snapshot("70001", fake_now.load(Ordering::SeqCst), sp)
        .unwrap();
    assert_eq!(snap.stamina.round() as i64, 10, "发送前深睡拦截必须退还随机体力");
}

/// 4. SafeHttpClient 跨域重定向自动剥离 Authorization / Cookie 敏感头
#[tokio::test]
async fn test_v461_safe_redirect_strips_sensitive_headers_cross_origin() {
    let captured = Arc::new(Mutex::new((false, false)));
    let cap_c = captured.clone();
    let target_app = Router::new().route(
        "/dest",
        get(move |headers: HeaderMap| {
            let c = cap_c.clone();
            async move {
                let has_auth = headers.contains_key(header::AUTHORIZATION);
                let has_cookie = headers.contains_key(header::COOKIE);
                *c.lock().unwrap() = (has_auth, has_cookie);
                (StatusCode::OK, "ok")
            }
        }),
    );
    let dest_addr = spawn_http_router(target_app).await;
    let dest_url = format!("http://{dest_addr}/dest");

    let src_app = Router::new().route(
        "/start",
        get(move || {
            let loc = dest_url.clone();
            async move { (StatusCode::FOUND, [(header::LOCATION, loc)]) }
        }),
    );
    let src_addr = spawn_http_router(src_app).await;

    let http = SafeHttpClient::new_endpoint(Duration::from_secs(5), Duration::from_secs(2), None)
        .unwrap();
    let mut hdrs = HeaderMap::new();
    hdrs.insert(header::AUTHORIZATION, "Bearer secret-token".parse().unwrap());
    hdrs.insert(header::COOKIE, "sid=sensitive".parse().unwrap());

    let (resp, final_url) = http
        .get_with_safe_redirects(&format!("http://{src_addr}/start"), 3, Some(&hdrs))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(final_url.port(), Some(dest_addr.port()));
    let (has_auth, has_cookie) = *captured.lock().unwrap();
    assert!(!has_auth && !has_cookie, "跨域重定向必须自动剥离 Authorization 与 Cookie 头");
}

/// 5. Google Jev 返回 200 但缺失必需 answers 键时自动降级到百炼 SystemOne
#[tokio::test]
async fn test_v461_jev_google_missing_keys_falls_back_to_bailian() {
    let google_app = Router::new().route(
        "/decision",
        post(|| async { Json(json!({ "answers": {} })) }),
    );
    let g_addr = spawn_http_router(google_app).await;

    let bailian_app = Router::new().route(
        "/systemone",
        post(|| async { Json(jev_systemone_response(0.92, 0.05, 0.02, 0.80)) }),
    );
    let b_addr = spawn_http_router(bailian_app).await;

    let tmp = TempDir::new().unwrap();
    let mut cfg = make_test_config(&tmp, "http://127.0.0.1:1/v1".into(), "http://127.0.0.1:1/v1".into());
    cfg.jev_google_endpoint = format!("http://{g_addr}/decision");
    cfg.jev_google_api_key = "g-key".to_string();
    cfg.jev_endpoint = format!("http://{b_addr}/systemone");
    cfg.jev_api_key = "b-key".to_string();

    let jev = JevClient::from_config(&cfg).unwrap().unwrap();
    let dec = jev
        .evaluate_group_air(
            Some("[12:00:00] 阿伟: 聊聊显卡"),
            None,
            &[],
            "阿伟",
            "小星你觉得呢",
        )
        .await
        .expect("Google 返回空 answers 时应自动降级至百炼 SystemOne 成功");
    assert!(dec.prob_to_bot > 0.85, "got: {dec:?}");
}
