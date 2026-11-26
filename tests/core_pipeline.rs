mod common;

use common::{
    connect_test_ws, connect_test_ws_bearer, make_test_config, spawn_bridge, spawn_mock_vcp,
    MockVcpState,
};
use qq_companion_rs::service::BridgeService;
use qq_companion_rs::store::Store;
use serde_json::json;
use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tempfile::TempDir;
use tokio_tungstenite::connect_async;

/// 1. 启动强校验测试：拒绝空密钥、默认示例密钥与自循环 QQ 配置
#[test]
fn test_config_validation_guards() {
    let tmp = TempDir::new().unwrap();
    let mut cfg = make_test_config(
        &tmp,
        "http://127.0.0.1:6005/v1".into(),
        "http://127.0.0.1:6006/v1".into(),
    );

    cfg.onebot_token = "change-me-to-a-long-random-secret".to_string();
    assert!(cfg.validate().is_err(), "示例默认 Token 必须拒绝启动");

    cfg.onebot_token = "short".to_string();
    assert!(cfg.validate().is_err(), "过短 Token 必须拒绝启动");

    cfg.onebot_token = "valid-strong-token-123".to_string();
    cfg.bot_qq = cfg.owner_qq.clone();
    assert!(
        cfg.validate().is_err(),
        "BOT_QQ 与 OWNER_QQ 相同必须拒绝启动"
    );

    cfg.bot_qq = "10001".to_string();
    cfg.memory_distill_min_interval_secs = -1;
    assert!(
        cfg.validate().is_err(),
        "MEMORY_DISTILL_MIN_INTERVAL_SECS 为负数必须拒绝启动"
    );
    cfg.memory_distill_min_interval_secs = 0;
    assert!(cfg.validate().is_ok());
}

/// 1.5 反“鱼八股”代码级捂嘴闸门与 QQ Markdown 清洗专项测试
#[test]
fn test_anti_fish_eight_legged_and_markdown_strip() {
    use qq_companion_rs::formatter::sanitize_and_format_reply;
    use qq_companion_rs::models::{FormattedReply, TriggerKind};

    let cliches = vec!["这个我认".to_string(), "这话我收下".to_string()];

    // 1) 5% 随机插话里出现“这个我认” -> 当场捂嘴拦截！
    let r1 = sanitize_and_format_reply(
        "要说这波操作确实下头，这个我认",
        TriggerKind::GroupRandom,
        2,
        450,
        80,
        &cliches,
    );
    assert_eq!(
        r1,
        FormattedReply::ClicheOrEssayVetoed("banned_fish_cliche_detected")
    );

    // 2) 5% 随机插话突然飙 1. 2. 公文清单 -> 当场捂嘴拦截！
    let r2 = sanitize_and_format_reply(
        "我有两点看法：\n1. 首先要调整心态\n2. 其次要早点休息",
        TriggerKind::GroupRandom,
        2,
        450,
        80,
        &cliches,
    );
    assert_eq!(
        r2,
        FormattedReply::ClicheOrEssayVetoed("random_reply_bullet_list")
    );

    // 3) 5% 随机插话超过 80 字长篇小作文 -> 当场捂嘴拦截！
    let long_essay = "在某种意义上这体现了一种当代年轻人的精神困境，".repeat(5);
    let r3 = sanitize_and_format_reply(
        &long_essay,
        TriggerKind::GroupRandom,
        2,
        450,
        80,
        &cliches,
    );
    assert_eq!(
        r3,
        FormattedReply::ClicheOrEssayVetoed("random_reply_too_long_essay")
    );

    // 4) 正常回复自动剥离一眼假 AI 的 **加粗星号**，但保留 ``` 代码块内部星号
    let r4 = sanitize_and_format_reply(
        "直接买 **2K 高刷** 就行，参考命令：\n```bash\necho **keep**\n```",
        TriggerKind::GroupMention,
        2,
        450,
        80,
        &cliches,
    );
    assert_eq!(
        r4,
        FormattedReply::Reply(vec![
            "直接买 2K 高刷 就行，参考命令：\n```bash\necho **keep**\n```".to_string()
        ])
    );

    // 5) 自动清洗“赛博豆包”口癖：剥离句首“好家伙，”、句尾干笑“哈哈”与句末冷硬句号“。”，并支持 WAIT 静默
    let r5 = sanitize_and_format_reply(
        "好家伙，装两个大作就得连夜卸载微信了哈哈。",
        TriggerKind::GroupMention,
        2,
        450,
        38,
        &cliches,
    );
    assert_eq!(
        r5,
        FormattedReply::Reply(vec!["装两个大作就得连夜卸载微信了".to_string()])
    );
    assert_eq!(
        sanitize_and_format_reply("WAIT", TriggerKind::GroupFollowUp, 2, 450, 38, &cliches),
        FormattedReply::Silent
    );
}

