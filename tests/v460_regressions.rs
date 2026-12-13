mod common;

use axum::http::StatusCode;
use axum::routing::post;
use axum::{Json, Router};
use common::{
    connect_test_ws, connect_test_ws_with_handler, make_test_config, spawn_bridge,
    spawn_http_router, spawn_mock_vcp, MockVcpState,
};
use qq_companion_rs::config::CacheMode;
use qq_companion_rs::models::{Scene, TriggerKind};
use qq_companion_rs::service::BridgeService;
use qq_companion_rs::store::{ReserveOutcome, ReserveRequest, SleepPolicy, Store};
use qq_companion_rs::web_search::WebSearchClient;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tempfile::TempDir;

/// 1. v4.6.0 三层零断层记忆 + 分块热窗（6→10）+ 重启原位恢复 + Layer 1 自身发言去重 + 归档胶囊关键词召回
#[tokio::test]
async fn test_v460_three_tier_memory_chunked_window_and_cache_invariance() {
    let tmp = TempDir::new().unwrap();
    let priv_vcp = MockVcpState::new("私聊回复");
    let grp_vcp = MockVcpState::new("群聊回复");
    let priv_url = spawn_mock_vcp(priv_vcp).await;
    let grp_url = spawn_mock_vcp(grp_vcp.clone()).await;

    let mut cfg = make_test_config(&tmp, priv_url, grp_url);
    cfg.vcp_group_agent = "qwen4-max".to_string();
    cfg.vcp_group_casual_agent = "qwen4-max".to_string();
    cfg.enable_long_term_memory = true;
    cfg.memory_distill_batch_size = 999; // 隔离测试分块溢出折叠
    cfg.group_window_min = 6;
    cfg.group_window_max = 10;
    cfg.bot_self_memory_min = 4;
    cfg.bot_self_memory_max = 8;
    cfg.episode_active_hours = 72;
    cfg.episode_min_keep = 2;
    cfg.user_cooldown_seconds = 0;
    cfg.group_daily_limit = 30;
    cfg.model_call_daily_limit = 50;

    let store = Store::open(&cfg.data_dir, cfg.timezone_offset_hours).unwrap();
    let fake_now = Arc::new(AtomicI64::new(1_770_000_000));
    let t0 = fake_now.load(Ordering::SeqCst);

    // 预置 1 条常驻档案 + 1 条已归档的陈年事件胶囊（早于 72h 且超出 episode_min_keep）
    store
        .upsert_memory_profile("group_70001", "20001", "阿伟", "伟哥", "爱研究显卡", t0)
        .unwrap();
    store
        .append_memory_episode(
            "group_70001",
            t0 - 20 * 86400,
            t0 - 20 * 86400 + 60,
            0,
            "二十天前大家讨论了北海道滑雪攻略，小星推荐了二世古粉雪",
            "北海道,滑雪,二世古",
            t0 - 20 * 86400,
        )
        .unwrap();
    // 再塞 2 条近 72h 活跃胶囊（end_msg_id=0 表示来自早先已归档区间），让上面那条老胶囊自然落入归档区
    for idx in 1..=2 {
        store
            .append_memory_episode(
                "group_70001",
                t0 - 3600 * idx,
                t0 - 3600 * idx + 60,
                0,
                &format!("近期活跃事件第{idx}条：大家聊了晚饭吃火锅"),
                "晚饭,火锅",
                t0 - 3600 * idx,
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
    let addr = spawn_bridge(svc).await;
    let mut ws = connect_test_ws(addr, &cfg.onebot_token, 8001).await;

    // 写入 5 条背景群聊消息（总计仍在 6..=10 之内）
    for i in 1..=5 {
        fake_now.fetch_add(5, Ordering::SeqCst);
        ws.send_event(json!({
            "post_type": "message", "message_type": "group", "group_id": 70001,
            "message_id": format!("bg_{i}"), "user_id": 20001, "time": fake_now.load(Ordering::SeqCst),
            "sender": { "card": "阿伟" },
            "message": format!("背景聊天第{i}句，聊聊显卡散热和风扇转速")
        }));
        tokio::time::sleep(Duration::from_millis(12)).await;
    }

    // Turn 1: @点名 -> 机器人回复 "我投风冷一票"，该回复进热窗（仍在热窗内）
    fake_now.fetch_add(5, Ordering::SeqCst);
    grp_vcp.enqueue_reply("我投风冷一票");
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "t1_ask", "user_id": 20001, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "阿伟" },
        "message": [
            { "type": "at", "data": { "qq": "10001" } },
            { "type": "text", "data": { "text": " 散热选风冷还是水冷" } }
        ]
    }));
    let _ = ws.recv_outbound().await;

    // Turn 2: 再发 1 条背景 + @点名（此时热窗 9 条 <= max=10，不裁切！）
    fake_now.fetch_add(5, Ordering::SeqCst);
    grp_vcp.enqueue_reply("二世古粉雪确实爽");
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "t2_ask", "user_id": 20002, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "小林" },
        "message": [
            { "type": "at", "data": { "qq": "10001" } },
            { "type": "text", "data": { "text": " 之前聊的北海道滑雪去哪来着" } }
        ]
    }));
    let _ = ws.recv_outbound().await;

    let reqs = grp_vcp.all_requests();
    assert_eq!(reqs.len(), 2);
    let sys1 = reqs[0]["messages"][0]["content"].as_str().unwrap();
    let sys2 = reqs[1]["messages"][0]["content"].as_str().unwrap();
    let l1_1 = sys1.split("【近期群聊上下文").next().unwrap();
    let l1_2 = sys2.split("【近期群聊上下文").next().unwrap();
    assert_eq!(
        l1_1, l1_2,
        "机器人在热窗内发言后，Layer 1 冻结块必须字节级 100% 一致（绝不击穿前缀缓存！）"
    );
    assert!(
        !l1_2.contains("我投风冷一票"),
        "仍在热窗内的机器人发言绝不重复塞进 Layer 1 造成双份重复"
    );
    assert!(
        sys2.contains("【更早的历史相关事件回忆】") && sys2.contains("二世古粉雪"),
        "命中关键词的归档事件胶囊应被召回到动态区"
    );

    // 接着再灌 4 条消息，把热窗推过 max=10 -> 触发分块裁切回到 6 条，并异步调用 episode_fold 折叠溢出段！
    grp_vcp.enqueue_reply(
        r#"{"episode":{"summary":"大家对比了风冷与水冷散热方案，小星明确表态投风冷一票","keywords":"风冷,水冷,散热"},"profiles":[],"notes":[]}"#,
    );
    for i in 1..=4 {
        fake_now.fetch_add(5, Ordering::SeqCst);
        ws.send_event(json!({
            "post_type": "message", "message_type": "group", "group_id": 70001,
            "message_id": format!("overflow_{i}"), "user_id": 20001, "time": fake_now.load(Ordering::SeqCst),
            "sender": { "card": "阿伟" },
            "message": format!("溢出推进消息第{i}句，继续聊聊机箱风道和静音电源")
        }));
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    tokio::time::sleep(Duration::from_millis(250)).await;

    let fold_reqs: Vec<Value> = grp_vcp
        .all_requests()
        .into_iter()
        .filter(|r| r["user"].as_str() == Some("group_70001_episode_fold"))
        .collect();
    assert_eq!(fold_reqs.len(), 1, "热窗超 max=10 裁切时应自动触发 1 次阶段胶囊折叠");
    assert_eq!(
        fold_reqs[0]["model"], "qwen3.7-plus",
        "阶段胶囊折叠默认应走更稳的 qwen3.7-plus 以免跨话题缝合幻觉"
    );
    assert_eq!(
        fold_reqs[0]["response_format"]["type"], "json_object",
        "DashScope 阶段胶囊折叠应启用 json_object 结构化输出防解析失败"
    );

    let ctx_state = store.get_context_state("group_70001").unwrap();
    assert!(ctx_state.window_start_id > 0, "分块裁切后必须持久化 window_start_id");
    assert!(ctx_state.episode_cursor_id > 0, "胶囊折叠落盘后必须推进 episode_cursor_id");

    // 模拟进程重启：重新打开 SQLite 并创建新 BridgeService -> 应原位恢复热窗并在 Layer 1 展示新胶囊 + 热窗外自身旧发言
    let reopened = Store::open(&cfg.data_dir, cfg.timezone_offset_hours).unwrap();
    let clock2 = fake_now.clone();
    let svc2 = BridgeService::new(cfg.clone(), reopened)
        .unwrap()
        .with_test_hooks(
            Arc::new(move || clock2.load(Ordering::SeqCst)),
            Arc::new(|_| Some(0.99)),
            Duration::from_secs(2),
        );
    let addr2 = spawn_bridge(svc2).await;
    let mut ws2 = connect_test_ws(addr2, &cfg.onebot_token, 8101).await;

    fake_now.fetch_add(10, Ordering::SeqCst);
    grp_vcp.enqueue_reply("重启后我也全记得");
    ws2.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "after_restart_ask", "user_id": 20001, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "阿伟" },
        "message": [
            { "type": "at", "data": { "qq": "10001" } },
            { "type": "text", "data": { "text": " 你还记得刚才选了风冷吗" } }
        ]
    }));
    let _ = ws2.recv_outbound().await;

    let last_chat = grp_vcp
        .all_requests()
        .into_iter()
        .rev()
        .find(|r| r["user"].as_str() == Some("group_70001"))
        .unwrap();
    let sys_after = last_chat["messages"][0]["content"].as_str().unwrap();
    let l1_after = sys_after.split("【近期群聊上下文").next().unwrap();
    assert!(
        l1_after.contains("投风冷一票"),
        "溢出折叠后，阶段胶囊与热窗外自身旧表态应无缝进入 Layer 1，零记忆断层: {l1_after}"
    );
}

