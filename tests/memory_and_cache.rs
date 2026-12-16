mod common;

use common::{
    connect_test_ws, make_test_config, spawn_bridge, spawn_mock_vcp, spawn_static_jev_systemone,
    MockVcpState,
};
use qq_companion_rs::service::BridgeService;
use qq_companion_rs::store::Store;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tempfile::TempDir;

/// 8. 小星 2.0：短记忆重启恢复 + 无上限长期记忆存取分离 + 群/私聊严格隔离 + “记住”异步提炼入库
#[tokio::test]
async fn test_v2_memory_persistence_and_scoped_recall() {
    let tmp = TempDir::new().unwrap();
    let priv_vcp = MockVcpState::new("私聊收到啦");
    let grp_vcp = MockVcpState::new("好嘞记下啦");

    let priv_url = spawn_mock_vcp(priv_vcp.clone()).await;
    let grp_url = spawn_mock_vcp(grp_vcp.clone()).await;

    let mut cfg = make_test_config(&tmp, priv_url, grp_url);
    cfg.enable_long_term_memory = true;
    cfg.memory_distill_batch_size = 25;
    cfg.memory_max_recall_notes = 10;
    cfg.group_daily_limit = 20;
    cfg.model_call_daily_limit = 40;

    let store = Store::open(&cfg.data_dir, cfg.timezone_offset_hours).unwrap();
    let now_ts = 1_764_000_000i64;

    // 1) 验证存储无 30 条上限：写入 40 条群长期记忆 + 档案 + 不同作用域私聊/外群数据
    store
        .upsert_memory_profile(
            "group_70001",
            "20001",
            "孤高の狼",
            "阿杰",
            "主力机 14900KF + RTX 5080 64G，常玩 LOL",
            now_ts,
        )
        .unwrap();
    store
        .upsert_memory_profile(
            "private_88888",
            "88888",
            "号主",
            "阿明",
            "私聊机密暗号SECRET_PRIV_ONLY",
            now_ts,
        )
        .unwrap();
    store
        .upsert_memory_profile(
            "group_70002",
            "30001",
            "隔壁群友",
            "阿强",
            "隔壁群机密SECRET_OTHER_GROUP",
            now_ts,
        )
        .unwrap();

    for i in 1..=38 {
        store
            .upsert_memory_note(
                "group_70001",
                &format!("历史日常事件_{i}"),
                &format!("群里的第 {i} 条历史记录"),
                &format!("日常{i},闲聊"),
                2,
                now_ts - i * 100,
            )
            .unwrap();
    }
    store
        .upsert_memory_note(
            "group_70001",
            "阿杰主机配置",
            "阿杰的主力机是 14900KF 配 5080 显卡，平时喜欢折腾硬件和跑本地模型",
            "阿杰,显卡,5080,配置,主机",
            4,
            now_ts,
        )
        .unwrap();
    store
        .upsert_memory_note(
            "group_70001",
            "群内黑话",
            "本群常互相调侃吃烤鱼和凌晨三点打排位",
            "烤鱼,排位,黑话",
            3,
            now_ts,
        )
        .unwrap();

    assert_eq!(
        store.list_memory_notes("group_70001").unwrap().len(),
        40,
        "长期记忆库存储不应有 30 条上限"
    );

    // 2) 验证静动分离 Top-K 精准召回与跨作用域零泄漏
    let recalled = store
        .recall_memory_split(
            "group_70001",
            "阿杰那个 5080 显卡配得怎么样",
            now_ts,
            5,
            10,
            &cfg.bot_aliases,
        )
        .unwrap();
    let static_block = recalled
        .static_prefix_block
        .expect("应召回群 70001 的常驻人物档案");
    let dynamic_block = recalled
        .dynamic_notes_block
        .expect("应召回群 70001 的相关动态笔记");
    let combined = format!("{static_block}\n{dynamic_block}");
    assert!(static_block.contains("孤高の狼"));
    assert!(static_block.contains("14900KF"));
    assert!(dynamic_block.contains("阿杰主机配置"));
    assert!(
        !combined.contains("SECRET_PRIV_ONLY"),
        "私聊记忆严禁泄漏到群聊"
    );
    assert!(
        !combined.contains("SECRET_OTHER_GROUP"),
        "外群记忆严禁泄漏到本群"
    );

    // 3) 验证群短记忆重启零失忆：先发一条普通群消息入库，然后重启 BridgeService 再 @猫猫 提问
    let svc1 = BridgeService::new(cfg.clone(), store.clone())
        .unwrap()
        .with_test_hooks(
            Arc::new(move || now_ts),
            Arc::new(|_| Some(0.99)),
            Duration::from_secs(2),
        );
    svc1.handle_raw_ws_frame(
        json!({
            "post_type": "message", "message_type": "group", "group_id": 70001,
            "message_id": "mem_pre_restart", "user_id": 20001, "time": now_ts,
            "sender": { "card": "孤高の狼" },
            "message": "我刚把 5080 装机点亮了！"
        })
        .to_string(),
    );
    tokio::time::sleep(Duration::from_millis(80)).await;
    drop(svc1);

    // 重启后的新 BridgeService 必须从 SQLite group_recent_messages 自动恢复刚才的上下文
    let reopened = Store::open(&cfg.data_dir, cfg.timezone_offset_hours).unwrap();
    let svc2 = BridgeService::new(cfg.clone(), reopened.clone())
        .unwrap()
        .with_test_hooks(
            Arc::new(move || now_ts + 5),
            Arc::new(|_| Some(0.99)),
            Duration::from_secs(2),
        );

    let addr = spawn_bridge(svc2).await;
    let mut ws = connect_test_ws(addr, &cfg.onebot_token, 9301).await;

    // 第 1 次 VCP 调用是正常回复，第 2 次是“记住”触发的后台异步记忆提炼（JSON）
    grp_vcp.enqueue_reply("记下啦，下次帮你盯着！");
    grp_vcp.enqueue_reply(
        r#"```json
{
  "profiles": [
    {
      "user_id": "20002",
      "display_name": "陈哥",
      "aliases": "小陈、陈哥",
      "summary": "在封闭园区三班倒，周末喜欢喝冰美式"
    }
  ],
  "notes": [
    {
      "topic_key": "周末团建约定",
      "content": "周六晚上八点一起开黑打大乱斗",
      "keywords": "周六,开黑,大乱斗,约定",
      "importance": 4
    }
  ]
}
```"#,
    );

    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "mem_ask_remember", "user_id": 20002, "time": now_ts + 5,
        "sender": { "card": "陈哥" },
        "message": [
            { "type": "at", "data": { "qq": "10001" } },
            { "type": "text", "data": { "text": " 帮我记住周六晚上八点一起开黑打大乱斗，刚才阿杰装机怎么样" } }
        ]
    }));

    let out = ws.recv_outbound().await;
    assert_eq!(out["params"]["message"][0]["data"]["text"], "记下啦，下次帮你盯着！");

    // 等待后台异步提炼任务落库
    tokio::time::sleep(Duration::from_millis(250)).await;

    let reqs = grp_vcp.all_requests();
    assert!(
        reqs.len() >= 2,
        "显式说出“记住”后应自动触发后台记忆提炼任务"
    );
    let chat_req_str = reqs[0].to_string();
    assert!(
        chat_req_str.contains("我刚把 5080 装机点亮了！"),
        "重启后应自动从 SQLite 恢复之前的群聊短记忆上下文"
    );
    assert!(
        chat_req_str.contains("群聊长期背景") && chat_req_str.contains("14900KF"),
        "回复时应自动注入精准召回的群聊长期背景"
    );
    assert_eq!(
        reqs[1]["model"], "grp-agent",
        "后台记忆提炼必须使用满血旗舰模型（V4-Pro），绝不用小模型"
    );

    let profiles_after = reopened.list_memory_profiles("group_70001").unwrap();
    assert!(
        profiles_after
            .iter()
            .any(|p| p.user_id == "20002" && p.summary.contains("冰美式")),
        "异步提炼的群友档案应自动写入 SQLite"
    );
    let notes_after = reopened.list_memory_notes("group_70001").unwrap();
    assert!(
        notes_after
            .iter()
            .any(|n| n.topic_key == "周末团建约定" && n.content.contains("大乱斗")),
        "异步提炼的长期约定笔记应自动写入 SQLite"
    );
}

/// 4.15 v2.4.0 终极降本提速防抢麦套件：
/// 1) KV 缓存友好【静动分离】验证：即使角色卡开头误留 `{{VarTimeNow}}`，最终发给模型的 system 前缀自动剥离时间、
///    静态角色卡 + 固定排序常驻群友档案 + 核心群梗（importance >= 5）跨人跨轮字节级 100% 一致，动态笔记与当前时间压至末尾；
/// 2) 真实 `prompt_cache_hit_tokens` / `miss_tokens` 与后台 `distill_memories`（`reasoning_effort=none`）正式入账 `metrics_snapshot`；
/// 3) 同行 Bot（peer_bot_qq）顺嘴提“猫猫”不强唤醒 + 刷新 90s 同行避让窗，期间不抢麦截胡群友追问；
/// 4) 第三人称聊底层运维/缓存命中/调参不强唤醒；
/// 5) 日常玩梗短句 `@猫猫` 自动走 `reasoning_effort=low` 且跳过无谓搜证预检。
#[tokio::test]
async fn test_v24_kv_cache_split_peer_yield_and_fast_mention() {
    let jev_url = spawn_static_jev_systemone(0.15, 0.30, 0.05, 0.75).await;

    let tmp = TempDir::new().unwrap();
    let priv_vcp = MockVcpState::new("私聊回复");
    let grp_vcp = MockVcpState::new("短平快玩梗回复");
    let priv_url = spawn_mock_vcp(priv_vcp.clone()).await;
    let grp_url = spawn_mock_vcp(grp_vcp.clone()).await;

    let mut cfg = make_test_config(&tmp, priv_url, grp_url);
    // 故意在临时群角色卡第 1 行写上 `当前时间：{{VarTimeNow}}`，验证自动剥离兜底生效！
    std::fs::write(
        &cfg.group_persona_file,
        "当前时间：{{VarTimeNow}}\n\n你是测试猫猫，性格机灵。",
    )
    .unwrap();
    cfg.vcp_group_agent = "qwen4-max".to_string();
    cfg.vcp_group_casual_agent = "qwen4-max".to_string();
    cfg.vcp_vision_agent = "qwen3.7-flash".to_string();
    cfg.enable_web_search = true;
    cfg.enable_long_term_memory = true;
    cfg.memory_distill_batch_size = 60;
    cfg.jev_endpoint = jev_url;
    cfg.jev_api_key = "test-jev-key".to_string();
    cfg.peer_bot_qq = HashSet::from(["77778".to_string()]);
    cfg.group_debounce_ms = 0;
    cfg.user_cooldown_seconds = 0;
    cfg.group_followup_cooldown_seconds = 0;
    cfg.random_reply_cooldown_seconds = 0;
    cfg.random_reply_daily_limit = 20;
    cfg.group_daily_limit = 30;
    cfg.model_call_daily_limit = 50;

    let store = Store::open(&cfg.data_dir, cfg.timezone_offset_hours).unwrap();
    let fake_now = Arc::new(AtomicI64::new(1_764_200_000));
    let t0 = fake_now.load(Ordering::SeqCst);

    // 写入两位群友常驻档案 + 1 条核心群梗（imp=5）+ 2 条普通补充笔记（imp=3）
    store
        .upsert_memory_profile("group_70001", "20002", "群友B", "老B", "常喝冰美式", t0)
        .unwrap();
    store
        .upsert_memory_profile("group_70001", "20001", "群友A", "老A", "主力机5080", t0)
        .unwrap();
    store
        .upsert_memory_note("group_70001", "核心群梗", "每周五必吃烤肉", "烤肉", 5, t0)
        .unwrap();
    store
        .upsert_memory_note("group_70001", "咖啡偏好", "老B只喝深烘美式", "深烘,咖啡", 3, t0)
        .unwrap();
    store
        .upsert_memory_note("group_70001", "相机设备", "老A最近买了富士相机", "富士,相机", 3, t0)
        .unwrap();

    let clock = fake_now.clone();
    let svc = BridgeService::new(cfg.clone(), store.clone())
        .unwrap()
        .with_test_hooks(
            Arc::new(move || clock.load(Ordering::SeqCst)),
            Arc::new(|_| Some(0.99)),
            Duration::from_secs(2),
        );

    let addr = spawn_bridge(svc).await;
    let mut ws = connect_test_ws(addr, &cfg.onebot_token, 9701).await;

    // 1) 第三人称聊底层运维/缓存命中（带“猫猫”字样但未 @） -> 严格潜水，零模型调用！
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "meta_debug_1", "user_id": 20001, "time": t0,
        "sender": { "card": "群友A" },
        "message": "猫猫今天的缓存命中率不到10%，得改流内刷新"
    }));
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(grp_vcp.call_count(), 0, "第三人称讨论底层缓存调参不应强唤醒机器人");

    // 2) 同行 Bot（BotB 77778）顺嘴提到“猫猫”吐槽别人：
    //    v4.3.0 允许通过 Jev 高梗单轮接一句（但永不升档 GroupMention、永不开保温窗，且紧随其后的第二条同行消息必被断链锁硬拦！）
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "peer_bot_mention_name", "user_id": 77778, "time": t0 + 10,
        "sender": { "card": "BotB" },
        "message": "拿我给猫猫当电子秒表掐点是吧！"
    }));
    let peer_chime = ws.recv_outbound().await;
    assert_eq!(peer_chime["params"]["message"][0]["data"]["text"], "短平快玩梗回复");
    let calls_after_peer = grp_vcp.call_count();
    assert!(calls_after_peer >= 1, "高梗同行发言可顺嘴单轮补刀一句");

    // 2.5) 同行紧接着再发一句（期间无人类新发言）-> 断链防死循环硬锁直接拦截，绝不陷入 AI 互聊！
    fake_now.store(t0 + 12, Ordering::SeqCst);
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "peer_bot_ping_pong", "user_id": 77778, "time": t0 + 12,
        "sender": { "card": "BotB" },
        "message": "怎么不服气还要跟我对线呀"
    }));
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(
        grp_vcp.call_count(),
        calls_after_peer,
        "同行连续发言必须被断链锁拦死，绝不互聊"
    );

    // 3) 群友显式 @BotB 且句中同时出现机器人别名“猫猫” -> 绝不越权抢麦，且开启 12s 同行短避让窗！
    fake_now.store(t0 + 70, Ordering::SeqCst);
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "at_peer_with_bot_name", "user_id": 20001, "time": t0 + 70,
        "sender": { "card": "群友A" },
        "message": [
            { "type": "at", "data": { "qq": "77778" } },
            { "type": "text", "data": { "text": " 帮我评评猫猫的新方案可行吗" } }
        ]
    }));
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(
        grp_vcp.call_count(),
        calls_after_peer,
        "明确 @他人/@同行Bot 时即使句子提到本Bot名字也绝不抢话"
    );

    // 3.5) 5 秒后仍在显式 @同行 触发的 12s 短避让窗内，群友顺着追问开放话题 -> 避让不抢麦！
    fake_now.store(t0 + 75, Ordering::SeqCst);
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "followup_to_peer_bot", "user_id": 20002, "time": t0 + 75,
        "sender": { "card": "群友B" },
        "message": "ufo下一部，是鬼灭吧"
    }));
    tokio::time::sleep(Duration::from_millis(180)).await;
    assert_eq!(
        grp_vcp.call_count(),
        calls_after_peer,
        "群友显式 @同行Bot 触发的 12s 短避让窗内严禁 GroupRandom 截胡抢麦"
    );

    // 4) 日常玩梗短句显式 @猫猫（不含问号/分析词，< 14 字） -> 跳过无谓搜证预检，直奔主脑且走 reasoning_effort=low！
    fake_now.store(t0 + 120, Ordering::SeqCst);
    grp_vcp.enqueue_reply("行吧这绕口令编得不错");
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "fast_banter_1", "user_id": 20001, "time": t0 + 120,
        "sender": { "card": "群友A" },
        "message": [
            { "type": "at", "data": { "qq": "10001" } },
            { "type": "text", "data": { "text": " 吃葡萄不吐葡萄皮不吃葡萄倒吐葡萄皮" } }
        ]
    }));
    let r1 = ws.recv_outbound().await;
    assert_eq!(r1["params"]["message"][0]["data"]["text"], "行吧这绕口令编得不错");
    assert_eq!(
        grp_vcp.call_count(),
        calls_after_peer + 1,
        "日常短句玩梗 @点名应跳过 Flash 搜证预检，仅调 1 次主脑"
    );
    let req1 = grp_vcp.all_requests().last().unwrap().clone();
    assert_eq!(req1["model"], "qwen4-max");
    assert_eq!(
        req1["enable_thinking"], false,
        "日常玩梗短句 @点名应关闭长思考以提速省流"
    );

    // 5) 跨分钟换人再 @猫猫（命中不同动态关键词“深烘咖啡” + 显式托付“记住”） -> 验证静态前缀字节级完全一致 + distill 关闭思考并入账！
    fake_now.store(t0 + 260, Ordering::SeqCst);
    grp_vcp.enqueue_reply("记住啦深烘美式");
    grp_vcp.enqueue_reply(r#"{"profiles":[],"notes":[{"topic_key":"新测试笔记","content":"老B买了新豆子","keywords":"豆子","importance":3}]}"#);
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "kv_cache_turn_2", "user_id": 20002, "time": t0 + 260,
        "sender": { "card": "群友B" },
        "message": [
            { "type": "at", "data": { "qq": "10001" } },
            { "type": "text", "data": { "text": " 帮我记住深烘咖啡豆" } }
        ]
    }));
    let _r2 = ws.recv_outbound().await;
    tokio::time::sleep(Duration::from_millis(250)).await;

    let all = grp_vcp.all_requests();
    // 找出本测试中的 qwen4-max 主脑聊天请求（1 轮同行单轮接梗 + 2 轮显式 @ 点名）与 1 轮后台 distill 请求
    let chat_reqs: Vec<&Value> = all
        .iter()
        .filter(|r| r["model"] == "qwen4-max" && r["user"].as_str() == Some("group_70001"))
        .collect();
    assert_eq!(chat_reqs.len(), 3, "应有三轮主脑聊天请求");
    let sys1 = chat_reqs[1]["messages"][0]["content"].as_str().unwrap();
    let sys2 = chat_reqs[2]["messages"][0]["content"].as_str().unwrap();
    assert!(!sys1.starts_with("当前时间"), "静态前缀开头严禁包含动态时间戳");
    assert!(sys1.contains("当前北京时间："), "当前时间应被压至 system 动态区末尾");

    // 切出【近期群聊上下文】和【本轮话题相关补充记忆】之前的静态前缀区，断言两轮字节级 100% 相同！
    fn split_static(s: &str) -> &str {
        let cut1 = s.find("【本轮话题相关补充记忆】").unwrap_or(s.len());
        let cut2 = s.find("【近期群聊上下文").unwrap_or(s.len());
        &s[..cut1.min(cut2)]
    }
    let prefix1 = split_static(sys1);
    let prefix2 = split_static(sys2);
    assert!(
        prefix1.contains("你是测试猫猫")
            && prefix1.contains("群友A(QQ:20001)")
            && prefix1.contains("群友B(QQ:20002)")
            && prefix1.contains("核心群梗"),
        "静态前缀应包含人设 + 按 QQ 固定排序的常驻群友档案 + 核心群梗"
    );
    assert_eq!(
        prefix1, prefix2,
        "跨分钟、换发言人、换动态召回关键词时，静态前缀区必须字节级 100% 一致以吃满 KV Cache！"
    );
    assert!(
        sys2.contains("【本轮话题相关补充记忆】") && sys2.contains("咖啡偏好"),
        "命中关键词的普通笔记应出现在动态尾挂区"
    );

    let distill_req = all
        .iter()
        .find(|r| r["user"].as_str() == Some("group_70001_mem_distill"))
        .expect("显式说出“记住”后应触发后台记忆提炼");
    assert_eq!(
        distill_req["enable_thinking"], false,
        "后台 JSON 记忆提炼必须关闭无谓长思考"
    );

    let snap = store.metrics_snapshot(t0 + 260).unwrap();
    assert!(
        snap.cache_hit_tokens >= 192,
        "真实 prompt_cache_hit_tokens 应准确入账"
    );
    assert!(
        snap.cache_miss_tokens >= 48,
        "真实 prompt_cache_miss_tokens 应准确入账"
    );
    assert_eq!(snap.distill_calls, 1, "后台记忆提炼次数应正式入账");
    assert_eq!(snap.distill_output_tokens, 25, "后台记忆提炼输出 token 应正式入账");
}

/// Phase 3 (F.6): `FrozenStaticMemory` 冻结验证——
/// 后台普通提炼写入新档案后，热会话 10 分钟内静态 `system` 前缀字节级 100% 不变；
/// 显式“记住”则立即刷新；空闲 >= 600s 后亦自动刷新。
#[tokio::test]
async fn test_v4_frozen_static_memory_hot_freeze_and_explicit_refresh() {
    let tmp = TempDir::new().unwrap();
    let priv_vcp = MockVcpState::new("私聊");
    let grp_vcp = MockVcpState::new("收到");
    let priv_url = spawn_mock_vcp(priv_vcp).await;
    let grp_url = spawn_mock_vcp(grp_vcp.clone()).await;

    let mut cfg = make_test_config(&tmp, priv_url, grp_url);
    cfg.enable_long_term_memory = true;
    cfg.memory_distill_batch_size = 60;
    cfg.group_debounce_ms = 0;
    cfg.user_cooldown_seconds = 0;
    cfg.group_daily_limit = 30;
    cfg.model_call_daily_limit = 60;

    let store = Store::open(&cfg.data_dir, cfg.timezone_offset_hours).unwrap();
    let fake_now = Arc::new(AtomicI64::new(1_767_000_000));
    let t0 = fake_now.load(Ordering::SeqCst);
    store
        .upsert_memory_profile("group_70001", "20001", "老A", "A哥", "初始静态档案V1", t0)
        .unwrap();

    let clock = fake_now.clone();
    let svc = BridgeService::new(cfg.clone(), store.clone())
        .unwrap()
        .with_test_hooks(
            Arc::new(move || clock.load(Ordering::SeqCst)),
            Arc::new(|_| Some(0.99)),
            Duration::from_secs(2),
        );

    let addr = spawn_bridge(svc.clone()).await;
    let mut ws = connect_test_ws(addr, &cfg.onebot_token, 9801).await;

    fn static_prefix(sys: &str) -> &str {
        let cut = sys.find("【近期群聊上下文").unwrap_or(sys.len());
        &sys[..cut]
    }

    // Turn 1: 冷启动加载静态快照 V1
    grp_vcp.enqueue_reply("回1");
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "freeze_1", "user_id": 20001, "time": t0,
        "sender": { "card": "老A" },
        "message": [
            { "type": "at", "data": { "qq": "10001" } },
            { "type": "text", "data": { "text": " 聊聊近况" } }
        ]
    }));
    let _ = ws.recv_outbound().await;

    // 模拟后台普通提炼写入新档案 V2 并调用 mark_static_memory_dirty(scope, false)
    store
        .upsert_memory_profile("group_70001", "20002", "老B", "B哥", "后台普通提炼档案V2", t0 + 60)
        .unwrap();
    svc.mark_static_memory_dirty("group_70001", false);

    // Turn 2 (+120s < 600s 热会话内): 静态前缀必须字节级完全不变，不含 V2！
    fake_now.store(t0 + 120, Ordering::SeqCst);
    grp_vcp.enqueue_reply("回2");
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "freeze_2", "user_id": 20001, "time": t0 + 120,
        "sender": { "card": "老A" },
        "message": [
            { "type": "at", "data": { "qq": "10001" } },
            { "type": "text", "data": { "text": " 继续聊聊" } }
        ]
    }));
    let _ = ws.recv_outbound().await;

    let reqs_after_t2 = grp_vcp.all_requests();
    let s1 = static_prefix(reqs_after_t2[0]["messages"][0]["content"].as_str().unwrap());
    let s2 = static_prefix(reqs_after_t2[1]["messages"][0]["content"].as_str().unwrap());
    assert!(s1.contains("初始静态档案V1"));
    assert_eq!(
        s1, s2,
        "热会话 10 分钟内即便后台普通提炼落库，静态前缀必须字节级 100% 冻结不变"
    );
    assert!(
        !s2.contains("后台普通提炼档案V2"),
        "热会话冻结期内不应提前混入后台普通提炼的新档案"
    );

    // Turn 3 (+200s): 显式托付“记住” -> 触发 explicit=true 后台提炼并置 force_refresh=true！
    fake_now.store(t0 + 200, Ordering::SeqCst);
    grp_vcp.enqueue_reply("记下啦老C爱喝乌龙茶");
    grp_vcp.enqueue_reply(
        r#"{"profiles":[{"user_id":"20003","display_name":"老C","aliases":"C哥","summary":"只喝无糖乌龙茶"}],"notes":[{"topic_key":"老C饮品偏好","content":"老C只喝无糖乌龙茶","keywords":"乌龙茶,老C","importance":5}]}"#,
    );
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "freeze_3_remember", "user_id": 20003, "time": t0 + 200,
        "sender": { "card": "老C" },
        "message": [
            { "type": "at", "data": { "qq": "10001" } },
            { "type": "text", "data": { "text": " 帮我记住我只喝无糖乌龙茶" } }
        ]
    }));
    let _ = ws.recv_outbound().await;
    tokio::time::sleep(Duration::from_millis(220)).await;

    // Turn 4 (仅 5 秒后 t0 + 205s!): 因显式记住置 force_refresh=true，必须立即刷新静态前缀！
    fake_now.store(t0 + 205, Ordering::SeqCst);
    grp_vcp.enqueue_reply("知道啦乌龙茶");
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "freeze_4_after_explicit", "user_id": 20001, "time": t0 + 205,
        "sender": { "card": "老A" },
        "message": [
            { "type": "at", "data": { "qq": "10001" } },
            { "type": "text", "data": { "text": " 老C喜欢喝啥来着" } }
        ]
    }));
    let _ = ws.recv_outbound().await;

    let all_reqs = grp_vcp.all_requests();
    let chat_reqs: Vec<&Value> = all_reqs
        .iter()
        .filter(|r| r["user"].as_str() == Some("group_70001"))
        .collect();
    assert_eq!(chat_reqs.len(), 4);
    let s4 = static_prefix(chat_reqs[3]["messages"][0]["content"].as_str().unwrap());
    assert!(
        s4.contains("后台普通提炼档案V2") && s4.contains("只喝无糖乌龙茶"),
        "显式“记住”后下一轮必须立即刷新静态前缀，拿到最新档案与核心笔记"
    );

    // Turn 5: 再次普通标脏并空闲 700s (< 1200s 隐式缓存温热期) -> 仍冻结防击穿；满 1300s (>= 1200s) -> 自动刷新拿到 V4 档案！
    store
        .upsert_memory_profile("group_70001", "20004", "老D", "D哥", "空闲刷新档案V4", t0 + 300)
        .unwrap();
    svc.mark_static_memory_dirty("group_70001", false);
    fake_now.store(t0 + 910, Ordering::SeqCst);
    grp_vcp.enqueue_reply("回5a");
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "freeze_5_warm", "user_id": 20001, "time": t0 + 910,
        "sender": { "card": "老A" },
        "message": [
            { "type": "at", "data": { "qq": "10001" } },
            { "type": "text", "data": { "text": " 隔了十一分钟回来问候" } }
        ]
    }));
    let _ = ws.recv_outbound().await;
    let warm_req = grp_vcp.last_request().unwrap();
    let s5_warm = static_prefix(warm_req["messages"][0]["content"].as_str().unwrap());
    assert!(
        !s5_warm.contains("空闲刷新档案V4"),
        "implicit 模式下 11 分钟温热期（< 1200s）不得提前刷脏 Layer 1a 击穿隐式缓存"
    );

    fake_now.store(t0 + 2200, Ordering::SeqCst);
    grp_vcp.enqueue_reply("回5b");
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "freeze_5_idle", "user_id": 20001, "time": t0 + 2200,
        "sender": { "card": "老A" },
        "message": [
            { "type": "at", "data": { "qq": "10001" } },
            { "type": "text", "data": { "text": " 隔了二十多分钟回来问候" } }
        ]
    }));
    let _ = ws.recv_outbound().await;
    let last_req = grp_vcp.last_request().unwrap();
    let s5 = static_prefix(last_req["messages"][0]["content"].as_str().unwrap());
    assert!(
        s5.contains("空闲刷新档案V4"),
        "会话空闲 >= 1200s 且 dirty 时应自动刷新静态快照"
    );
}

/// Phase 3 (F.7): 私聊 KV Cache 校验（`system` 不含时间与动态笔记，两者下移到最新 `user` 头部位于 `private_history` 之后）
/// + 群聊动态笔记位于 `{ctx}` 之后
#[tokio::test]
async fn test_v4_private_and_group_kv_cache_prompt_layout() {
    let tmp = TempDir::new().unwrap();
    let priv_vcp = MockVcpState::new("私聊回复");
    let grp_vcp = MockVcpState::new("群聊回复");
    let priv_url = spawn_mock_vcp(priv_vcp.clone()).await;
    let grp_url = spawn_mock_vcp(grp_vcp.clone()).await;

    let mut cfg = make_test_config(&tmp, priv_url, grp_url);
    cfg.enable_long_term_memory = true;
    cfg.group_debounce_ms = 0;
    cfg.private_debounce_ms = 0;
    cfg.user_cooldown_seconds = 0;
    cfg.private_daily_limit = 20;
    cfg.group_daily_limit = 20;
    cfg.model_call_daily_limit = 40;

    let store = Store::open(&cfg.data_dir, cfg.timezone_offset_hours).unwrap();
    let fake_now = Arc::new(AtomicI64::new(1_767_100_000));
    let t0 = fake_now.load(Ordering::SeqCst);

    // 预置私聊静态档案、动态笔记和历史对话
    store
        .upsert_memory_profile("private_88888", "88888", "阿明", "明哥", "私聊常驻静态背景", t0)
        .unwrap();
    store
        .upsert_memory_note(
            "private_88888",
            "手冲豆偏好",
            "偏好水洗耶加雪菲浅烘豆",
            "耶加雪菲,手冲",
            3,
            t0,
        )
        .unwrap();
    store
        .append_private_exchange("private_88888", "昨天买了滤杯", "滤杯到了记得先烫一下滤纸", t0 - 60)
        .unwrap();

    // 预置群聊动态笔记与前序群聊上下文
    store
        .upsert_memory_note(
            "group_70001",
            "咖啡偏好",
            "老B只喝深烘美式",
            "深烘,咖啡",
            3,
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
    let mut ws = connect_test_ws(addr, &cfg.onebot_token, 9811).await;

    // 1) 私聊 Turn 1：验证 system 纯静态、历史居中、时间与动态笔记在最新 user 头部！
    ws.send_event(json!({
        "post_type": "message", "message_type": "private",
        "message_id": "priv_kv_1", "user_id": 88888, "time": t0,
        "message": "今天冲了一杯耶加雪菲手冲"
    }));
    let _ = ws.recv_outbound().await;

    let p_req1 = priv_vcp.all_requests()[0].clone();
    let p_msgs1 = p_req1["messages"].as_array().unwrap();
    assert_eq!(p_msgs1.len(), 4, "应为 system + 2 条历史 + 最新 user");
    let p_sys1 = p_msgs1[0]["content"].as_str().unwrap();
    assert!(p_sys1.contains("私聊人设初始版") && p_sys1.contains("私聊常驻静态背景"));
    assert!(
        !p_sys1.contains("【当前北京时间】"),
        "私聊 system 严禁包含动态时间戳"
    );
    assert!(
        !p_sys1.contains("【本轮话题相关补充记忆】") && !p_sys1.contains("手冲豆偏好"),
        "私聊 system 严禁包含动态补充笔记"
    );
    assert_eq!(p_msgs1[1]["role"], "user");
    assert_eq!(p_msgs1[1]["content"], "昨天买了滤杯");
    assert_eq!(p_msgs1[2]["role"], "assistant");
    assert_eq!(p_msgs1[2]["content"], "滤杯到了记得先烫一下滤纸");

    let p_latest_user = p_msgs1[3]["content"].as_str().unwrap();
    assert!(
        p_latest_user.starts_with("【当前北京时间】"),
        "当前北京时间必须下移至最新 user 消息头部"
    );
    assert!(
        p_latest_user.contains("【本轮话题相关补充记忆】")
            && p_latest_user.contains("手冲豆偏好")
            && p_latest_user.ends_with("今天冲了一杯耶加雪菲手冲"),
        "动态笔记应位于最新 user 头部且在用户原话之前"
    );

    // 2) 私聊 Turn 2（跨 3 分钟）：验证 system 与前序 private_history 100% 字节一致！
    fake_now.store(t0 + 180, Ordering::SeqCst);
    ws.send_event(json!({
        "post_type": "message", "message_type": "private",
        "message_id": "priv_kv_2", "user_id": 88888, "time": t0 + 180,
        "message": "今晚吃啥"
    }));
    let _ = ws.recv_outbound().await;
    let p_req2 = priv_vcp.all_requests()[1].clone();
    let p_msgs2 = p_req2["messages"].as_array().unwrap();
    assert_eq!(
        p_msgs1[0]["content"], p_msgs2[0]["content"],
        "跨分钟私聊 system 前缀必须字节级 100% 一致"
    );
    assert_eq!(p_msgs1[1], p_msgs2[1]);
    assert_eq!(p_msgs1[2], p_msgs2[2]);

    // 3) 群聊布局校验：动态笔记必须位于 `{ctx}` 之后！
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "grp_kv_ctx", "user_id": 20001, "time": t0 + 180,
        "sender": { "card": "阿伟" },
        "message": "大家下午困不困呀"
    }));
    tokio::time::sleep(Duration::from_millis(60)).await;
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "grp_kv_ask", "user_id": 20002, "time": t0 + 185,
        "sender": { "card": "老B" },
        "message": [
            { "type": "at", "data": { "qq": "10001" } },
            { "type": "text", "data": { "text": " 给我整杯深烘咖啡提提神" } }
        ]
    }));
    let _ = ws.recv_outbound().await;
    let g_sys = grp_vcp.last_request().unwrap()["messages"][0]["content"]
        .as_str()
        .unwrap()
        .to_string();
    let ctx_pos = g_sys
        .find("大家下午困不困呀")
        .expect("群聊 system 应包含前序上下文 {ctx}");
    let dyn_pos = g_sys
        .find("【本轮话题相关补充记忆】")
        .expect("群聊命中深烘咖啡应挂载动态补充记忆");
    assert!(
        ctx_pos < dyn_pos,
        "群聊动态补充记忆必须位于 {{ctx}} 之后，以保护连续追问复用上下文前缀"
    );
}

/// Phase 3 (F.8): 记忆提炼引擎全链路回归——
/// 1) 独立 `MEMORY_DISTILL_MODEL=qwen3.7-plus`；
/// 2) 低信息密度批次 (< 12 条有效人类消息) 自动推进水位线并跳过 LLM 调用；
/// 3) SQLite 水位线跨重启无损拉取 > 25 条消息（突破短缓存窗口）；
/// 4) `format_existing_profiles_for_distill` 按 `user_id ASC` 且附按 `topic_key ASC` 排序的笔记目录；
/// 5) 邮箱 PII / 手机号 / `"号主"` / 运维调试词 / `peer_bot_qq` / `bot_qq` / 非数字 UID 均被硬护栏拦截；
/// 6) 档案无实质变化跳过写库不刷新 `updated_ts`；超 220 字智能截断完整保留末尾 `相处印象`！
#[tokio::test]
async fn test_v4_memory_distill_engine_watermark_density_model_sorting_and_guardrails() {
    use qq_companion_rs::store::{format_existing_profiles_for_distill, truncate_profile_summary};

    let tmp = TempDir::new().unwrap();
    let priv_vcp = MockVcpState::new("ok");
    let grp_vcp = MockVcpState::new(r#"{"profiles":[],"notes":[]}"#);
    let priv_url = spawn_mock_vcp(priv_vcp).await;
    let grp_url = spawn_mock_vcp(grp_vcp.clone()).await;

    let mut cfg = make_test_config(&tmp, priv_url, grp_url);
    cfg.vcp_group_agent = "qwen4-max".to_string();
    cfg.vcp_group_casual_agent = "qwen4-max".to_string();
    cfg.memory_distill_model = "qwen3.7-plus".to_string();
    cfg.memory_distill_min_interval_secs = 0;
    cfg.enable_long_term_memory = true;
    cfg.enable_image = true;
    cfg.group_context_messages = 10; // 故意缩小内存环形缓存到 10，验证 SQLite 水位线能无损拉取 30 条！
    cfg.group_window_min = 40;
    cfg.group_window_max = 60;
    cfg.memory_distill_batch_size = 15;
    cfg.group_debounce_ms = 0;

    let store = Store::open(&cfg.data_dir, cfg.timezone_offset_hours).unwrap();
    let now_ts = 1_767_200_000i64;

    // A) 验证 format_existing_profiles_for_distill 严格按 user_id ASC 且附 topic_key ASC 笔记目录
    store
        .upsert_memory_profile("group_sort", "30003", "丙", "", "摘要丙", now_ts + 30)
        .unwrap();
    store
        .upsert_memory_profile("group_sort", "10002", "甲", "", "摘要甲", now_ts + 10)
        .unwrap();
    store
        .upsert_memory_profile("group_sort", "20001", "乙", "", "摘要乙", now_ts + 20)
        .unwrap();
    store
        .upsert_memory_note("group_sort", "zebra话题", "z内容", "z", 3, now_ts)
        .unwrap();
    store
        .upsert_memory_note("group_sort", "alpha话题", "a内容", "a", 5, now_ts)
        .unwrap();
    store
        .upsert_memory_note("group_sort", "middle话题", "m内容", "m", 4, now_ts)
        .unwrap();
    let formatted = format_existing_profiles_for_distill(&store, "group_sort");
    let p1 = formatted.find("QQ:10002").unwrap();
    let p2 = formatted.find("QQ:20001").unwrap();
    let p3 = formatted.find("QQ:30003").unwrap();
    assert!(p1 < p2 && p2 < p3, "已有档案必须严格按 user_id ASC 排序");
    let n1 = formatted.find("[重要度5] topic_key=\"alpha话题\"").unwrap();
    let n2 = formatted.find("[重要度4] topic_key=\"middle话题\"").unwrap();
    let n3 = formatted.find("[重要度3] topic_key=\"zebra话题\"").unwrap();
    assert!(n1 < n2 && n2 < n3, "已有笔记目录必须严格按 topic_key ASC 排序");

    // B) 验证档案无实质变化时跳过写库不刷新 updated_ts
    let changed_again = store
        .upsert_memory_profile("group_sort", "10002", "甲", "", "摘要甲", now_ts + 999)
        .unwrap();
    assert!(!changed_again, "档案无实质变化必须跳过写库返回 false");
    let unchanged_rec = store
        .list_memory_profiles("group_sort")
        .unwrap()
        .into_iter()
        .find(|p| p.user_id == "10002")
        .unwrap();
    assert_eq!(
        unchanged_rec.updated_ts,
        now_ts + 10,
        "无实质变化绝不能刷新 updated_ts"
    );

    // C) 验证 220 字智能截断保底保留末尾 `相处印象`
    let long_prefix = "平时喜欢折腾硬件和自建家庭实验室，主力配置非常豪华，周末常去露营骑行顺便拍照剪片子，".repeat(7);
    let impression = "相处印象：嘴硬心软的老铁，半夜开黑最靠谱";
    let full_summary = format!("{long_prefix}；{impression}");
    assert!(full_summary.chars().count() > 220);
    let truncated = truncate_profile_summary(&full_summary, 220);
    assert!(truncated.chars().count() <= 220);
    assert!(
        truncated.ends_with(impression),
        "超 220 字截断必须优先裁剪前半段并完整保留末尾相处印象: {truncated}"
    );

    // D) 低信息密度批次 (< 12 条有效人类消息) -> 同行 Bot 不计入 pending_count，15 条低密度人类消息触发水位线推进且 0 次 LLM 调用！
    let svc1 = BridgeService::new(cfg.clone(), store.clone())
        .unwrap()
        .with_test_hooks(
            Arc::new(move || now_ts),
            Arc::new(|_| Some(0.99)),
            Duration::from_secs(2),
        );
    for i in 1..=20 {
        let (uid, content) = if i <= 5 {
            (77777, "同行机器人的长句子也不算有效人类消息")
        } else if i <= 15 {
            (20001, "哈哈哈") // <= 3 字极短水词
        } else {
            (20002, "[CQ:image,file=meme.png,sub_type=1]") // 纯表情包占位
        };
        svc1.handle_raw_ws_frame(
            json!({
                "post_type": "message", "message_type": "group", "group_id": 70001,
                "message_id": format!("low_density_{i}"), "user_id": uid, "time": now_ts + i,
                "sender": { "card": "水群友" },
                "message": content
            })
            .to_string(),
        );
        tokio::time::sleep(Duration::from_millis(8)).await;
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        grp_vcp.call_count(),
        0,
        "低信息密度批次（< 12 条有效人类消息）必须跳过 LLM 提炼调用"
    );
    let st_after_low = store.get_memory_distill_state("group_70001").unwrap();
    assert!(st_after_low.last_msg_id >= 20, "低密度批次应推进水位线");
    assert_eq!(st_after_low.pending_count, 0, "低密度批次应清零 pending_count");
    drop(svc1);

    // E) 水位线跨重启无损拉取 30 条（> 25 且 > group_context_messages=10）+ 独立模型 qwen3.7-plus + 全部写库硬护栏！
    cfg.memory_distill_batch_size = 30;
    let svc2 = BridgeService::new(cfg.clone(), store.clone())
        .unwrap()
        .with_test_hooks(
            Arc::new(move || now_ts + 100),
            Arc::new(|_| Some(0.99)),
            Duration::from_secs(2),
        );
    for i in 1..=15 {
        svc2.handle_raw_ws_frame(
            json!({
                "post_type": "message", "message_type": "group", "group_id": 70001,
                "message_id": format!("wm_msg_{i}"), "user_id": 20001, "time": now_ts + 100 + i,
                "sender": { "card": "阿伟" },
                "message": format!("第{i}条实质聊天记录，大家讨论周末去露营准备装备")
            })
            .to_string(),
        );
        tokio::time::sleep(Duration::from_millis(6)).await;
    }
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(
        store
            .get_memory_distill_state("group_70001")
            .unwrap()
            .pending_count,
        15,
        "重启前累计的 15 条计数必须持久化在 SQLite 中"
    );
    drop(svc2);

    // 模拟进程重启后重新打开同一个 SQLite 数据库，继续收到第 16..=30 条消息！
    let reopened = Store::open(&cfg.data_dir, cfg.timezone_offset_hours).unwrap();
    // 预置一条权威 `称呼:强哥` 定义，验证常规自动蒸馏绝不会因复读玩梗覆写已有权威称呼
    reopened
        .upsert_memory_note(
            "group_70001",
            "称呼:强哥",
            "群友阿伟(QQ:20001)的稳定外号",
            "强哥,阿伟",
            4,
            now_ts,
        )
        .unwrap();
    let svc3 = BridgeService::new(cfg.clone(), reopened.clone())
        .unwrap()
        .with_test_hooks(
            Arc::new(move || now_ts + 200),
            Arc::new(|_| Some(0.99)),
            Duration::from_secs(2),
        );

    // 构造包含各类污染样本 + 合法超长印象样本的提炼响应
    let long_valid_summary = format!(
        "{}；相处印象：嘴硬心软的老朋友，经常一起半夜打大乱斗",
        "主力机 14900KF 配 5080，周末爱去露营徒步和折腾机械键盘，".repeat(8)
    );
    grp_vcp.enqueue_reply(
        &json!({
            "profiles": [
                { "user_id": "10001", "display_name": "Bot自己", "aliases": "", "summary": "绝不应写入" },
                { "user_id": "77777", "display_name": "同行Bot", "aliases": "", "summary": "绝不应写入" },
                { "user_id": "99999", "display_name": "黑名单Bot", "aliases": "", "summary": "绝不应写入" },
                { "user_id": "not_digits", "display_name": "非法ID", "aliases": "", "summary": "绝不应写入" },
                { "user_id": "20010", "display_name": "邮箱泄露", "aliases": "", "summary": "常用邮箱 test.user@example.com" },
                { "user_id": "20011", "display_name": "手机泄露", "aliases": "", "summary": "手机号 13800138000 备用" },
                { "user_id": "20012", "display_name": "阿明", "aliases": "号主", "summary": "是群里的号主" },
                { "user_id": "20013", "display_name": "运维哥", "aliases": "", "summary": "每天看 API账单 和 Serper 反代" },
                { "user_id": "20001", "display_name": "阿伟", "aliases": "伟哥", "summary": long_valid_summary }
            ],
            "notes": [
                { "topic_key": "隐私邮箱", "content": "联系邮箱 test.user@example.com", "keywords": "邮箱", "importance": 4 },
                { "topic_key": "隐私手机", "content": "电话 13912345678", "keywords": "电话", "importance": 4 },
                { "topic_key": "称呼违规", "content": "号主昨天加班到两点", "keywords": "加班", "importance": 4 },
                { "topic_key": "运维杂音", "content": "SystemOne 配合 KV Cache 降低 Token账单", "keywords": "缓存", "importance": 4 },
                { "topic_key": "AI工具:模型计费", "content": "订阅版额度计算方式", "keywords": "计费", "importance": 3 },
                { "topic_key": "数码:显示器比价", "content": "群友讨论某款2K显示器价格", "keywords": "显示器", "importance": 3 },
                { "topic_key": "称呼:强哥", "content": "群友复读玩梗称强哥是神秘路人", "keywords": "强哥,复读", "importance": 3 },
                { "topic_key": "约定:周末露营", "content": "大家约定周日去千岛湖搭帐篷露营", "keywords": "千岛湖,露营", "importance": 4 }
            ]
        })
        .to_string(),
    );

    for i in 16..=30 {
        svc3.handle_raw_ws_frame(
            json!({
                "post_type": "message", "message_type": "group", "group_id": 70001,
                "message_id": format!("wm_msg_{i}"), "user_id": 20001, "time": now_ts + 200 + i,
                "sender": { "card": "阿伟" },
                "message": format!("第{i}条实质聊天记录，继续补充露营食材和帐篷清单")
            })
            .to_string(),
        );
        tokio::time::sleep(Duration::from_millis(6)).await;
    }
    tokio::time::sleep(Duration::from_millis(300)).await;

    let reqs = grp_vcp.all_requests();
    assert_eq!(reqs.len(), 1, "重启后补齐到 30 条应正好触发 1 次水位线记忆提炼");
    assert_eq!(
        reqs[0]["model"], "qwen3.7-plus",
        "后台记忆提炼必须优先使用独立配置的 MEMORY_DISTILL_MODEL=qwen3.7-plus"
    );
    assert_eq!(reqs[0]["enable_thinking"], false);
    let distill_user_msg = reqs[0]["messages"][1]["content"].as_str().unwrap();
    assert!(
        distill_user_msg.contains("第1条实质聊天记录")
            && distill_user_msg.contains("第30条实质聊天记录"),
        "SQLite 水位线必须无损拉取全部 30 条跨重启消息（远超 10 条内存缓存与 25 条旧上限）"
    );

    let saved_profiles = reopened.list_memory_profiles("group_70001").unwrap();
    assert_eq!(
        saved_profiles.len(),
        1,
        "所有非法/Bot/PII/号主/运维档案均应被硬护栏拦截，仅保留 1 条合法档案"
    );
    assert_eq!(saved_profiles[0].user_id, "20001");
    assert!(saved_profiles[0].summary.chars().count() <= 220);
    assert!(
        saved_profiles[0]
            .summary
            .ends_with("相处印象：嘴硬心软的老朋友，经常一起半夜打大乱斗"),
        "写入的合法超长档案必须智能截断并完整保留末尾相处印象"
    );

    let saved_notes = reopened.list_memory_notes("group_70001").unwrap();
    assert_eq!(
        saved_notes.len(),
        2,
        "所有含 PII/号主/运维/非白名单杂项的笔记均应被拦截，且已有称呼定义不被常规蒸馏覆写，仅留原称呼+1条白名单约定: {saved_notes:?}"
    );
    let alias_note = saved_notes
        .iter()
        .find(|n| n.topic_key == "称呼:强哥")
        .expect("已有权威称呼笔记必须保留");
    assert_eq!(
        alias_note.content, "群友阿伟(QQ:20001)的稳定外号",
        "常规自动蒸馏不得覆写已有称呼定义"
    );
    assert!(
        saved_notes.iter().any(|n| n.topic_key == "约定:周末露营"),
        "白名单前缀约定笔记应正常入库"
    );

    // F) 验证 Bug 6（私聊记忆提炼同样执行 bot_qq/peer_bot_qq/PII/号主护栏）+ DashScope 未配 MEMORY_DISTILL_MODEL 时默认 qwen3.7-plus
    let priv_vcp2 = MockVcpState::new("记下啦");
    let priv_url2 = spawn_mock_vcp(priv_vcp2.clone()).await;
    let mut cfg_priv = make_test_config(&tmp, priv_url2, cfg.vcp_group_base_url.clone());
    cfg_priv.vcp_private_agent = "qwen4-max".to_string();
    cfg_priv.memory_distill_model = String::new(); // 留空 -> DashScope 应默认回落 qwen3.7-plus
    cfg_priv.enable_long_term_memory = true;
    cfg_priv.private_debounce_ms = 0;
    cfg_priv.private_daily_limit = 20;
    cfg_priv.model_call_daily_limit = 40;
    let svc_priv = BridgeService::new(cfg_priv.clone(), reopened.clone())
        .unwrap()
        .with_test_hooks(
            Arc::new(move || now_ts + 400),
            Arc::new(|_| Some(0.99)),
            Duration::from_secs(2),
        );
    let priv_addr = spawn_bridge(svc_priv).await;
    let mut priv_ws = connect_test_ws(priv_addr, &cfg_priv.onebot_token, 9841).await;
    priv_vcp2.enqueue_reply("好嘞记下啦");
    priv_vcp2.enqueue_reply(
        &json!({
            "profiles": [
                { "user_id": "10001", "display_name": "Bot自己", "aliases": "", "summary": "绝不应写入私聊档案" },
                { "user_id": "77777", "display_name": "同行Bot", "aliases": "", "summary": "绝不应写入私聊档案" },
                { "user_id": "88888", "display_name": "阿明", "aliases": "明哥", "summary": "每晚十一点半睡觉，相处印象：聊得来的老熟人" }
            ],
            "notes": [
                { "topic_key": "私聊邮箱", "content": "test.user@example.com", "keywords": "邮箱", "importance": 5 },
                { "topic_key": "作息约定", "content": "十一点半前提醒早点休息", "keywords": "睡觉,作息", "importance": 5 }
            ]
        })
        .to_string(),
    );
    priv_ws.send_event(json!({
        "post_type": "message", "message_type": "private",
        "message_id": "priv_distill_guard", "user_id": 88888, "time": now_ts + 400,
        "sender": { "nickname": "阿明" },
        "message": "帮我记住我每晚十一点半睡觉"
    }));
    let _ = priv_ws.recv_outbound().await;
    tokio::time::sleep(Duration::from_millis(260)).await;

    let p_reqs = priv_vcp2.all_requests();
    assert_eq!(p_reqs.len(), 2, "私聊显式记住应触发 1 次回复 + 1 次后台提炼");
    assert_eq!(
        p_reqs[1]["model"], "qwen3.7-plus",
        "DashScope 后端且 MEMORY_DISTILL_MODEL 为空时应默认使用 qwen3.7-plus"
    );
    let priv_profiles = reopened.list_memory_profiles("private_88888").unwrap();
    assert_eq!(priv_profiles.len(), 1);
    assert_eq!(priv_profiles[0].user_id, "88888");
    let priv_notes = reopened.list_memory_notes("private_88888").unwrap();
    assert_eq!(priv_notes.len(), 1);
    assert_eq!(priv_notes[0].topic_key, "作息约定");
}

/// Phase 3 (F.9): 精准动态召回——
/// `"56"` 不再误命中 `QQ:10056001` 或时间戳；单喊 `"小星"` / Bot 别名不再误拉无关动态笔记；
/// 真实话题关键词正常召回；且 `BridgeService` 构建 `query_blob` 不混入元数据与 Bot 自语。
#[tokio::test]
async fn test_v4_precision_dynamic_recall_no_false_hits() {
    let tmp = TempDir::new().unwrap();
    let priv_vcp = MockVcpState::new("私聊");
    let grp_vcp = MockVcpState::new("正常回复");
    let priv_url = spawn_mock_vcp(priv_vcp).await;
    let grp_url = spawn_mock_vcp(grp_vcp.clone()).await;

    let mut cfg = make_test_config(&tmp, priv_url, grp_url);
    cfg.enable_long_term_memory = true;
    cfg.bot_aliases = vec!["小星".to_string(), "猫猫".to_string(), "助手".to_string()];
    cfg.group_debounce_ms = 0;
    cfg.user_cooldown_seconds = 0;
    cfg.group_daily_limit = 20;
    cfg.model_call_daily_limit = 40;

    let store = Store::open(&cfg.data_dir, cfg.timezone_offset_hours).unwrap();
    let now_ts = 1_767_300_000i64;

    store
        .upsert_memory_note(
            "group_70001",
            "公路编号",
            "56号公路风景很美适合自驾游",
            "56,自驾游",
            3,
            now_ts,
        )
        .unwrap();
    store
        .upsert_memory_note(
            "group_70001",
            "小星趣事",
            "群里关于小星的无关旧笔记",
            "小星,星澜,助手,机器人,猫猫",
            3,
            now_ts,
        )
        .unwrap();
    store
        .upsert_memory_note(
            "group_70001",
            "显卡升级",
            "阿杰装了RTX 5080主力机",
            "5080,显卡",
            3,
            now_ts,
        )
        .unwrap();
    store
        .upsert_memory_note(
            "group_70001",
            "开黑游戏",
            "周末晚上一起打LOL大乱斗",
            "lol",
            3,
            now_ts,
        )
        .unwrap();

    // 1) Store 层精准匹配校验
    let r_qq = store
        .recall_memory_split(
            "group_70001",
            "[12:34:56] 阿明(QQ:10056001): 今晚吃点啥",
            now_ts,
            10,
            4,
            &cfg.bot_aliases,
        )
        .unwrap();
    assert!(
        r_qq.dynamic_notes_block.is_none(),
        "短纯数字关键词 \"56\" 绝不能误命中 QQ:10056001 或时间戳 [12:34:56]"
    );

    let r_alias = store
        .recall_memory_split(
            "group_70001",
            "小星 在吗？猫猫 和 助手 出来唠嗑",
            now_ts,
            10,
            4,
            &cfg.bot_aliases,
        )
        .unwrap();
    assert!(
        r_alias.dynamic_notes_block.is_none(),
        "单喊 Bot 自身别名（小星/猫猫/助手）绝不能单独触发无关动态笔记"
    );

    let r_ascii_boundary = store
        .recall_memory_split(
            "group_70001",
            "买了一根 lollipop 和编号 15080999",
            now_ts,
            10,
            4,
            &cfg.bot_aliases,
        )
        .unwrap();
    assert!(
        r_ascii_boundary.dynamic_notes_block.is_none(),
        "ASCII 词边界与纯数字边界应阻止 lol 命中 lollipop、5080 命中 15080999"
    );

    let r_real = store
        .recall_memory_split(
            "group_70001",
            "小星，阿杰那张 5080 跑 LOL 帧数稳吗",
            now_ts,
            10,
            4,
            &cfg.bot_aliases,
        )
        .unwrap();
    let dyn_real = r_real
        .dynamic_notes_block
        .expect("真实话题关键词 5080 与 LOL 应正常召回");
    assert!(dyn_real.contains("显卡升级") && dyn_real.contains("开黑游戏"));
    assert!(!dyn_real.contains("小星趣事"));
    assert!(!dyn_real.contains("公路编号"));

    // 2) 端到端 BridgeService 校验：群友 QQ:10056001 单喊“小星今晚吃啥”，且 Bot 前一轮自语包含“自驾游” -> 均不误召回动态笔记！
    let svc = BridgeService::new(cfg.clone(), store)
        .unwrap()
        .with_test_hooks(
            Arc::new(move || now_ts),
            Arc::new(|_| Some(0.99)),
            Duration::from_secs(2),
        );
    let addr = spawn_bridge(svc).await;
    let mut ws = connect_test_ws(addr, &cfg.onebot_token, 9821).await;

    // 先让 Bot 回复一条包含“自驾游”的消息进入群缓冲区
    grp_vcp.enqueue_reply("周末适合去自驾游散心");
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "bot_seed_self", "user_id": 10056001, "time": now_ts,
        "sender": { "card": "阿明" },
        "message": [
            { "type": "at", "data": { "qq": "10001" } },
            { "type": "text", "data": { "text": " 周末有啥好玩的" } }
        ]
    }));
    let _ = ws.recv_outbound().await;

    // 下一轮同一位 QQ:10056001 群友只喊“小星今晚吃啥” -> 绝不能靠 QQ 里的 56、Bot 自语里的“自驾游”或别名“小星”拉出动态笔记！
    grp_vcp.enqueue_reply("吃碗热乎的拉面吧");
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "no_false_recall_turn", "user_id": 10056001, "time": now_ts + 5,
        "sender": { "card": "阿明" },
        "message": [
            { "type": "at", "data": { "qq": "10001" } },
            { "type": "text", "data": { "text": " 小星今晚吃啥" } }
        ]
    }));
    let _ = ws.recv_outbound().await;
    let last_sys = grp_vcp.last_request().unwrap()["messages"][0]["content"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        !last_sys.contains("【本轮话题相关补充记忆】"),
        "QQ号/时间戳/Bot自语/Bot别名均不得误触发动态补充记忆: {last_sys}"
    );
}