/// 2. 端到端全链路验收测试（覆盖交接方案第 16.1 & 16.2 节全部核心验收项）
#[tokio::test]
async fn test_full_end_to_end_acceptance_suite() {
    let tmp = TempDir::new().unwrap();
    let priv_vcp = MockVcpState::new("主人你好呀～");
    let grp_vcp = MockVcpState::new("群友们好！");

    let priv_url = spawn_mock_vcp(priv_vcp.clone()).await;
    let grp_url = spawn_mock_vcp(grp_vcp.clone()).await;

    let cfg = make_test_config(&tmp, priv_url, grp_url);
    let store = Store::open(&cfg.data_dir, cfg.timezone_offset_hours).unwrap();

    let fake_now = Arc::new(AtomicI64::new(1_763_462_400)); // 2026-11-18
    let now_clone = fake_now.clone();

    let roll_map: Arc<Mutex<HashMap<String, f64>>> = Arc::new(Mutex::new(HashMap::new()));
    let roll_map_clone = roll_map.clone();

    let svc = BridgeService::new(cfg.clone(), store.clone())
        .unwrap()
        .with_test_hooks(
            Arc::new(move || now_clone.load(Ordering::SeqCst)),
            Arc::new(move |msg| {
                roll_map_clone
                    .lock()
                    .unwrap()
                    .get(&msg.platform_message_id)
                    .copied()
            }),
            Duration::from_secs(2),
        );

    let bridge_addr = spawn_bridge(svc.clone()).await;

    // --- 验收 A：未授权 WebSocket 连接必须被 401 拦截 ---
    let bad_url = format!("ws://{bridge_addr}/onebot/v11/ws");
    let bad_res = connect_async(&bad_url).await;
    assert!(bad_res.is_err(), "无 Token 的 WebSocket 连接必须被拒绝");

    // --- 验收 B：带正确 Bearer Token 的模拟 NapCat 成功连入 ---
    let mut ws = connect_test_ws_bearer(bridge_addr, &cfg.onebot_token, 9001).await;

    // --- 验收 C：陌生人私聊、非白名单群、机器人自己、其他黑名单 Bot 全部零调用拦截 ---
    for ignored_event in [
        // 陌生人私聊
        json!({
            "post_type": "message", "message_type": "private",
            "message_id": "m_stranger", "user_id": 55555, "time": fake_now.load(Ordering::SeqCst),
            "message": [{"type": "text", "data": {"text": "在吗美女"}}]
        }),
        // 非白名单群
        json!({
            "post_type": "message", "message_type": "group", "group_id": 999999,
            "message_id": "m_bad_group", "user_id": 20001, "time": fake_now.load(Ordering::SeqCst),
            "message": [{"type": "at", "data": {"qq": "10001"}}, {"type": "text", "data": {"text": "出来玩"}}]
        }),
        // 机器人自身消息（防自循环）
        json!({
            "post_type": "message", "message_type": "group", "group_id": 70001,
            "message_id": "m_self", "user_id": 10001, "time": fake_now.load(Ordering::SeqCst),
            "message": "猫猫自己说的话"
        }),
        // 其他机器人账号消息（防 Bot 互聊死循环）
        json!({
            "post_type": "message", "message_type": "group", "group_id": 70001,
            "message_id": "m_other_bot", "user_id": 99999, "time": fake_now.load(Ordering::SeqCst),
            "message": "猫猫你好"
        }),
        // 断线重连补发的过期旧消息（超过 60 秒 TTL）
        json!({
            "post_type": "message", "message_type": "private",
            "message_id": "m_expired", "user_id": 88888, "time": fake_now.load(Ordering::SeqCst) - 180,
            "message": "三分钟前的旧消息"
        }),
        // 第一阶段未开放的纯图片普通群消息
        json!({
            "post_type": "message", "message_type": "group", "group_id": 70001,
            "message_id": "m_img_only", "user_id": 20001, "time": fake_now.load(Ordering::SeqCst),
            "message": [{"type": "image", "data": {"file": "meme.jpg"}}]
        }),
    ] {
        ws.send_event(ignored_event);
    }

    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(priv_vcp.call_count(), 0, "非法私聊/过期消息绝不能调用私聊 VCP");
    assert_eq!(grp_vcp.call_count(), 0, "非白名单/自身/图片消息绝不能调用群聊 VCP");
    assert!(ws.try_recv_outbound().is_err(), "被过滤消息绝不能向 QQ 发任何内容");

    // --- 验收 D：主号私聊路由到 vcp-private + 剥离 <think> 思考块 + 提示词热更新 ---
    std::fs::write(&cfg.private_persona_file, "私聊热更新后人设：温柔猫娘").unwrap();
    priv_vcp.enqueue_reply("<think>这是内部思考过程不能发出去</think>抱抱主人～");

    ws.send_event(json!({
        "post_type": "message", "message_type": "private",
        "message_id": "p_1", "user_id": 88888, "time": fake_now.load(Ordering::SeqCst),
        "message": "今天工作好累呀（这是私聊秘密暗号XYZ）"
    }));

    let sent_priv = ws.recv_outbound().await;
    assert_eq!(sent_priv["action"], "send_private_msg");
    assert_eq!(sent_priv["params"]["user_id"], 88888);
    assert_eq!(sent_priv["params"]["message"][0]["data"]["text"], "抱抱主人～");
    assert_eq!(priv_vcp.call_count(), 1);
    assert_eq!(grp_vcp.call_count(), 0, "私聊绝不能触碰群聊 VCP");
    let priv_req = priv_vcp.last_request().unwrap();
    assert!(
        priv_req["messages"][0]["content"]
            .as_str()
            .unwrap()
            .contains("温柔猫娘"),
        "修改 prompts/*.md 后无需重启即刻热生效"
    );
    assert!(
        !priv_req.to_string().contains("deepseek_web_search")
            && !priv_req.to_string().contains("lookup_meme"),
        "私聊不应暴露已下线的 DeepSeek 私有工具或 lookup_meme"
    );

    // --- 验收 E：普通群消息未抽中 5% -> 写入群缓存但零模型调用 ---
    roll_map.lock().unwrap().insert("g_miss_1".to_string(), 0.42); // >= 0.05 未命中
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "g_miss_1", "user_id": 20001, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "阿伟", "nickname": "Awei" },
        "message": "今晚大家吃火锅还是烤肉呀"
    }));
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert_eq!(grp_vcp.call_count(), 0, "未抽中的普通群消息必须零 API 调用");

    // 同一消息重试投递（即使把预设骰子改成 0.01，也必须复用首次落库的未命中结果，绝不二次抽样！）
    roll_map.lock().unwrap().insert("g_miss_1".to_string(), 0.01);
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "g_miss_1", "user_id": 20001, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "阿伟" },
        "message": "今晚大家吃火锅还是烤肉呀"
    }));
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert_eq!(grp_vcp.call_count(), 0, "同一消息重试严禁重新抽样！");

    // --- 验收 F：普通群消息命中 5% 抽样 -> 携带刚才阿伟的上下文调用群 VCP，且绝不含私聊秘密 ---
    fake_now.fetch_add(25, Ordering::SeqCst);
    roll_map.lock().unwrap().insert("g_hit_1".to_string(), 0.02); // < 0.05 命中！
    grp_vcp.enqueue_reply("投火锅一票！");

    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "g_hit_1", "user_id": 20002, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "nickname": "小林" },
        "message": "我好饿啊快决定"
    }));

    let sent_grp = ws.recv_outbound().await;
    assert_eq!(sent_grp["action"], "send_group_msg");
    assert_eq!(sent_grp["params"]["group_id"], 70001);
    assert_eq!(sent_grp["params"]["message"][0]["data"]["text"], "投火锅一票！");

    let grp_req_str = grp_vcp.last_request().unwrap().to_string();
    assert!(
        grp_req_str.contains("阿伟(QQ:20001): 今晚大家吃火锅还是烤肉呀"),
        "群上下文应携带前序缓存并明确区分发言者昵称与QQ"
    );
    assert!(
        grp_req_str.contains("小林(QQ:20002)"),
        "当前发言者身份必须清晰标记"
    );
    assert!(
        !grp_req_str.contains("私聊秘密暗号XYZ"),
        "私聊内容严禁出现在群聊上下文中"
    );
    assert!(
        !grp_req_str.contains("deepseek_web_search")
            && !grp_req_str.contains("lookup_meme"),
        "群聊应保持精简稳定工具 schema（不含已下线 DeepSeek 工具与 lookup_meme）"
    );

    // --- 验收 G：15 分钟群随机冷却 + 同用户 20 秒冷却生效 ---
    fake_now.fetch_add(5, Ordering::SeqCst);
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "g_at_user_cd", "user_id": 20002, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "nickname": "小林" },
        "message": "猫猫快理我"
    }));
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert_eq!(grp_vcp.call_count(), 1, "同用户 20 秒冷却期内连续点名必须被拦截");

    fake_now.fetch_add(25, Ordering::SeqCst);
    roll_map
        .lock()
        .unwrap()
        .insert("g_hit_cd".to_string(), 0.01);
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "g_hit_cd", "user_id": 20003, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "nickname": "小张" },
        "message": "那我们七点出发吧"
    }));
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert_eq!(grp_vcp.call_count(), 1, "15分钟随机冷却期内不得再次随机调用模型");

    // --- 验收 H：群内 @ / 昵称点名触发 `<NO_REPLY>` 静默（自动还原用户冷却不误锁）与混杂标记安全丢弃 ---
    fake_now.fetch_add(30, Ordering::SeqCst);
    grp_vcp.enqueue_reply("  <NO_REPLY>\n ");
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "g_at_silent", "user_id": 20003, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "nickname": "小张" },
        "message": "[CQ:at,qq=10001] 路过测试一下"
    }));
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(grp_vcp.call_count(), 2, "@点名应调用群 VCP 判断");
    assert!(
        ws.try_recv_outbound().is_err(),
        "<NO_REPLY> 必须保持静默，严禁发到 QQ 群"
    );
    assert_eq!(
        store.get_cooldown_ts("user:group:70001:20003").unwrap(),
        None,
        "<NO_REPLY> 静默后必须还原该用户冷却，绝不误锁 20 秒"
    );
    fake_now.fetch_add(5, Ordering::SeqCst);

    // 推进 25 秒后测试 `<NO_REPLY>` 混杂其他文本异常丢弃 + 长消息自动拆分为最多 2 段
    fake_now.fetch_add(25, Ordering::SeqCst);
    grp_vcp.enqueue_reply("好的我不说话 <NO_REPLY>");
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "g_mixed_anomaly", "user_id": 20004, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "nickname": "小李" },
        "message": "猫猫闭嘴哈哈"
    }));
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(grp_vcp.call_count(), 3);
    assert!(
        ws.try_recv_outbound().is_err(),
        "混杂了 <NO_REPLY> 的异常文本必须按规范丢弃，绝不外泄"
    );

    // --- 验收 I：群配额耗尽后（group_daily_limit = 4），群聊自动停手，但号主私聊保底池依然畅通！ ---
    fake_now.fetch_add(30, Ordering::SeqCst);
    // 第 4 次群调用：顺便验证超长回复自动拆成 2 条消息（max_segment_chars = 40, max_reply_segments = 2）
    grp_vcp.enqueue_reply("第一段话刚好用来测试自然句号切分功能，看看能不能优雅断开。第二段话接着把剩下的意思表达完整，绝对不会刷屏超过两条！");
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "g_long_4", "user_id": 20005, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "nickname": "老王" },
        "message": "猫猫展开讲讲"
    }));

    let seg1 = ws.recv_outbound().await;
    let seg2 = ws.recv_outbound().await;
    assert!(seg1["params"]["message"][0]["data"]["text"]
        .as_str()
        .unwrap()
        .contains("第一段话"));
    assert!(seg2["params"]["message"][0]["data"]["text"]
        .as_str()
        .unwrap()
        .contains("第二段话"));
    assert_eq!(grp_vcp.call_count(), 4);

    // 第 5 次群 @ 点名：已达 group_daily_limit = 4，必须被配额锁拦下！
    fake_now.fetch_add(30, Ordering::SeqCst);
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "g_over_quota", "user_id": 20006, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "nickname": "群水王" },
        "message": "猫猫还在吗"
    }));
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(grp_vcp.call_count(), 4, "超过群每日配额后严禁继续调用模型");

    // 此时号主发私聊 -> 依然正常回复（验证分池保底设计生效！）
    priv_vcp.enqueue_reply("群里太吵休息啦，但主人的私聊随时都在哦！");
    ws.send_event(json!({
        "post_type": "message", "message_type": "private",
        "message_id": "p_still_works", "user_id": 88888, "time": fake_now.load(Ordering::SeqCst),
        "message": "群里额度用完啦？还能跟我私聊吗"
    }));

    let priv_after = ws.recv_outbound().await;
    assert_eq!(
        priv_after["params"]["message"][0]["data"]["text"],
        "群里太吵休息啦，但主人的私聊随时都在哦！"
    );
    assert_eq!(priv_vcp.call_count(), 2);

    // 等待最后一条消息的 echo 回执落库完成
    tokio::time::sleep(Duration::from_millis(40)).await;

    // --- 验收 J：核对 /metrics 账单统计指标 ---
    let snap = store
        .metrics_snapshot(fake_now.load(Ordering::SeqCst))
        .unwrap();
    assert_eq!(snap.private_model_calls, 2);
    assert_eq!(snap.group_model_calls, 4);
    assert_eq!(snap.global_model_calls, 6);
    assert_eq!(snap.silent_no_replies, 2); // 1 次标准 <NO_REPLY> + 1 次混杂拦截
    assert_eq!(snap.actual_qq_replies, 4); // 2 轮私聊 + 1 轮随机 + 1 轮长文（按逻辑回复回合计数，不按分段膨胀）
    assert_eq!(snap.input_tokens, 6 * 120);
    assert_eq!(snap.output_tokens, 6 * 25);
}