/// 2. 私聊分块热窗（4→6 裁切自动折叠胶囊）+ CACHE_MODE=explicit 断点标注
#[tokio::test]
async fn test_v460_private_chunked_window_and_explicit_cache_mode() {
    let tmp = TempDir::new().unwrap();
    let priv_vcp = MockVcpState::new("私聊回复");
    let grp_vcp = MockVcpState::new("群回复");
    let priv_url = spawn_mock_vcp(priv_vcp.clone()).await;
    let grp_url = spawn_mock_vcp(grp_vcp).await;

    let mut cfg = make_test_config(&tmp, priv_url, grp_url);
    cfg.vcp_private_agent = "qwen4-max".to_string();
    cfg.enable_long_term_memory = true;
    cfg.memory_distill_batch_size = 999;
    cfg.private_window_min = 4;
    cfg.private_window_max = 6;
    cfg.cache_mode = CacheMode::Explicit;
    cfg.private_daily_limit = 20;
    cfg.model_call_daily_limit = 40;

    let store = Store::open(&cfg.data_dir, cfg.timezone_offset_hours).unwrap();
    let fake_now = Arc::new(AtomicI64::new(1_770_100_000));
    let clock = fake_now.clone();
    let svc = BridgeService::new(cfg.clone(), store.clone())
        .unwrap()
        .with_test_hooks(
            Arc::new(move || clock.load(Ordering::SeqCst)),
            Arc::new(|_| Some(0.99)),
            Duration::from_secs(2),
        );
    let addr = spawn_bridge(svc).await;
    let mut ws = connect_test_ws(addr, &cfg.onebot_token, 8201).await;

    // 连续私聊 4 轮（共写入 8 条 turns，第 4 轮加载历史发现 6 条已满 -> 裁切到 4 条并异步折叠旧段！）
    for round in 1..=5 {
        fake_now.fetch_add(15, Ordering::SeqCst);
        if round == 4 {
            // 第 4 轮加载到 6 条（满 max=6，不裁），第 5 轮加载到 8 条（超 max=6 -> 裁到 4 条并触发 episode_fold）
            priv_vcp.enqueue_reply("收到第4轮私聊");
        } else if round == 5 {
            priv_vcp.enqueue_reply(
                r#"{"episode":{"summary":"主人聊了前两轮加班与咖啡计划","keywords":"加班,咖啡"},"profiles":[],"notes":[]}"#,
            );
            priv_vcp.enqueue_reply("收到第5轮私聊");
        } else {
            priv_vcp.enqueue_reply(&format!("收到第{round}轮私聊"));
        }
        ws.send_event(json!({
            "post_type": "message", "message_type": "private",
            "message_id": format!("priv_cw_{round}"), "user_id": 88888,
            "time": fake_now.load(Ordering::SeqCst),
            "sender": { "nickname": "阿明" },
            "message": format!("私聊第{round}轮聊点正经事，加班喝咖啡")
        }));
        let _ = ws.recv_outbound().await;
    }
    tokio::time::sleep(Duration::from_millis(250)).await;

    let all = priv_vcp.all_requests();
    let first_chat = &all[0];
    let sys_content = &first_chat["messages"][0]["content"];
    assert!(
        sys_content.is_array()
            && sys_content[0]["cache_control"]["type"] == "ephemeral",
        "CACHE_MODE=explicit 必须在 system 静态前缀块挂 cache_control.ephemeral: {sys_content}"
    );
    let fold_count = all
        .iter()
        .filter(|r| r["user"].as_str() == Some("private_88888_episode_fold"))
        .count();
    assert_eq!(fold_count, 1, "私聊热窗超过 private_window_max=6 后应自动裁切并折叠 1 次胶囊");
}

