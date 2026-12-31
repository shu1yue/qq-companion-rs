use super::memory_guard::PEER_BOT_RESERVED_ALIASES;
use crate::models::{MediaAttachment, NormalizedMessage, Scene};
use crate::util::truncate_chars;

pub(super) fn wants_explicit_remember(text: &str) -> bool {
    const HINTS: [&str; 6] = ["记住", "记一下", "记在小本本", "记下来", "别忘了", "帮我记"];
    HINTS.iter().any(|kw| text.contains(kw))
}

/// 识别群友在旁用第三人称讨论机器人底层运维/内部网关（仅收窄为无歧义的运维专有名词，
/// 不再误伤日常游戏/职场/AI 讨论里的“命中率 / 提示词 / 调参 / 降本 / vcpu”）。
pub(super) fn is_meta_debug_chatter(text: &str) -> bool {
    const META_HINTS: [&str; 19] = [
        "流内",
        "light river",
        "lightriver",
        "vcptoolbox",
        "vcp网关",
        "思考档",
        "思考强度",
        "刷新记忆",
        "注意力bug",
        "百炼搜索",
        "tavily",
        "anysearch",
        "serper",
        "api账单",
        "abc视角",
        "harness",
        "bot外挂",
        "systemone",
        "kv cache",
    ];
    let lower = text.to_lowercase();
    META_HINTS.iter().any(|kw| lower.contains(kw)) || lower.contains("token账单")
}

/// 记忆/胶囊落盘专用窄词表：仅拦截无歧义的自研运维词，绝不把正常游戏/职场词（“命中率/降本/提示词/调参”）误杀整段胶囊。
pub(super) fn is_memory_meta_chatter(text: &str) -> bool {
    const STRICT_OPS_HINTS: &[&str] = &[
        "light river",
        "lightriver",
        "vcptoolbox",
        "刷新记忆",
        "注意力bug",
        "百炼搜索",
        "tavily",
        "anysearch",
        "serper",
        "api账单",
        "bot外挂",
        "systemone",
        "kv cache",
        "token账单",
        "体力机制",
        "深睡唤醒",
        "/wake",
        "/sleep",
        "token燃烧器",
        "ai功能压测",
        "ai压测",
        "剧本台词",
        "隐式缓存",
        "显式缓存",
        "system prompt",
        "bridge层",
        "交互熔断",
        "付费层级",
    ];
    let lower = text.to_lowercase();
    STRICT_OPS_HINTS.iter().any(|kw| lower.contains(kw))
}

/// 拦截非 `称呼:` 前缀的不合规长期笔记（不误伤 72 条混聊阶段胶囊，也不拦截 `黑话:`/`群梗:` 合法外号映射）：
/// 1) 所有以 `AI` 开头的前缀（如 `AI创作:/AI行为:/AI工具:/AI模型:/AI绘图:/AI语音:/AI资讯:/AI观点:`）；
/// 2) 挂错 `健康:` 前缀的软件/渠道/额度运维异常（无人类身心健康词）；
/// 3) AI 工具/渠道额度重置、断流切换、API 成本调优类一次性运维笔记；
/// 4) 非 `黑话:`/`群梗:`/`称呼:` 笔记中直接绑定同行或屏蔽 Bot 的 QQ 号，或以同行 AI 名称作为主角/发言人。
pub(super) fn is_invalid_non_alias_note(
    topic_key: &str,
    content: &str,
    keywords: &str,
    peer_bot_qq: &std::collections::HashSet<String>,
    blocked_bot_qq: &std::collections::HashSet<String>,
    peer_bot_names: &[String],
) -> bool {
    let key_trim = topic_key.trim();
    let prefix_low = key_trim
        .split_once([':', '：'])
        .map(|(p, _)| p.trim().to_ascii_lowercase());
    if prefix_low.as_deref().is_some_and(|p| p.starts_with("ai")) {
        return true;
    }
    if ["暂记为", "释义未知", "具体释义待", "待查证"].iter().any(|kw| content.contains(kw)) {
        return true;
    }
    let combined = format!("{key_trim} {content} {keywords}").to_lowercase();
    const NOTE_ONLY_OPS_HINTS: &[&str] = &["ai studio", "api成本", "api开销"];
    if NOTE_ONLY_OPS_HINTS.iter().any(|kw| combined.contains(kw)) {
        return true;
    }
    if prefix_low.as_deref() == Some("健康") {
        let looks_like_ops = [
            "软件", "重置", "渠道", "断流", "缓存", "api", "模型", "服务器", "ai studio", "token",
            "代理", "报错",
        ]
        .iter()
        .any(|k| combined.contains(k));
        let has_human_health = [
            "睡", "病", "伤", "疼", "痛", "医院", "药", "体检", "腰", "感冒", "发烧", "出汗",
            "作息", "手术", "减肥", "健身", "过敏", "熬夜", "医生", "胃", "头晕",
        ]
        .iter()
        .any(|k| combined.contains(k));
        if looks_like_ops && !has_human_health {
            return true;
        }
    }
    let is_slang_mapping = matches!(prefix_low.as_deref(), Some("黑话" | "群梗"));
    let is_alias_note = prefix_low.as_deref() == Some("称呼");
    if is_slang_mapping {
        if is_disguised_slang_note(key_trim, content, peer_bot_names) {
            return true;
        }
    } else {
        for qq in peer_bot_qq.iter().chain(blocked_bot_qq.iter()) {
            let q = qq.trim();
            if q.len() >= 5
                && q.bytes().all(|b| b.is_ascii_digit())
                && (contains_qq_token(key_trim, q) || contains_qq_token(content, q))
            {
                return true;
            }
        }
        if !is_alias_note && is_peer_bot_subject_note(key_trim, content, peer_bot_names) {
            return true;
        }
    }
    false
}