/// 3. 断线重发免二次扣费 + Bridge 重启状态持久化验收测试
#[tokio::test]
async fn test_ws_failure_cached_resend_and_restart_persistence() {
    let tmp = TempDir::new().unwrap();
    let priv_vcp = MockVcpState::new("已缓存不重复扣费的回复");
    let grp_vcp = MockVcpState::new("群回复");

    let priv_url = spawn_mock_vcp(priv_vcp.clone()).await;
    let grp_url = spawn_mock_vcp(grp_vcp.clone()).await;
    let cfg = make_test_config(&tmp, priv_url, grp_url);

    let now_ts = 1_763_470_000i64;
    let store = Store::open(&cfg.data_dir, cfg.timezone_offset_hours).unwrap();
    let svc = BridgeService::new(cfg.clone(), store.clone())
        .unwrap()
        .with_test_hooks(
            Arc::new(move || now_ts),
            Arc::new(|_| None),
            Duration::from_millis(200),
        );

    // 1. 当前未连 NapCat WS，模拟一条私聊进入处理 -> VCP 成功调用 1 次，但因 WS 离线发送失败
    svc.handle_raw_ws_frame(
        json!({
            "post_type": "message", "message_type": "private",
            "message_id": "p_retry_safe", "user_id": 88888, "time": now_ts,
            "message": "网络闪断时发的话"
        })
        .to_string(),
    );
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(priv_vcp.call_count(), 1, "首次处理正常调用一次 VCP");

    // 2. 模拟 Bridge 进程重启（重新打开同一磁盘 SQLite 数据库），并接入恢复后的 NapCat WS
    drop(svc);
    let reopened_store = Store::open(&cfg.data_dir, cfg.timezone_offset_hours).unwrap();
    let restarted_svc = BridgeService::new(cfg.clone(), reopened_store.clone())
        .unwrap()
        .with_test_hooks(
            Arc::new(move || now_ts + 5),
            Arc::new(|_| None),
            Duration::from_secs(2),
        );

    let addr = spawn_bridge(restarted_svc.clone()).await;
    let mut ws = connect_test_ws(addr, &cfg.onebot_token, 9051).await;

    // 3. NapCat 重连后补发刚才同一条消息 ID -> Bridge 直接发送缓存文本，VCP 调用次数仍保持为 1！
    restarted_svc.handle_raw_ws_frame(
        json!({
            "post_type": "message", "message_type": "private",
            "message_id": "p_retry_safe", "user_id": 88888, "time": now_ts,
            "message": "网络闪断时发的话"
        })
        .to_string(),
    );

    let resent = ws.recv_outbound().await;
    assert_eq!(
        resent["params"]["message"][0]["data"]["text"],
        "已缓存不重复扣费的回复"
    );
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert_eq!(
        priv_vcp.call_count(),
        1,
        "重发未送达消息时严禁再次调用 VCP 重复扣费！"
    );

    // 4. 第三次再收到同一条消息（已送达状态） -> 彻底静默忽略
    restarted_svc.handle_raw_ws_frame(
        json!({
            "post_type": "message", "message_type": "private",
            "message_id": "p_retry_safe", "user_id": 88888, "time": now_ts,
            "message": "网络闪断时发的话"
        })
        .to_string(),
    );
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert!(
        ws.try_recv_outbound().is_err(),
        "已送达消息重启后绝不重复回复"
    );
}