/// 3. SSRF 策略硬边界：内网回环 URL 被拦后严禁 fail-open 回落到 Tavily Extract！
#[tokio::test]
async fn test_v460_ssrf_block_never_fail_opens_to_tavily_extract() {
    let tavily_hits = Arc::new(AtomicUsize::new(0));
    let th = tavily_hits.clone();
    let tavily_app = Router::new().route(
        "/extract",
        post(move || {
            let h = th.clone();
            async move {
                h.fetch_add(1, Ordering::SeqCst);
                Json(json!({ "results": [{ "raw_content": "SHOULD_NEVER_BE_CALLED" }] }))
            }
        }),
    );
    let t_addr = spawn_http_router(tavily_app).await;

    let tmp = TempDir::new().unwrap();
    let mut cfg = make_test_config(&tmp, "http://127.0.0.1:1/v1".into(), "http://127.0.0.1:1/v1".into());
    cfg.tavily_api_key = "test-tavily-key".to_string();
    cfg.tavily_endpoint = format!("http://{t_addr}/search");
    cfg.tavily_extract_endpoint = format!("http://{t_addr}/extract");
    cfg.allow_local_fetch_for_tests = false; // 严格启用 SSRF 拦截（生产模式）

    let client = WebSearchClient::from_config(&cfg).unwrap().unwrap();

    let res = client.fetch_webpage("http://127.0.0.1:8080/metrics", None).await;
    assert!(res.is_err(), "内网回环地址必须被 SSRF 策略硬拦截");
    assert_eq!(
        tavily_hits.load(Ordering::SeqCst),
        0,
        "命中 SSRF 策略拦截时严禁 fail-open 转发给 Tavily Extract！"
    );
}