/// 拦截假借 `黑话:`/`群梗:` 白名单马甲写入的同行 AI 发言清单或商品/服务比价推荐（不误杀真正的戏称/梗义释义）。
fn is_disguised_slang_note(topic_key: &str, content: &str, peer_bot_names: &[String]) -> bool {
    let content_low = content.trim().to_ascii_lowercase();
    if content_low.is_empty() {
        return false;
    }
    let key_low = topic_key.to_ascii_lowercase();
    if ["待确认", "待核实", "需澄清"].iter().any(|c| content_low.contains(c))
        || ["额度", "配额", "计费", "免费误区"].iter().any(|k| key_low.contains(k))
    {
        return true;
    }
    const SLANG_CUES: &[&str] = &[
        "戏称", "调侃", "代称", "指代", "昵称", "外号", "谐音", "黑话", "群梗", "自嘲", "梗", "名场面",
    ];
    const PEER_VERBS: &[&str] = &[
        "列出", "推荐", "建议", "澄清", "科普", "介绍", "整理", "透露", "解释", "预估", "表示",
        "确认", "讨论", "认为", "指出", "评价", "爆料",
    ];
    const PRICE_CUES: &[&str] = &[
        "推荐", "年费", "按量付费", "拼单", "元/月", "元/", "美元", "流量", "套餐", "专线",
        "性价比", "备用", "名单", "避雷", "免费版", "订阅", "退役", "下线", "plus用户",
    ];
    let has_verb = PEER_VERBS.iter().any(|v| content_low.contains(v));
    let head_low: String = content_low.chars().take(16).collect();
    if has_verb && contains_peer_bot_alias(&head_low, peer_bot_names) {
        return true;
    }
    if SLANG_CUES.iter().any(|c| content_low.contains(c)) {
        return false;
    }
    if has_verb && contains_peer_bot_alias(&content_low, peer_bot_names) {
        return true;
    }
    let combined = format!("{key_low} {content_low}");
    PRICE_CUES.iter().filter(|s| combined.contains(**s)).count() >= 2
}

fn is_peer_bot_subject_note(topic_key: &str, content: &str, peer_bot_names: &[String]) -> bool {
    let key_low = topic_key.to_ascii_lowercase();
    if contains_peer_bot_alias(&key_low, peer_bot_names) {
        return true;
    }
    let content_trim = content.trim();
    if content_trim.is_empty() {
        return false;
    }
    let content_low = content_trim.to_ascii_lowercase();
    let head_low: String = content_low.chars().take(16).collect();
    if head_low.contains("同行ai") || contains_peer_bot_alias(&head_low, peer_bot_names) {
        return true;
    }
    const PEER_BOT_SPEECH_HINTS: &[&str] = &[
        "建议", "澄清", "科普", "透露", "解释", "预估", "音色", "语音", "回复", "发言", "称其",
        "表示",
    ];
    contains_peer_bot_alias(&content_low, peer_bot_names)
        && PEER_BOT_SPEECH_HINTS.iter().any(|h| content_low.contains(h))
}