#[tokio::test]
async fn test_long_group_reply_folds_to_forward_card() {
    let tmp = TempDir::new().unwrap();
    let long_answer = "AstrBot 的核心优点其实挺明确的，主要有这几块：\n\n\
第一是部署和跨平台特别省心。它自带 Web 可视化管理后台，Docker 一键就能起，同一个面板可以同时挂 QQ、微信、Telegram、飞书这些消息平台，不用每个平台单独写桥接脚本。\n\n\
第二是插件和模型生态丰富。主流大模型 API（DeepSeek、Gemini、OpenAI、本地 Ollama）都能在后台点点鼠标直接切换，而且社区现成插件非常多，像联网搜索、识图、定时任务、知识库都能直接装。\n\n\
不过如果你特别看重极致的群聊拟人 RP 节奏（像读空气、防话唠防串台），它默认配置偏功能助手型，需要自己再花点心思微调提示词和触发器。";

    let priv_vcp = MockVcpState::new("私聊");
    let grp_vcp = MockVcpState::new(long_answer);
    let priv_url = spawn_mock_vcp(priv_vcp).await;
    let grp_url = spawn_mock_vcp(grp_vcp.clone()).await;

    let mut cfg = make_test_config(&tmp, priv_url, grp_url);
    cfg.max_reply_segments = 4;
    cfg.max_segment_chars = 600;
    cfg.forward_fold_chars = 180;

    let store = Store::open(&cfg.data_dir, cfg.timezone_offset_hours).unwrap();
    let now_ts = 1_763_900_000i64;
    let svc = BridgeService::new(cfg.clone(), store)
        .unwrap()
        .with_test_hooks(
            Arc::new(move || now_ts),
            Arc::new(|_| Some(0.10)),
            Duration::from_secs(2),
        );

    let addr = spawn_bridge(svc).await;
    let mut ws = connect_test_ws(addr, &cfg.onebot_token, 9201).await;

    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "fwd_1", "user_id": 20001, "time": now_ts,
        "sender": { "card": "博士" },
        "message": [
            { "type": "at", "data": { "qq": "10001" } },
            { "type": "text", "data": { "text": " astrbot 有什么优点吗" } }
        ]
    }));

    let out = ws.recv_outbound().await;
    assert_eq!(
        out["action"], "send_group_forward_msg",
        "超过阈值字数的群长回复必须自动折叠为 QQ 合并转发卡片"
    );
    assert_eq!(out["params"]["group_id"], 70001);
    let nodes = out["params"]["messages"].as_array().unwrap();
    assert!(!nodes.is_empty(), "折叠卡片至少应包含 1 个 node 节点");
    assert_eq!(nodes[0]["type"], "node");
    assert_eq!(nodes[0]["data"]["user_id"], "10001");
}