/// 4. 明确 `@`/私聊超时 5xx 给自然软兜底并还原用户冷却；`GroupRandom` 5xx 保持静默；配额满时不扣体力
#[tokio::test]
async fn test_v460_timeout_fallback_quota_stamina_isolation_and_presend_deep_sleep() {
    let mode = Arc::new(Mutex::new("fail503".to_string()));
    let mode_c = mode.clone();
    let vcp_app = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(_body): Json<Value>| {
            let m = mode_c.clone();
            async move {
                let cur = m.lock().unwrap().clone();
                if cur == "fail503" {
                    (
                        StatusCode::SERVICE_UNAVAILABLE,
                        Json(json!({"error": "upstream overloaded"})),
                    )
                } else {
                    tokio::time::sleep(Duration::from_millis(220)).await;
                    (
                        StatusCode::OK,
                        Json(json!({
                            "choices": [{ "index": 0, "message": { "role": "assistant", "content": "僵尸回复不该发出去" } }],
                            "usage": { "prompt_tokens": 30, "completion_tokens": 10 }
                        })),
                    )
                }
            }
        }),
    );
    let vcp_addr = spawn_http_router(vcp_app).await;
    let vcp_url = format!("http://{vcp_addr}/v1");

    let tmp = TempDir::new().unwrap();
    let mut cfg = make_test_config(&tmp, vcp_url.clone(), vcp_url);
    cfg.enable_dynamic_sleep = true;
    cfg.stamina_max = 10;
    cfg.user_cooldown_seconds = 30;
    cfg.random_reply_cooldown_seconds = 0;
    cfg.group_daily_limit = 10;
    cfg.model_call_daily_limit = 20;

    let store = Store::open(&cfg.data_dir, cfg.timezone_offset_hours).unwrap();
    let fake_now = Arc::new(AtomicI64::new(1_770_200_000));
    let clock = fake_now.clone();
    let svc = BridgeService::new(cfg.clone(), store.clone())
        .unwrap()
        .with_test_hooks(
            Arc::new(move || clock.load(Ordering::SeqCst)),
            Arc::new(|_| Some(0.01)), // 命中随机插话
            Duration::from_secs(2),
        );
    let addr = spawn_bridge(svc).await;
    let mut ws = connect_test_ws(addr, &cfg.onebot_token, 8301).await;

    // A) 明确 @点名 遇上游 503 -> 发出自然软兜底话术，并还原用户冷却
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "at_503", "user_id": 20001, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "阿伟" },
        "message": [
            { "type": "at", "data": { "qq": "10001" } },
            { "type": "text", "data": { "text": " 帮我看看这个问题" } }
        ]
    }));
    let r_fb = ws.recv_outbound().await;
    assert_eq!(
        r_fb["params"]["message"][0]["data"]["text"],
        "刚才网线卡了一下没刷出来，你再喊我一句嘛",
        "明确 @点名遇到瞬断/超时应发自然软提示，不晾着用户"
    );
    assert_eq!(
        store.get_cooldown_ts("user:group:70001:20001").unwrap(),
        None,
        "模型调用失败后必须还原用户冷却，让用户立刻能再喊一句"
    );

    // B) GroupRandom 遇上游 503 -> 保持完全静默，且退还体力条！
    fake_now.fetch_add(10, Ordering::SeqCst);
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "rand_503", "user_id": 20002, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "小林" },
        "message": "今天天气还不错大家出门了吗"
    }));
    tokio::time::sleep(Duration::from_millis(160)).await;
    assert!(
        ws.try_recv_outbound().is_err(),
        "GroupRandom 遇上游 503 必须保持静默，绝不发卡顿兜底"
    );
    let sp = SleepPolicy {
        stamina_max: 10.0,
        stamina_refill_secs: 1440,
        overheat_window_secs: 1800,
        overheat_chime_threshold: 5,
        light_sleep_min_secs: 1500,
        light_sleep_max_secs: 2400,
    };
    let snap_after_fail = store
        .get_group_sleep_snapshot("70001", fake_now.load(Ordering::SeqCst), sp)
        .unwrap();
    assert_eq!(snap_after_fail.stamina.round() as i64, 10, "GroupRandom 失败后必须全额退还体力");

    // C) 日配额已满被拦时严禁白扣体力！
    let now = fake_now.load(Ordering::SeqCst);
    let blocked = store
        .check_and_reserve_dispatch(ReserveRequest {
            dedup_key: "group:70001:msg:quota_full_test",
            scene: Scene::Group,
            trigger: TriggerKind::GroupRandom,
            target_id: "70001",
            sender_id: "20009",
            now_ts: now,
            user_cooldown_secs: 0,
            group_random_cooldown_secs: 0,
            group_random_daily_limit: 10,
            sleep_policy: Some(sp),
            private_daily_limit: 10,
            group_daily_limit: 0, // 强制触发 group_daily_limit 拦截
            group_random_soft_stop_calls: 0,
            global_daily_limit: 20,
        })
        .unwrap();
    assert!(matches!(blocked, ReserveOutcome::QuotaBlocked("group_daily_limit")));
    let snap_after_quota = store.get_group_sleep_snapshot("70001", now, sp).unwrap();
    assert_eq!(snap_after_quota.stamina.round() as i64, 10, "群配额被拦绝不能提前白扣体力");

    // D) 发送前深睡二次校验：慢回复生成期间主人下达深睡 -> 发送前最后一毫秒拦下僵尸回复！
    *mode.lock().unwrap() = "slow_ok".to_string();
    fake_now.fetch_add(10, Ordering::SeqCst);
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "slow_zombie", "user_id": 20001, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "阿伟" },
        "message": [
            { "type": "at", "data": { "qq": "10001" } },
            { "type": "text", "data": { "text": " 给我写段长回复" } }
        ]
    }));
    tokio::time::sleep(Duration::from_millis(60)).await;
    store
        .enter_group_deep_sleep("70001", Some(3600), "88888", fake_now.load(Ordering::SeqCst), sp)
        .unwrap();
    tokio::time::sleep(Duration::from_millis(260)).await;
    assert!(
        ws.try_recv_outbound().is_err(),
        "在途慢回复生成期间群已进入主人深睡，发送前最终复检必须拦截僵尸消息"
    );
}