pub(super) fn contains_peer_bot_alias(text_lower: &str, peer_bot_names: &[String]) -> bool {
    let matches_token = |raw: &str| -> bool {
        let tok = raw.trim().to_ascii_lowercase();
        let min_len = if tok.is_ascii() { 3 } else { 2 };
        if tok.chars().count() < min_len {
            return false;
        }
        if !tok.is_ascii() {
            return text_lower.contains(&tok);
        }
        let bytes = text_lower.as_bytes();
        let mut start = 0usize;
        while let Some(rel) = text_lower[start..].find(&tok) {
            let idx = start + rel;
            let end = idx + tok.len();
            let left_ok = idx == 0 || !bytes[idx - 1].is_ascii_alphanumeric();
            let right_ok = end == bytes.len() || !bytes[end].is_ascii_alphanumeric();
            if left_ok && right_ok {
                return true;
            }
            start = idx + 1;
        }
        false
    };
    PEER_BOT_RESERVED_ALIASES
        .iter()
        .any(|alias| matches_token(alias))
        || peer_bot_names.iter().any(|name| matches_token(name))
}

fn contains_qq_token(text: &str, qq: &str) -> bool {
    let bytes = text.as_bytes();
    let mut start = 0;
    while let Some(rel) = text[start..].find(qq) {
        let idx = start + rel;
        let end = idx + qq.len();
        let left_ok = idx == 0 || !bytes[idx - 1].is_ascii_digit();
        let right_ok = end == bytes.len() || !bytes[end].is_ascii_digit();
        if left_ok && right_ok {
            return true;
        }
        start = idx + 1;
    }
    false
}

pub(super) fn contains_pii(text: &str) -> bool {
    contains_email(text) || contains_cn_mobile(text)
}

pub(super) fn contains_banned_owner_label(text: &str) -> bool {
    text.contains("号主")
}

fn contains_email(text: &str) -> bool {
    let bytes = text.as_bytes();
    for (idx, &b) in bytes.iter().enumerate() {
        if b != b'@' {
            continue;
        }
        let mut l = idx;
        while l > 0 {
            let c = bytes[l - 1];
            if c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'%' | b'+' | b'-') {
                l -= 1;
            } else {
                break;
            }
        }
        let local = &bytes[l..idx];
        if local.is_empty() || local.first() == Some(&b'.') || local.last() == Some(&b'.') {
            continue;
        }
        let mut r = idx + 1;
        while r < bytes.len() {
            let c = bytes[r];
            if c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-') {
                r += 1;
            } else {
                break;
            }
        }
        let domain = &bytes[idx + 1..r];
        if domain.len() < 4 || !domain.contains(&b'.') {
            continue;
        }
        let Ok(domain_str) = std::str::from_utf8(domain) else {
            continue;
        };
        let labels: Vec<&str> = domain_str.split('.').collect();
        if labels.len() < 2
            || labels
                .iter()
                .any(|lb| lb.is_empty() || lb.starts_with('-') || lb.ends_with('-'))
        {
            continue;
        }
        let tld = labels.last().copied().unwrap_or("");
        if tld.len() >= 2 && tld.bytes().all(|c| c.is_ascii_alphabetic()) {
            return true;
        }
    }
    false
}

fn contains_cn_mobile(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit() {
            let start = i;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            let run = &bytes[start..i];
            if run.len() == 11 && run[0] == b'1' && (b'3'..=b'9').contains(&run[1]) {
                return true;
            }
        } else {
            i += 1;
        }
    }
    false
}

pub(super) fn build_forward_nodes(segments: &[String]) -> Vec<String> {
    let full = segments.join("\n\n");
    let mut paragraphs: Vec<String> = Vec::new();
    let mut buf = String::new();
    let mut in_code_fence = false;

    for line in full.lines() {
        if line.trim_start().starts_with("```") {
            in_code_fence = !in_code_fence;
        }
        if !in_code_fence && line.trim().is_empty() {
            if !buf.trim().is_empty() {
                paragraphs.push(buf.trim().to_string());
                buf.clear();
            }
        } else {
            if !buf.is_empty() {
                buf.push('\n');
            }
            buf.push_str(line);
        }
    }
    if !buf.trim().is_empty() {
        paragraphs.push(buf.trim().to_string());
    }
    if paragraphs.is_empty() {
        return Vec::new();
    }

    let mut nodes: Vec<String> = Vec::new();
    for para in paragraphs {
        if let Some(last) = nodes.last_mut() {
            let combined_len = last.chars().count() + para.chars().count() + 2;
            if combined_len <= 360 && !last.contains("```") && !para.contains("```") {
                last.push_str("\n\n");
                last.push_str(&para);
                continue;
            }
        }
        nodes.push(para);
    }
    nodes
}