/// 9. 小星 2.0：QQ 分享卡片确定性解析（B站小程序 / 小红书图文 / 合并转发 + CQ 码）
#[test]
fn test_v2_qq_json_share_card_parsing() {
    use qq_companion_rs::normalizer::{parse_onebot_frame, InboundFrame};

    let tmp = TempDir::new().unwrap();
    let cfg = make_test_config(
        &tmp,
        "http://127.0.0.1:6005/v1".into(),
        "http://127.0.0.1:6007/v1".into(),
    );

    // 1) B 站小程序分享卡片（数组段）
    let bili_card = json!({
        "app": "com.tencent.miniapp_01",
        "prompt": "[QQ小程序]哔哩哔哩",
        "meta": {
            "detail_1": {
                "title": "哔哩哔哩",
                "desc": "RTX 5080 实测跑 DeepSeek 本地推理有多快？",
                "qqdocurl": "https://b23.tv/abc1234"
            }
        }
    })
    .to_string();
    let frame1 = json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "card_bili", "user_id": 20001, "time": 1_764_000_000,
        "sender": { "card": "阿伟" },
        "message": [
            { "type": "json", "data": { "data": bili_card } }
        ]
    })
    .to_string();
    match parse_onebot_frame(&frame1, &cfg).unwrap() {
        InboundFrame::Message(msg) => {
            assert!(msg.text.contains("[分享卡片: 哔哩哔哩"));
            assert!(msg.text.contains("RTX 5080 实测跑 DeepSeek"));
            assert!(msg.text.contains("https://b23.tv/abc1234"));
        }
        other => panic!("预期解析为 Message，实际为: {other:?}"),
    }

    // 2) 小红书图文卡片（CQ 码形式）
    let xhs_card = json!({
        "app": "com.tencent.tuwen.lua",
        "prompt": "[小红书] 杭州周末露营攻略",
        "meta": {
            "news": {
                "tag": "小红书",
                "title": "杭州周末露营攻略",
                "desc": "人少景美还能自带烤炉",
                "jumpUrl": "https://xhslink.com/xyz999"
            }
        }
    })
    .to_string()
    .replace('&', "&amp;")
    .replace(',', "&#44;")
    .replace('[', "&#91;")
    .replace(']', "&#93;");
    let frame2 = json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "card_xhs", "user_id": 20002, "time": 1_764_000_005,
        "sender": { "card": "小林" },
        "message": format!("快看这个 [CQ:json,data={xhs_card}]")
    })
    .to_string();
    match parse_onebot_frame(&frame2, &cfg).unwrap() {
        InboundFrame::Message(msg) => {
            assert!(msg.text.contains("快看这个"));
            assert!(msg.text.contains("[分享卡片: 小红书"));
            assert!(msg.text.contains("杭州周末露营攻略"));
            assert!(msg.text.contains("https://xhslink.com/xyz999"));
        }
        other => panic!("预期解析为 Message，实际为: {other:?}"),
    }
}

/// Phase 3 (F.1): `/healthz` 返回 `"version": "4.0.0"`
#[tokio::test]
async fn test_v4_healthz_reports_version_4_0_0() {
    let tmp = TempDir::new().unwrap();
    let priv_url = spawn_mock_vcp(MockVcpState::new("ok")).await;
    let grp_url = spawn_mock_vcp(MockVcpState::new("ok")).await;
    let cfg = make_test_config(&tmp, priv_url, grp_url);
    let store = Store::open(&cfg.data_dir, cfg.timezone_offset_hours).unwrap();
    let svc = BridgeService::new(cfg, store).unwrap();
    let addr = spawn_bridge(svc).await;

    let resp = reqwest::get(format!("http://{addr}/healthz"))
        .await
        .unwrap();
    assert!(resp.status().is_success());
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["status"], "ok");
    assert_eq!(body["version"], env!("CARGO_PKG_VERSION"));
}