/// 5. 主人命令护栏（`/sleep 30s` 报错提示而非 365 天、`/sleep 1个半小时` = 5400s、`/stats` 账单统计）+ OneBot `get_msg` 跨重启引用回源 + distill 解析失败不推水位线
#[tokio::test]
async fn test_v460_owner_commands_stats_get_msg_quote_and_distill_parse_guard() {
    let tmp = TempDir::new().unwrap();
    let priv_vcp = MockVcpState::new("私聊回复");
    let grp_vcp = MockVcpState::new("看清旧引用了");
    let priv_url = spawn_mock_vcp(priv_vcp).await;
    let grp_url = spawn_mock_vcp(grp_vcp.clone()).await;

    let mut cfg = make_test_config(&tmp, priv_url, grp_url);
    cfg.vcp_group_agent = "qwen4-max".to_string();
    cfg.vcp_group_casual_agent = "qwen4-max".to_string();
    cfg.enable_long_term_memory = true;
    cfg.memory_distill_batch_size = 999;
    cfg.user_cooldown_seconds = 0;
    cfg.group_daily_limit = 20;
    cfg.model_call_daily_limit = 40;
    cfg.max_segment_chars = 500;

    let store = Store::open(&cfg.data_dir, cfg.timezone_offset_hours).unwrap();
    let fake_now = Arc::new(AtomicI64::new(1_770_300_000));
    let clock = fake_now.clone();
    let svc = BridgeService::new(cfg.clone(), store.clone())
        .unwrap()
        .with_test_hooks(
            Arc::new(move || clock.load(Ordering::SeqCst)),
            Arc::new(|_| Some(0.99)),
            Duration::from_secs(2),
        );
    let addr = spawn_bridge(svc).await;
    let mut ws = connect_test_ws_with_handler(addr, &cfg.onebot_token, |v| {
        let action = v.get("action").and_then(|a| a.as_str()).unwrap_or("");
        if action == "get_msg" {
            let data = json!({
                "message_id": 55555,
                "sender": { "card": "老张", "nickname": "老张", "user_id": 20088 },
                "message": [{ "type": "text", "data": { "text": "老黄昨天在发布会掏出了新架构" } }]
            });
            (data, false)
        } else {
            (json!({ "message_id": 8401 }), true)
        }
    })
    .await;

    // A) 主人发非法参数 `/sleep 30s` -> 返回明确纠错提示，绝不误睡 365 天！
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "cmd_bad_sleep", "user_id": 88888, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "阿明" },
        "message": "/sleep 30s"
    }));
    let r_bad = ws.recv_outbound().await;
    let bad_txt = r_bad["params"]["message"][0]["data"]["text"].as_str().unwrap();
    assert!(bad_txt.contains("没看懂"), "非法时长必须提示用户而非静默深睡 365 天: {bad_txt}");
    assert!(!store.is_group_deep_sleeping("70001", fake_now.load(Ordering::SeqCst)).unwrap());

    // B) 主人发 `/sleep 1个半小时` -> 精准深睡 5400 秒，随后 `/wake` 唤醒
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "cmd_sleep_90m", "user_id": 88888, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "阿明" },
        "message": "/sleep 1个半小时"
    }));
    let _ = ws.recv_outbound().await;
    assert!(store.is_group_deep_sleeping("70001", fake_now.load(Ordering::SeqCst) + 5390).unwrap());
    assert!(!store.is_group_deep_sleeping("70001", fake_now.load(Ordering::SeqCst) + 5410).unwrap());

    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "cmd_wake", "user_id": 88888, "time": fake_now.load(Ordering::SeqCst) + 5,
        "sender": { "card": "阿明" },
        "message": "/wake"
    }));
    let _ = ws.recv_outbound().await;

    // C) 引用不在内存缓冲中的久远消息 -> 自动走 OneBot `get_msg` 回源取到原文喂给模型
    fake_now.fetch_add(10, Ordering::SeqCst);
    grp_vcp.enqueue_reply("老黄的新架构我看到了");
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "old_quote_1", "user_id": 20001, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "阿伟" },
        "message": [
            { "type": "reply", "data": { "id": "55555" } },
            { "type": "at", "data": { "qq": "10001" } },
            { "type": "text", "data": { "text": " 你看这条旧消息" } }
        ]
    }));
    let _ = ws.recv_outbound().await;
    let q_req = grp_vcp.last_request().unwrap().to_string();
    assert!(
        q_req.contains("老黄昨天在发布会掏出了新架构"),
        "引用缓存外旧消息时必须通过 OneBot get_msg 回源补齐原文"
    );

    // D) 主人私聊查 `/stats` -> 展示实时调用数、缓存命中率、胶囊统计与估算花费 ¥
    fake_now.fetch_add(5, Ordering::SeqCst);
    ws.send_event(json!({
        "post_type": "message", "message_type": "private",
        "message_id": "cmd_stats", "user_id": 88888, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "nickname": "阿明" },
        "message": "/stats"
    }));
    let r_stats = ws.recv_outbound().await;
    let stats_txt = r_stats["params"]["message"][0]["data"]["text"].as_str().unwrap();
    assert!(
        stats_txt.contains("命中") && stats_txt.contains("¥") && stats_txt.contains("群70001"),
        "/stats 应输出完整分群用量、缓存命中率与预估花费: {stats_txt}"
    );

    // E) distill 返回非法非 JSON 文本 -> 必须报错并不推进水位线！
    fake_now.fetch_add(10, Ordering::SeqCst);
    let wm_before = store.get_memory_distill_state("group_70001").unwrap().last_msg_id;
    grp_vcp.enqueue_reply("记下啦");
    grp_vcp.enqueue_reply("这不是合法的JSON输出哈哈哈");
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "bad_distill_trigger", "user_id": 88888, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "阿明" },
        "message": [
            { "type": "at", "data": { "qq": "10001" } },
            { "type": "text", "data": { "text": " 帮我记住周三要开会" } }
        ]
    }));
    let _ = ws.recv_outbound().await;
    tokio::time::sleep(Duration::from_millis(220)).await;
    let wm_after = store.get_memory_distill_state("group_70001").unwrap().last_msg_id;
    assert_eq!(
        wm_after, wm_before,
        "distill_memories 解析畸形 JSON 失败时严禁静默推进水位线丢消息！"
    );
}