pub(super) fn debounce_batch_key(msg: &NormalizedMessage) -> String {
    match msg.scene {
        Scene::Private => msg.session_key(),
        Scene::Group => format!("{}:{}", msg.session_key(), msg.sender_id),
    }
}

pub(super) fn attach_thread_markers(
    base_label: &str,
    quoted_summary: Option<&str>,
    at_others: &[String],
) -> String {
    let mut prefixes = Vec::new();
    if let Some(q) = quoted_summary {
        let short_q = truncate_chars(q, 36);
        prefixes.push(format!("[回复 {short_q}]"));
    }
    if !at_others.is_empty() {
        let names: Vec<String> = at_others.iter().map(|n| format!("@{n}")).collect();
        prefixes.push(format!("[对 {} 说]", names.join(" ")));
    }
    if prefixes.is_empty() {
        base_label.to_string()
    } else if base_label.is_empty() {
        prefixes.join(" ")
    } else {
        format!("{} {}", prefixes.join(" "), base_label)
    }
}

pub(super) fn build_media_label(
    text: &str,
    images: &[MediaAttachment],
    has_voice: bool,
) -> String {
    let trimmed = text.trim();
    let img_tag = if images.is_empty() {
        ""
    } else if images.iter().all(|m| m.is_sticker) {
        "[表情包]"
    } else {
        "[图片]"
    };
    let voice_tag = if has_voice { "[语音]" } else { "" };
    let tags = format!("{img_tag}{voice_tag}");
    if tags.is_empty() {
        trimmed.to_string()
    } else if trimmed.is_empty() {
        tags
    } else {
        format!("{tags} {trimmed}")
    }
}

pub(super) fn build_buffer_label(text: &str, has_image: bool, has_voice: bool) -> String {
    let trimmed = text.trim();
    match (has_image, has_voice, trimmed.is_empty()) {
        (true, true, true) => "[图片][语音]".to_string(),
        (true, true, false) => format!("[图片][语音] {trimmed}"),
        (true, false, true) => "[图片]".to_string(),
        (true, false, false) => format!("[图片] {trimmed}"),
        (false, true, true) => "[语音]".to_string(),
        (false, true, false) => format!("[语音] {trimmed}"),
        (false, false, _) => trimmed.to_string(),
    }
}

/// 无 Jev 语义路由时的离线兜底视觉指代检测（线上启用 Jev 时由 `refers_to_recent_image` 语义全权接管）。
pub(super) fn mentions_visual_reference(text: &str) -> bool {
    const HINTS: [&str; 31] = [
        "看图", "看这张", "看眼", "看看这", "上面这", "刚才那张", "这张图", "那张图", "那两张",
        "之前那张", "前面那张", "前边那张", "这图", "图里", "图上", "这是谁", "这是啥", "截图",
        "照片", "图片", "放大", "左边", "右边", "上面写的", "左上角", "右上角", "左下角", "右下角",
        "翻译", "第一张", "第二张",
    ];
    HINTS.iter().any(|kw| text.contains(kw))
}

pub(super) fn rejects_voice(text: &str) -> bool {
    const NEGATIONS: &[&str] = &[
        "别发语音",
        "不要发语音",
        "别用语音",
        "不用语音",
        "别语音",
        "不要语音",
        "发文字",
        "用文字回",
        "打字回",
    ];
    NEGATIONS.iter().any(|neg| text.contains(neg))
}

/// 判断用户是否明确要求发语音（先检查否定句如“别发语音/打字回”，并移除“唱一句”防婉拒唱歌时硬发语音）。
pub(super) fn wants_explicit_voice(text: &str) -> bool {
    if rejects_voice(text) {
        return false;
    }
    const VOICE_HINTS: &[&str] = &[
        "发语音",
        "发条语音",
        "发个语音",
        "用语音",
        "语音说",
        "语音回",
        "语音回复",
        "说句话听听",
        "听听你声音",
        "听听声音",
        "念一下",
        "念出来",
        "读一下",
        "读出来",
        "开口说",
        "来段语音",
    ];
    VOICE_HINTS.iter().any(|kw| text.contains(kw))
}