/// Phase 3 (F.5): Google 晒图门禁拦截与图片下载失败均零扣额、零占冷却、零虚增 silent_no_replies，
/// 且 `refund_pre_model_skip` 精准恢复旧冷却时间戳而非暴力 DELETE
#[tokio::test]
async fn test_v4_pre_quota_media_and_google_photo_gate_zero_charge_and_clean_refund() {
    use axum::http::StatusCode;
    use axum::routing::{get, post};
    use axum::{Json, Router};
    use common::{connect_test_ws_with_handler, spawn_http_router, spawn_mock_png_server};
    use qq_companion_rs::models::{Scene, TriggerKind};
    use qq_companion_rs::store::{ReserveOutcome, ReserveRequest};

    let pic_url = spawn_mock_png_server("/sticker_check.png").await;
    let bad_img_app = Router::new().route("/broken.png", get(|| async { StatusCode::NOT_FOUND }));
    let bad_img_addr = spawn_http_router(bad_img_app).await;
    let bad_pic_url = format!("http://{bad_img_addr}/broken.png");

    let google_photo_calls = Arc::new(AtomicI64::new(0));
    let gpc = google_photo_calls.clone();
    let google_app = Router::new().route(
        "/v1beta/decisions",
        post(move |Json(body): Json<serde_json::Value>| {
            let gpc = gpc.clone();
            async move {
                let qs = body["questions"].as_object().unwrap();
                if qs.contains_key("is_low_effort_sticker") {
                    gpc.fetch_add(1, Ordering::SeqCst);
                    return Json(json!({
                        "answers": {
                            "is_low_effort_sticker": { "probabilities": { "yes": 0.94, "no": 0.06 } },
                            "worth_group_comment": { "probabilities": { "yes": 0.08, "no": 0.92 } },
                            "needs_fact_check": { "probabilities": { "yes": 0.01, "no": 0.99 } }
                        }
                    }));
                }
                Json(json!({
                    "answers": {
                        "needs_fact_check": { "probabilities": { "yes": 0.1, "no": 0.9 } },
                        "use_flagship_max": { "probabilities": { "yes": 0.1, "no": 0.9 } },
                        "wants_voice_reply": { "probabilities": { "yes": 0.01, "no": 0.99 } }
                    }
                }))
            }
        }),
    );
    let g_addr = spawn_http_router(google_app).await;

    let tmp = TempDir::new().unwrap();
    let priv_vcp = MockVcpState::new("ok");
    let grp_vcp = MockVcpState::new("ok");
    let priv_url = spawn_mock_vcp(priv_vcp).await;
    let grp_url = spawn_mock_vcp(grp_vcp.clone()).await;

    let mut cfg = make_test_config(&tmp, priv_url, grp_url);
    cfg.vcp_private_agent = "qwen4-max".to_string();
    cfg.vcp_group_agent = "qwen4-max".to_string();
    cfg.vcp_group_casual_agent = "qwen4-max".to_string();
    cfg.jev_google_endpoint = format!("http://{g_addr}/v1beta/decisions");
    cfg.jev_google_proxy_secret = "test-secret".to_string();
    cfg.enable_image = true;
    cfg.group_debounce_ms = 0;
    cfg.user_cooldown_seconds = 60;
    cfg.random_reply_cooldown_seconds = 900;
    cfg.random_reply_daily_limit = 5;
    cfg.group_daily_limit = 10;
    cfg.model_call_daily_limit = 20;

    let store = Store::open(&cfg.data_dir, cfg.timezone_offset_hours).unwrap();
    let now_ts = 1_766_000_000i64;
    let svc = BridgeService::new(cfg.clone(), store.clone())
        .unwrap()
        .with_test_hooks(
            Arc::new(move || now_ts),
            Arc::new(|_| Some(0.01)),
            Duration::from_millis(500),
        );

    let addr = spawn_bridge(svc).await;
    let ws = connect_test_ws_with_handler(addr, &cfg.onebot_token, |v| {
        let action = v.get("action").and_then(|a| a.as_str()).unwrap_or("");
        let data = match action {
            "get_image" => json!({}), // 模拟 NapCat get_image 也失败
            _ => json!({ "message_id": 8801 }),
        };
        (data, action == "send_group_msg")
    })
    .await;

    // 1) 未 @ 纯晒图被免费 Google 晒图门禁拦截 -> 0 扣额、0 占冷却、0 虚增 silent_no_replies
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v4_google_skip", "user_id": 20002, "time": now_ts,
        "sender": { "card": "阿杰" },
        "message": [{ "type": "image", "data": { "file": "st.png", "url": pic_url, "sub_type": 0 } }]
    }));
    tokio::time::sleep(Duration::from_millis(220)).await;
    assert_eq!(google_photo_calls.load(Ordering::SeqCst), 1);
    assert_eq!(grp_vcp.call_count(), 0);
    let snap1 = store.metrics_snapshot(now_ts).unwrap();
    assert_eq!(snap1.global_model_calls, 0);
    assert_eq!(snap1.group_model_calls, 0);
    assert_eq!(snap1.random_triggers, 0);
    assert_eq!(snap1.silent_no_replies, 0);
    assert_eq!(
        store.get_cooldown_ts("group_random:70001").unwrap(),
        None,
        "Google 晒图门禁拦截不应占用群随机冷却"
    );
    assert_eq!(
        store.get_cooldown_ts("user:group:70001:20002").unwrap(),
        None,
        "Google 晒图门禁拦截不应占用用户冷却"
    );
    assert_eq!(
        store.get_ledger_state("group:70001:msg:v4_google_skip").unwrap(),
        Some(("no_reply".to_string(), Some("google_jev_photo_skip".to_string())))
    );

    // 2) 纯图片下载失败（404 + get_image 空返回）-> 0 扣额、0 占冷却、0 虚增 silent_no_replies
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "v4_bad_img", "user_id": 20003, "time": now_ts,
        "sender": { "card": "陈哥" },
        "message": [
            { "type": "at", "data": { "qq": "10001" } },
            { "type": "image", "data": { "file": "missing.png", "url": bad_pic_url, "sub_type": 0 } }
        ]
    }));
    tokio::time::sleep(Duration::from_millis(220)).await;
    assert_eq!(grp_vcp.call_count(), 0);
    let snap2 = store.metrics_snapshot(now_ts).unwrap();
    assert_eq!(snap2.global_model_calls, 0);
    assert_eq!(snap2.group_model_calls, 0);
    assert_eq!(snap2.silent_no_replies, 0);
    assert_eq!(
        store.get_cooldown_ts("user:group:70001:20003").unwrap(),
        None,
        "图片下载失败不应占用用户冷却"
    );

    // 3) 验证 Store::refund_pre_model_skip 精准恢复旧冷却时间戳且不增加 silent_no_replies
    let prev_ts = now_ts - 1000;
    let _ = store.register_or_get_event(
        "group:70001:msg:seed_cd",
        "seed_cd",
        "hash_seed_cd",
        Scene::Group,
        "70001",
        "20009",
        prev_ts,
    );
    let seed_outcome = store
        .check_and_reserve_dispatch(ReserveRequest {
            dedup_key: "group:70001:msg:seed_cd",
            scene: Scene::Group,
            trigger: TriggerKind::GroupRandom,
            target_id: "70001",
            sender_id: "20009",
            now_ts: prev_ts,
            user_cooldown_secs: 60,
            group_random_cooldown_secs: 900,
            group_random_daily_limit: 5,
            sleep_policy: None,
            private_daily_limit: 10,
            group_daily_limit: 10,
            group_random_soft_stop_calls: 0,
            global_daily_limit: 20,
        })
        .unwrap();
    assert!(matches!(seed_outcome, ReserveOutcome::Reserved(_)));

    let _ = store.register_or_get_event(
        "group:70001:msg:refund_me",
        "refund_me",
        "hash_refund_me",
        Scene::Group,
        "70001",
        "20009",
        now_ts,
    );
    let guard = match store
        .check_and_reserve_dispatch(ReserveRequest {
            dedup_key: "group:70001:msg:refund_me",
            scene: Scene::Group,
            trigger: TriggerKind::GroupRandom,
            target_id: "70001",
            sender_id: "20009",
            now_ts,
            user_cooldown_secs: 60,
            group_random_cooldown_secs: 900,
            group_random_daily_limit: 5,
            sleep_policy: None,
            private_daily_limit: 10,
            group_daily_limit: 10,
            group_random_soft_stop_calls: 0,
            global_daily_limit: 20,
        })
        .unwrap()
    {
        ReserveOutcome::Reserved(g) => g,
        other => panic!("预期 Reserved，实际: {other:?}"),
    };
    assert_eq!(guard.prev_user_cooldown_ts, Some(prev_ts));
    assert_eq!(guard.prev_group_random_cooldown_ts, Some(prev_ts));

    store
        .refund_pre_model_skip(
            "group:70001:msg:refund_me",
            Scene::Group,
            TriggerKind::GroupRandom,
            "70001",
            "20009",
            "pre_model_abort",
            now_ts,
            now_ts + 1,
            &guard,
            None,
        )
        .unwrap();
    let snap3 = store.metrics_snapshot(now_ts).unwrap();
    assert_eq!(snap3.silent_no_replies, 0, "预占退额绝不虚增 silent_no_replies");
    assert_eq!(
        store.get_cooldown_ts("user:group:70001:20009").unwrap(),
        Some(prev_ts),
        "退额必须恢复旧用户冷却时间戳而非暴力 DELETE"
    );
    assert_eq!(
        store.get_cooldown_ts("group_random:70001").unwrap(),
        Some(prev_ts),
        "退额必须恢复旧群随机冷却时间戳而非暴力 DELETE"
    );
}