pub(super) fn is_text_suitable_for_tts(
    text: &str,
    spoken_chars: usize,
    max_chars: usize,
    explicit: bool,
) -> bool {
    let min_chars = if explicit { 1 } else { 2 };
    let ascii_count = text.chars().filter(|c| c.is_ascii_alphabetic()).count();
    let mostly_ascii = spoken_chars > 0 && ascii_count * 2 >= spoken_chars;
    let effective_max = if max_chars == 0 {
        0
    } else if mostly_ascii {
        max_chars.max(180)
    } else if explicit {
        max_chars.saturating_add(30)
    } else {
        max_chars
    };
    if spoken_chars < min_chars || (effective_max > 0 && spoken_chars > effective_max) {
        return false;
    }
    !text.contains("http://") && !text.contains("https://") && !text.contains("```")
}

pub(super) fn extract_leading_text_at_target(text: &str) -> Option<&str> {
    let trimmed = text.trim_start();
    let rest = trimmed
        .strip_prefix('@')
        .or_else(|| trimmed.strip_prefix('＠'))?;
    let token = rest
        .split(|c: char| {
            c.is_whitespace() || matches!(c, ',' | '，' | ':' | '：' | '!' | '！' | '?' | '？')
        })
        .next()
        .unwrap_or("")
        .trim();
    if token.is_empty() || token.chars().count() > 24 {
        None
    } else {
        Some(token)
    }
}

pub(super) fn is_substantive_human_message(
    sender_id: &str,
    is_bot_self: bool,
    content: &str,
    cfg: &crate::config::BridgeConfig,
) -> bool {
    if is_bot_self
        || sender_id == cfg.bot_qq
        || cfg.peer_bot_qq.contains(sender_id)
        || cfg.blocked_bot_qq.contains(sender_id)
    {
        return false;
    }
    let mut s = content.trim();
    loop {
        let trimmed = s.trim_start();
        if let Some(rest) = trimmed
            .strip_prefix("[回复 ")
            .or_else(|| trimmed.strip_prefix("[对 "))
        {
            if let Some(close) = rest.find(']') {
                s = &rest[close + 1..];
                continue;
            }
        }
        s = trimmed;
        break;
    }
    let cleaned = s
        .replace("[未查看的历史图片]", "")
        .replace("[图片]", "")
        .replace("[表情包]", "")
        .replace("[动画表情]", "")
        .replace("[表情]", "")
        .replace("[语音]", "")
        .replace("[视频]", "")
        .replace("[文件]", "");
    cleaned.trim().chars().count() > 3
}

pub(super) fn is_media_placeholder_line(line: &str) -> bool {
    let t = line.trim();
    t.is_empty()
        || matches!(
            t,
            "[图片]" | "[语音]" | "[表情包]" | "[视频]" | "[图片][语音]"
        )
}

/// 将同行 AI（`peer_bot_qq`）在群聊中的发言格式化为无 QQ 号的紧凑语境行，
/// 既保留人类回复/复读所需的前半句语境（防主语截肢），又避免长篇百科刷屏或被误建档。
pub(super) fn format_peer_bot_transcript_line(
    ts: &str,
    sender_name: &str,
    content: &str,
    verbose_tag: bool,
) -> String {
    let flat = content.split_whitespace().collect::<Vec<_>>().join(" ");
    let snippet = crate::util::truncate_chars(&flat, 160);
    if verbose_tag {
        format!("[{ts}] [同行AI:{sender_name}](非人类，仅作语境): {snippet}")
    } else {
        format!("[{ts}] [同行AI:{sender_name}]: {snippet}")
    }
}

#[cfg(test)]
mod tests {
    use super::{
        contains_pii, extract_leading_text_at_target, is_invalid_non_alias_note,
        is_meta_debug_chatter, wants_explicit_voice,
    };
    use std::collections::HashSet;