/// v4.4.1 端到端回归验收：
/// 1) 平滑体力条：<NO_REPLY> 自动退还体力，连续实发命中过热阈值自动进入浅睡；
/// 2) 浅睡期间拦截主动插话，但普通群友显式 `@小星` 仍秒醒作答；
/// 3) 外人发送 `@小星 深睡` 绝无权关机；只有主人 `OWNER_QQ` 发送 `/sleep` 或 `@小星 深睡` 才进入深睡暂停；
/// 4) 深睡期间普通群友显式 `@小星` 亦被零花费静默拦截，但消息照常记入上下文缓存；
/// 5) 主人私聊 `/status` 可零成本查体力与深睡状态、`/wake` 可一键唤醒，唤醒后立刻记得深睡期间错过的群聊上下文！
#[tokio::test]
async fn test_v441_dynamic_stamina_light_sleep_and_owner_deep_sleep_commands() {
    let tmp = TempDir::new().unwrap();
    let priv_vcp = MockVcpState::new("私聊正常回答");
    let grp_vcp = MockVcpState::new("群聊正常回答");
    let priv_url = spawn_mock_vcp(priv_vcp.clone()).await;
    let grp_url = spawn_mock_vcp(grp_vcp.clone()).await;

    let mut cfg = make_test_config(&tmp, priv_url, grp_url);
    cfg.enable_dynamic_sleep = true;
    cfg.stamina_max = 4;
    cfg.stamina_refill_secs = 600;
    cfg.overheat_window_secs = 1800;
    cfg.overheat_chime_threshold = 2;
    cfg.light_sleep_min_secs = 1500;
    cfg.light_sleep_max_secs = 2400;
    cfg.random_reply_rate = 1.0;
    cfg.random_reply_cooldown_seconds = 0;
    cfg.user_cooldown_seconds = 0;
    cfg.group_daily_limit = 50;
    cfg.model_call_daily_limit = 60;

    let fake_now = Arc::new(AtomicI64::new(1_769_000_000));
    let now_c = fake_now.clone();
    let store = Store::open(&cfg.data_dir, cfg.timezone_offset_hours).unwrap();
    let svc = BridgeService::new(cfg.clone(), store.clone())
        .unwrap()
        .with_test_hooks(
            Arc::new(move || now_c.load(Ordering::SeqCst)),
            Arc::new(|_| Some(0.01)),
            Duration::from_secs(2),
        );

    let addr = spawn_bridge(svc).await;
    let mut ws = connect_test_ws(addr, &cfg.onebot_token, 8800).await;

    // 1) 首条主动冒泡模型返回 <NO_REPLY> -> 必须自动退还体力，维持满格 4.0
    grp_vcp.enqueue_reply("<NO_REPLY>");
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "s_m1", "user_id": 20001, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "路人甲" },
        "message": [{ "type": "text", "data": { "text": "今天中午吃什么好呢" } }]
    }));
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert!(ws.try_recv_outbound().is_err());

    // 2) 连续 2 次实发主动冒泡 -> 消耗 2 格体力并触发过热阈值（2次），自动进 25 分钟浅睡！
    for (idx, mid) in ["s_m2", "s_m3"].iter().enumerate() {
        fake_now.fetch_add(120, Ordering::SeqCst);
        grp_vcp.enqueue_reply(&format!("主动接梗第{}句", idx + 1));
        ws.send_event(json!({
            "post_type": "message", "message_type": "group", "group_id": 70001,
            "message_id": mid, "user_id": 20001 + idx as i64, "time": fake_now.load(Ordering::SeqCst),
            "sender": { "card": "群友" },
            "message": [{ "type": "text", "data": { "text": format!("这波操作太离谱了第{idx}场") } }]
        }));
        let out = ws.recv_outbound().await;
        assert!(out.to_string().contains("主动接梗"));
    }
    // 等待 WS ack 回执完成过热浅睡落库
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert!(
        store
            .is_group_light_sleeping("70001", fake_now.load(Ordering::SeqCst))
            .unwrap(),
        "连发 2 次主动冒泡后应自动进入过热浅睡"
    );

    // 3) 浅睡期间普通群消息 -> 被浅睡静默拦截，不新增模型调用！
    let calls_before_light_skip = grp_vcp.call_count();
    fake_now.fetch_add(60, Ordering::SeqCst);
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "s_m4", "user_id": 20003, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "路人丙" },
        "message": [{ "type": "text", "data": { "text": "浅睡期间的普通闲聊不应该主动插嘴" } }]
    }));
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(
        grp_vcp.call_count(),
        calls_before_light_skip,
        "浅睡期间不得触发主动冒泡调用模型"
    );

    // 4) 浅睡期间普通群友显式 @小星 -> 必须秒醒正常回答！
    fake_now.fetch_add(10, Ordering::SeqCst);
    grp_vcp.enqueue_reply("浅睡被艾特立刻秒醒回答");
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "s_m5", "user_id": 20003, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "路人丙" },
        "message": [
            { "type": "at", "data": { "qq": "10001" } },
            { "type": "text", "data": { "text": " 帮我看下这个怎么回事" } }
        ]
    }));
    let out_mention = ws.recv_outbound().await;
    assert!(out_mention.to_string().contains("浅睡被艾特立刻秒醒"));

    // 5) 非主人群友发送 `@小星 深睡` -> 无权关机，当普通聊天处理！
    fake_now.fetch_add(10, Ordering::SeqCst);
    grp_vcp.enqueue_reply("才不听你的去深睡");
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "s_m6", "user_id": 20001, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "路人甲" },
        "message": [
            { "type": "at", "data": { "qq": "10001" } },
            { "type": "text", "data": { "text": " 深睡" } }
        ]
    }));
    let out_non_owner = ws.recv_outbound().await;
    assert!(out_non_owner.to_string().contains("才不听你的"));
    assert!(
        !store
            .is_group_deep_sleeping("70001", fake_now.load(Ordering::SeqCst))
            .unwrap(),
        "普通群友严禁触发深睡"
    );

    // 6) 主人发送 `/sleep` -> 0 模型调用、秒回深睡确认！
    let calls_before_sleep_cmd = grp_vcp.call_count();
    fake_now.fetch_add(10, Ordering::SeqCst);
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "s_m7", "user_id": 88888, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "阿远" },
        "message": [{ "type": "text", "data": { "text": "/sleep" } }]
    }));
    let out_sleep_ack = ws.recv_outbound().await;
    assert!(out_sleep_ack.to_string().contains("深睡暂停"));
    assert_eq!(
        grp_vcp.call_count(),
        calls_before_sleep_cmd,
        "主人深睡口令必须零模型调用直回"
    );
    assert!(store
        .is_group_deep_sleeping("70001", fake_now.load(Ordering::SeqCst))
        .unwrap());

    // 7) 深睡期间普通群友显式 `@小星` -> 0 模型调用静默拦截，但消息记进上下文缓存！
    fake_now.fetch_add(30, Ordering::SeqCst);
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "s_m8", "user_id": 20001, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "路人甲" },
        "message": [
            { "type": "at", "data": { "qq": "10001" } },
            { "type": "text", "data": { "text": " 秘密暗号XYZ777你听得见吗" } }
        ]
    }));
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(
        grp_vcp.call_count(),
        calls_before_sleep_cmd,
        "深睡期间普通群友 @ 必须被完全静默拦截"
    );
    assert!(ws.try_recv_outbound().is_err());

    // 8) 主人私聊 `/status` 查状态 + `/wake` 一键遥控唤醒（均零模型调用）
    let priv_calls_before = priv_vcp.call_count();
    fake_now.fetch_add(20, Ordering::SeqCst);
    ws.send_event(json!({
        "post_type": "message", "message_type": "private",
        "message_id": "s_p1", "user_id": 88888, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "nickname": "阿远" },
        "message": [{ "type": "text", "data": { "text": "/status" } }]
    }));
    let out_status = ws.recv_outbound().await;
    assert!(
        out_status.to_string().contains("深睡暂停中") && out_status.to_string().contains("体力"),
        "私聊 /status 应直出深睡与体力条: {out_status}"
    );
    assert_eq!(priv_vcp.call_count(), priv_calls_before);

    fake_now.fetch_add(10, Ordering::SeqCst);
    ws.send_event(json!({
        "post_type": "message", "message_type": "private",
        "message_id": "s_p2", "user_id": 88888, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "nickname": "阿远" },
        "message": [{ "type": "text", "data": { "text": "/wake" } }]
    }));
    let out_wake = ws.recv_outbound().await;
    assert!(out_wake.to_string().contains("唤醒"));
    assert_eq!(priv_vcp.call_count(), priv_calls_before);
    assert!(!store
        .is_group_deep_sleeping("70001", fake_now.load(Ordering::SeqCst))
        .unwrap());

    // 9) 醒来后群友 @ 追问 -> 模型拿到的群聊上下文完整包含深睡期间的「秘密暗号XYZ777」
    fake_now.fetch_add(10, Ordering::SeqCst);
    grp_vcp.enqueue_reply("刚才暗号XYZ777我都看在眼里啦");
    ws.send_event(json!({
        "post_type": "message", "message_type": "group", "group_id": 70001,
        "message_id": "s_m9", "user_id": 20001, "time": fake_now.load(Ordering::SeqCst),
        "sender": { "card": "路人甲" },
        "message": [
            { "type": "at", "data": { "qq": "10001" } },
            { "type": "text", "data": { "text": " 醒啦？我刚才说啥暗号来着" } }
        ]
    }));
    let out_after_wake = ws.recv_outbound().await;
    assert!(out_after_wake.to_string().contains("XYZ777"));
    let last_req = grp_vcp.last_request().unwrap().to_string();
    assert!(
        last_req.contains("秘密暗号XYZ777"),
        "醒来后上下文必须包含深睡期间群友错过的消息，防止断片挖坟"
    );
}