    #[test]
    fn leading_text_at_detects_plain_peer_mention_only() {
        assert_eq!(
            extract_leading_text_at_target("@grok 曼联主教练现在是谁"),
            Some("grok")
        );
        assert_eq!(
            extract_leading_text_at_target("＠BotB 你觉得呢"),
            Some("BotB")
        );
        assert_eq!(
            extract_leading_text_at_target("邮箱 test@example.com 发我"),
            None
        );
        assert_eq!(extract_leading_text_at_target("普通聊天句子"), None);
    }

    #[test]
    fn pii_meta_and_voice_guards_work() {
        assert!(contains_pii("联系 test.user@example.com 即可"));
        assert!(contains_pii("手机号13800138000别泄露"));
        assert!(!contains_pii("QQ:77777 和 @grok 正常聊天"));
        assert!(!contains_pii("单号 1380013800099 不是手机号"));
        assert!(is_meta_debug_chatter("排查 KV Cache 和 Serper 问题"));
        assert!(is_meta_debug_chatter("查看 API账单 与 SystemOne 延迟"));
        // 普通技术讨论里的“缓存/token/反代”不再被误判为运维聊天
        assert!(!is_meta_debug_chatter("Redis缓存和Nginx反代怎么配"));
        assert!(!is_meta_debug_chatter("周末一起吃火锅打游戏"));

        assert!(wants_explicit_voice("发条语音听听"));
        assert!(!wants_explicit_voice("别发语音，我还在开会"));
        assert!(!wants_explicit_voice("唱一句听听"));
    }

    #[test]
    fn placeholder_and_disguised_quota_slang_notes_rejected() {
        let empty = HashSet::new();
        let peers: Vec<String> = Vec::new();
        assert!(is_invalid_non_alias_note(
            "黑话:某词",
            "群友频繁提及的词汇，具体释义待确认，暂记为需澄清的常用语",
            "某词",
            &empty,
            &empty,
            &peers
        ));
        assert!(is_invalid_non_alias_note(
            "黑话:某工具额度",
            "某开发工具（戏称“大锤”）的付费额度刷新节奏",
            "额度",
            &empty,
            &empty,
            &peers
        ));
        assert!(is_invalid_non_alias_note(
            "黑话:某平台免费误区",
            "群友讨论平台免费额度误区的科普",
            "免费误区",
            &empty,
            &empty,
            &peers
        ));
        assert!(is_invalid_non_alias_note(
            "黑话:某云模型档位",
            "群友确认某平台免费版及8美元档位默认切换新模型，旧款将于年底退役；Plus用户可用高配版。",
            "模型档位",
            &empty,
            &empty,
            &peers
        ));
        assert!(!is_invalid_non_alias_note(
            "黑话:元素周期表梗",
            "群友调侃模型迭代更替，戏称为化学元素周期表式的换代",
            "元素周期表",
            &empty,
            &empty,
            &peers
        ));
        assert!(!is_invalid_non_alias_note(
            "黑话:云盘家庭组",
            "群友对云盘家庭组订阅拼车的戏称",
            "家庭组",
            &empty,
            &empty,
            &peers
        ));
        assert!(!is_invalid_non_alias_note(
            "约定:周末吃火锅",
            "周六晚上大家约好吃火锅，具体地点待确认",
            "火锅",
            &empty,
            &empty,
            &peers
        ));

        let peer_list = vec!["蓝猫Bot".to_string(), "grok".to_string()];
        assert!(is_invalid_non_alias_note(
            "黑话:Grok接Claude",
            "蓝猫Bot确认某官方Grok Bot在复杂推理/写代码时后台会自动切换调用Claude模型。",
            "Grok,Claude",
            &empty,
            &empty,
            &peer_list
        ));
        assert!(is_invalid_non_alias_note(
            "黑话:Imagine Image 2.0",
            "阿甲与蓝猫Bot讨论认为Grok生图模型水平较低，盲测排名已跌出前十。",
            "生图排名",
            &empty,
            &empty,
            &peer_list
        ));
        assert!(!is_invalid_non_alias_note(
            "黑话:蓝底猫猫",
            "群友对蓝猫Bot的戏称，源自其头像为蓝底证件照风格。",
            "蓝底猫猫",
            &empty,
            &empty,
            &peer_list
        ));
        assert!(!is_invalid_non_alias_note(
            "群梗:日历厂厂长",
            "阿丙(QQ:20003)自称能决定假期，被蓝猫Bot调侃为“日历牌印厂厂长”，成为其新戏称。",
            "日历厂厂长",
            &empty,
            &empty,
            &peer_list
        ));
    }
}
