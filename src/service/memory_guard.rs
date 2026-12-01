use crate::store::MemoryProfileRecord;
use std::collections::HashSet;

const EXTRA_PEER_BOT_TOKENS: &[&str] = &["grok", "gemini", "claude", "chatgpt"];
const PEER_BOT_RESERVED_ALIASES: &[&str] = &[
    "grok", "gemini", "claude", "chatgpt", "deepseek", "kimi",
];
const SELF_BOT_RESERVED_ALIASES: &[&str] = &["小星", "星澜"];
const GENERIC_NON_ALIAS_TERMS: &[&str] = &[
    "好姐妹", "姐妹", "兄弟", "哥们", "人类", "群友", "群主", "管理员", "机器人", "伙伴",
];

/// 清洗蒸馏模型偶发带入 `topic_key` 的目录元数据标签（如 `(imp=4)`、`（imp=5）`、`[重要度4]`、`topic_key="..."`），
/// 防止同一话题裂变成重复脏键占满 Layer 1a 坑位。
pub(super) fn sanitize_distilled_topic_key(raw: &str) -> String {
    let mut s = raw.trim().to_string();
    loop {
        let before = s.clone();
        s = s.trim().to_string();
        if let Some(rest) = s
            .strip_prefix("topic_key=")
            .or_else(|| s.strip_prefix("TOPIC_KEY="))
        {
            s = rest.trim().to_string();
        }
        s = s
            .trim_matches(|c| matches!(c, '"' | '\'' | '“' | '”' | '`' | ' '))
            .to_string();
        for (open, close) in [('[', ']'), ('(', ')'), ('（', '）'), ('【', '】')] {
            if let Some(after_open) = s.strip_prefix(open) {
                if let Some(end) = after_open.find(close) {
                    let inner = after_open[..end].trim().to_ascii_lowercase();
                    if inner.starts_with("imp=") || inner.starts_with("重要度") {
                        s = after_open[end + close.len_utf8()..].trim().to_string();
                    }
                }
            }
            if let Some(without_close) = s.strip_suffix(close) {
                if let Some(start) = without_close.rfind(open) {
                    let inner = without_close[start + open.len_utf8()..]
                        .trim()
                        .to_ascii_lowercase();
                    if inner.starts_with("imp=") || inner.starts_with("重要度") {
                        s = without_close[..start].trim().to_string();
                    }
                }
            }
        }
        if s == before {
            break;
        }
    }
    s
}

/// 拦截把群友与同行 Bot 之间的互动误归到 `BOT`（本机自己）头上的关系边：
/// 当 `note` 提到同行 Bot 名称，且完全未提及本机名称/自己时，判定为误归属并拦截。
pub(super) fn is_peer_bot_misattributed_to_self(
    note: &str,
    bot_aliases: &[String],
    peer_bot_names: &[String],
) -> bool {
    let lower = note.to_ascii_lowercase();
    if lower.trim().is_empty() {
        return false;
    }
    let mentions_self = bot_aliases
        .iter()
        .map(|a| a.trim().to_ascii_lowercase())
        .filter(|a| !a.is_empty())
        .any(|a| lower.contains(&a))
        || ["自己", "本机", "机器人"].iter().any(|k| lower.contains(k));
    if mentions_self {
        return false;
    }
    let mentions_peer = peer_bot_names
        .iter()
        .map(|n| n.trim().to_ascii_lowercase())
        .filter(|n| !n.is_empty())
        .any(|n| lower.contains(&n))
        || EXTRA_PEER_BOT_TOKENS.iter().any(|k| lower.contains(k));
    mentions_peer
}

/// 判定一条聊天消息（含分享卡片/视频标题）是否明显聚焦于群内同行 Bot，
/// 且未提及本机自身；供 `GroupRandom` 氛围接话提高门槛让路，避免抢在同行 Bot 之前抢答其专属话题。
pub(super) fn is_peer_bot_focused_text(
    text: &str,
    bot_aliases: &[String],
    peer_bot_names: &[String],
) -> bool {
    let lower = text.to_ascii_lowercase();
    if lower.trim().is_empty() {
        return false;
    }
    let mentions_self = bot_aliases
        .iter()
        .map(|a| a.trim().to_ascii_lowercase())
        .filter(|a| !a.is_empty())
        .any(|a| lower.contains(&a))
        || SELF_BOT_RESERVED_ALIASES.iter().any(|k| lower.contains(k));
    if mentions_self {
        return false;
    }
    peer_bot_names
        .iter()
        .map(|n| n.trim().to_ascii_lowercase())
        .filter(|n| !n.is_empty())
        .any(|n| lower.contains(&n))
        || EXTRA_PEER_BOT_TOKENS.iter().any(|k| lower.contains(k))
}

/// 防止蒸馏模型在多人混聊时把 B 群友已有的专属外号或同行/自身 Bot 别名串写进 A 群友的 `aliases`。
/// 除完全相等外，当一方含非 ASCII 且长度 >= 2（或纯 ASCII 长度 >= 4）并与他人/Bot 别名存在子串包含关系时，
/// 同样判定为外号串台冲突并拦截；同时禁止直接照抄其他群友的群昵称。
pub(super) fn strip_conflicting_aliases(
    raw_aliases: &str,
    target_uid: &str,
    existing_profiles: &[MemoryProfileRecord],
    bot_aliases: &[String],
    peer_bot_names: &[String],
) -> String {
    let mut others_aliases: Vec<String> = Vec::new();
    let mut others_display_names: HashSet<String> = HashSet::new();
    for p in existing_profiles {
        if p.user_id == target_uid {
            continue;
        }
        let dn = p.display_name.trim().to_ascii_lowercase();
        if dn.chars().count() >= 2 {
            others_display_names.insert(dn);
        }
        for tok in split_alias_tokens(&p.aliases) {
            others_aliases.push(tok.to_ascii_lowercase());
        }
    }
    for tok in PEER_BOT_RESERVED_ALIASES
        .iter()
        .chain(SELF_BOT_RESERVED_ALIASES.iter())
    {
        others_aliases.push(tok.to_ascii_lowercase());
    }
    for tok in bot_aliases.iter().chain(peer_bot_names.iter()) {
        let lower = tok.trim().to_ascii_lowercase();
        if !lower.is_empty() {
            others_aliases.push(lower);
        }
    }
    let mut kept: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for tok in split_alias_tokens(raw_aliases) {
        let lower = tok.to_ascii_lowercase();
        let conflicts = GENERIC_NON_ALIAS_TERMS.iter().any(|g| *g == lower)
            || others_display_names.contains(&lower)
            || others_aliases
                .iter()
                .any(|other| alias_conflicts_with_other(&lower, other));
        if conflicts || !seen.insert(lower) {
            continue;
        }
        kept.push(tok.to_string());
    }
    kept.join("、")
}

/// 合并历史旧外号与本次新外号后统一过护栏清洗，确保旧版本残留的同行 Bot 脏外号或泛称在更新时被彻底清除。
pub(super) fn sanitize_combined_aliases(
    old_aliases: &str,
    new_aliases: &str,
    target_uid: &str,
    existing_profiles: &[MemoryProfileRecord],
    bot_aliases: &[String],
    peer_bot_names: &[String],
) -> String {
    let combined = match (old_aliases.trim().is_empty(), new_aliases.trim().is_empty()) {
        (true, true) => String::new(),
        (false, true) => old_aliases.trim().to_string(),
        (true, false) => new_aliases.trim().to_string(),
        (false, false) => format!("{old_aliases}、{new_aliases}"),
    };
    strip_conflicting_aliases(
        &combined,
        target_uid,
        existing_profiles,
        bot_aliases,
        peer_bot_names,
    )
}

/// 清除人物简介 `summary` 中把其他群友专属外号或同行 AI 别名冒认成当前群友外号的脏分句，同时完整保留末尾“相处印象”。
pub(super) fn scrub_cross_user_alias_claims_in_summary(
    summary: &str,
    target_uid: &str,
    own_safe_aliases: &str,
    existing_profiles: &[MemoryProfileRecord],
    bot_aliases: &[String],
    peer_bot_names: &[String],
) -> String {
    let trimmed = summary.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let mut own_tokens: HashSet<String> = split_alias_tokens(own_safe_aliases)
        .map(|s| s.to_ascii_lowercase())
        .collect();
    if let Some(me) = existing_profiles.iter().find(|p| p.user_id == target_uid) {
        let dn = me.display_name.trim().to_ascii_lowercase();
        if !dn.is_empty() {
            own_tokens.insert(dn);
        }
    }
    let mut forbidden_tokens: Vec<String> = Vec::new();
    let mut push_tok = |raw: &str| {
        let low = raw.trim().to_ascii_lowercase();
        if low.is_empty() || own_tokens.contains(&low) {
            return;
        }
        let non_ascii = !low.is_ascii();
        let chars = low.chars().count();
        if (non_ascii && chars >= 2) || (!non_ascii && chars >= 4) {
            forbidden_tokens.push(low);
        }
    };
    for p in existing_profiles {
        if p.user_id == target_uid {
            continue;
        }
        push_tok(&p.display_name);
        for tok in split_alias_tokens(&p.aliases) {
            push_tok(tok);
        }
    }
    for tok in PEER_BOT_RESERVED_ALIASES
        .iter()
        .chain(SELF_BOT_RESERVED_ALIASES.iter())
    {
        push_tok(tok);
    }
    for tok in bot_aliases.iter().chain(peer_bot_names.iter()) {
        push_tok(tok);
    }
    if forbidden_tokens.is_empty() {
        return trimmed.to_string();
    }

    const ALIAS_CLAIM_TRIGGERS: &[&str] = &[
        "外号", "绰号", "昵称", "别名", "人称", "被称为", "又称", "实为", "本名",
    ];
    let (head, tail) = match trimmed
        .rfind("相处印象")
        .or_else(|| trimmed.rfind("相处："))
        .or_else(|| trimmed.rfind("印象："))
    {
        Some(idx) if idx > 0 => (
            trimmed[..idx].trim_end_matches(['；', ';', '。', ' ']),
            Some(trimmed[idx..].trim()),
        ),
        _ => (trimmed, None),
    };

    let mut kept_clauses: Vec<&str> = Vec::new();
    for raw_clause in head.split(['；', ';', '。']) {
        let clause = raw_clause.trim();
        if clause.is_empty() {
            continue;
        }
        let lower = clause.to_ascii_lowercase();
        let is_claim = ALIAS_CLAIM_TRIGGERS.iter().any(|k| clause.contains(k));
        let hits_other = is_claim && forbidden_tokens.iter().any(|tok| lower.contains(tok));
        if !hits_other {
            kept_clauses.push(clause);
        }
    }
    let clean_head = kept_clauses.join("；");
    match (clean_head.is_empty(), tail) {
        (true, Some(t)) => t.to_string(),
        (false, Some(t)) => format!("{clean_head}；{t}"),
        (false, None) => clean_head,
        (true, None) => String::new(),
    }
}

/// 检测蒸馏模型是否把其他群友的档案简介整段套模板串写到了当前群友头上：
/// 先剥离末尾通用“相处印象”段，再同时校验单向重合度与对称 Jaccard，防止正常共同爱好群友被误杀。
pub(super) fn is_cross_user_summary_bleed(
    candidate_summary: &str,
    target_uid: &str,
    existing_profiles: &[MemoryProfileRecord],
    batch_accepted: &[(String, String)],
) -> bool {
    let cand_norm = normalize_summary_for_similarity(strip_impression_tail(candidate_summary));
    if cand_norm.chars().count() < 24 {
        return false;
    }
    let cand_bg = char_bigrams(&cand_norm);
    if cand_bg.len() < 18 {
        return false;
    }
    let matches_other = |other_uid: &str, other_summary: &str| -> bool {
        if other_uid == target_uid {
            return false;
        }
        let other_norm = normalize_summary_for_similarity(strip_impression_tail(other_summary));
        if other_norm.chars().count() < 24 {
            return false;
        }
        let other_bg = char_bigrams(&other_norm);
        let min_len = cand_bg.len().min(other_bg.len());
        if min_len < 18 {
            return false;
        }
        let shared = cand_bg.intersection(&other_bg).count();
        let union = cand_bg.len() + other_bg.len() - shared;
        let containment = shared as f64 / min_len as f64;
        let jaccard = if union > 0 { shared as f64 / union as f64 } else { 0.0 };
        shared >= 18 && containment >= 0.62 && jaccard >= 0.42
    };
    existing_profiles
        .iter()
        .any(|p| matches_other(&p.user_id, &p.summary))
        || batch_accepted
            .iter()
            .any(|(uid, sum)| matches_other(uid, sum))
}

fn strip_impression_tail(s: &str) -> &str {
    let anchor = s
        .rfind("相处印象")
        .or_else(|| s.rfind("相处："))
        .or_else(|| s.rfind("印象："));
    match anchor {
        Some(idx) if idx > 0 => s[..idx].trim(),
        _ => s.trim(),
    }
}

fn normalize_summary_for_similarity(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_alphanumeric() || ('\u{4e00}'..='\u{9fff}').contains(c))
        .flat_map(char::to_lowercase)
        .collect()
}

fn char_bigrams(norm: &str) -> HashSet<(char, char)> {
    let chars: Vec<char> = norm.chars().collect();
    chars.windows(2).map(|w| (w[0], w[1])).collect()
}

const EPISODE_STOPWORD_KEYWORDS: &[&str] = &[
    "聊天", "闲聊", "调侃", "吐槽", "群友", "图片", "疑惑", "玩梗", "讨论", "互动", "表情包",
];

/// 规范化阶段胶囊摘要：去除 `{bot_name}(我)` 这种第一人称括号混写，统一称呼 `{bot_name}`。
pub(super) fn sanitize_episode_summary(summary: &str, bot_name: &str) -> String {
    let trimmed = summary.trim();
    if trimmed.is_empty() || bot_name.trim().is_empty() {
        return trimmed.to_string();
    }
    trimmed
        .replace(&format!("{bot_name}(我)"), bot_name)
        .replace(&format!("{bot_name}（我）"), bot_name)
}

/// 去重并净化阶段胶囊关键词：去重、剔除机器人自身昵称/别名；当剩余有效实体词 >= 3 个时顺手滤掉过泛水词。
pub(super) fn sanitize_episode_keywords(
    raw: &str,
    bot_name: &str,
    bot_aliases: &[String],
) -> String {
    let mut banned: HashSet<String> = SELF_BOT_RESERVED_ALIASES
        .iter()
        .map(|s| s.to_ascii_lowercase())
        .collect();
    if !bot_name.trim().is_empty() {
        banned.insert(bot_name.trim().to_ascii_lowercase());
    }
    for a in bot_aliases {
        let low = a.trim().to_ascii_lowercase();
        if !low.is_empty() {
            banned.insert(low);
        }
    }
    let mut deduped: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for tok in split_alias_tokens(raw) {
        let low = tok.to_ascii_lowercase();
        if banned.contains(&low) || !seen.insert(low) {
            continue;
        }
        deduped.push(tok.to_string());
    }
    let substantive: Vec<String> = deduped
        .iter()
        .filter(|t| !EPISODE_STOPWORD_KEYWORDS.contains(&t.as_str()))
        .cloned()
        .collect();
    if substantive.len() >= 3 {
        substantive.join(",")
    } else {
        deduped.join(",")
    }
}

fn alias_conflicts_with_other(cand_lower: &str, other_lower: &str) -> bool {
    if cand_lower == other_lower {
        return true;
    }
    if !(cand_lower.contains(other_lower) || other_lower.contains(cand_lower)) {
        return false;
    }
    let shorter = if cand_lower.chars().count() <= other_lower.chars().count() {
        cand_lower
    } else {
        other_lower
    };
    let min_chars = if shorter.is_ascii() { 4 } else { 2 };
    shorter.chars().count() >= min_chars
}

fn split_alias_tokens(raw: &str) -> impl Iterator<Item = &str> {
    raw.split(['、', ',', '，', '/', '|', '；', ';'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_distilled_topic_key_strips_catalog_metadata_suffixes() {
        assert_eq!(sanitize_distilled_topic_key("群梗:摸鱼 (imp=4)"), "群梗:摸鱼");
        assert_eq!(sanitize_distilled_topic_key("黑话:开摆（imp=5）"), "黑话:开摆");
        assert_eq!(
            sanitize_distilled_topic_key("[重要度4] topic_key=\"群梗:画大饼\""),
            "群梗:画大饼"
        );
        assert_eq!(sanitize_distilled_topic_key("阿明健身数据 [imp=3]"), "阿明健身数据");
        assert_eq!(sanitize_distilled_topic_key("游戏版本更新"), "游戏版本更新");
    }

    #[test]
    fn guards_block_peer_bot_relation_and_cross_user_alias_collision() {
        let bot_aliases = vec!["小星".into(), "星澜".into()];
        let peer_names = vec!["grok".into(), "PeerBot".into()];
        assert!(is_peer_bot_misattributed_to_self(
            "阿明持续指挥grok画图并吐槽PeerBot，维持高强度互怼与调教关系",
            &bot_aliases,
            &peer_names
        ));
        assert!(!is_peer_bot_misattributed_to_self(
            "老林与小星就设定展开辩论，也顺口提了PeerBot",
            &bot_aliases,
            &peer_names
        ));
        assert!(is_peer_bot_focused_text(
            "关于 PeerBot 语音跑调的二创视频",
            &bot_aliases,
            &peer_names
        ));
        assert!(!is_peer_bot_focused_text(
            "小星和 PeerBot 一起看这段视频",
            &bot_aliases,
            &peer_names
        ));

        let existing = vec![
            MemoryProfileRecord {
                scope: "group_1".into(),
                user_id: "200001".into(),
                display_name: "小周".into(),
                aliases: "周哥、老周".into(),
                summary: String::new(),
                updated_ts: 0,
            },
            MemoryProfileRecord {
                scope: "group_1".into(),
                user_id: "200002".into(),
                display_name: "阿杰".into(),
                aliases: "杰哥、海滨陈先生".into(),
                summary: String::new(),
                updated_ts: 0,
            },
        ];
        assert_eq!(
            strip_conflicting_aliases(
                "阿强、老周、周哥、陈先生、PeerBot、好姐妹",
                "200003",
                &existing,
                &bot_aliases,
                &peer_names
            ),
            "阿强"
        );
        assert_eq!(
            strip_conflicting_aliases("老周、周总", "200001", &existing, &bot_aliases, &peer_names),
            "老周、周总"
        );
    }

    #[test]
    fn v4104_scrubs_legacy_aliases_blocks_summary_bleed_and_cleans_episode_meta() {
        let bot_aliases = vec!["小星".into(), "星澜".into()];
        let peer_names = vec!["grok".into(), "PeerBot".into()];
        let existing = vec![
            MemoryProfileRecord {
                scope: "group_1".into(),
                user_id: "20001".into(),
                display_name: "阿强".into(),
                aliases: "强哥、小强".into(),
                summary: "人类群友，爱玩梗。备考省考与事业编，近期热衷炒股及育儿话题，常在群里讨论消费避坑。相处印象：爱接梗玩梗的活跃群友".into(),
                updated_ts: 0,
            },
            MemoryProfileRecord {
                scope: "group_1".into(),
                user_id: "20002".into(),
                display_name: "阿明".into(),
                aliases: "明明、PeerBot、grok".into(),
                summary: "主力机高频硬件玩家，长期熬夜打牌。相处印象：爱接梗玩梗的活跃群友".into(),
                updated_ts: 0,
            },
        ];
        assert_eq!(
            sanitize_combined_aliases(
                "明明、PeerBot、grok",
                "好姐妹、明明",
                "20002",
                &existing,
                &bot_aliases,
                &peer_names
            ),
            "明明"
        );
        let leaked_other = "人类群友，爱玩梗。备考省考与事业编，近期热衷炒股及育儿话题，近期晒出外设报价。相处印象：爱接梗玩梗的活跃群友";
        assert!(is_cross_user_summary_bleed(leaked_other, "20003", &existing, &[]));
        assert!(!is_cross_user_summary_bleed(leaked_other, "20001", &existing, &[]));
        assert!(!is_cross_user_summary_bleed(
            "人类群友，爱玩梗。喜欢摄影与户外徒步，经常分享数码外设评测。相处印象：爱接梗玩梗的活跃群友",
            "20003",
            &existing,
            &[]
        ));
        assert_eq!(
            sanitize_episode_summary("小星(我)吐槽这波操作，小星（我）建议重来", "小星"),
            "小星吐槽这波操作，小星建议重来"
        );
        assert_eq!(
            sanitize_episode_keywords("补货, 周边, 聊天, 补货, 小星, 集章, 调侃, 价格", "小星", &bot_aliases),
            "补货,周边,集章,价格"
        );
        let scrubbed_sum = scrub_cross_user_alias_claims_in_summary(
            "爱玩硬核动作游戏；本次聊天中确认其外号“强哥”，并讨论了手柄；平时爱吃蛋挞；相处印象：务实爱玩梗的熟人",
            "20002",
            "明明",
            &existing,
            &bot_aliases,
            &peer_names,
        );
        assert!(
            !scrubbed_sum.contains("强哥")
                && scrubbed_sum.contains("爱玩硬核动作游戏")
                && scrubbed_sum.contains("平时爱吃蛋挞")
                && scrubbed_sum.contains("相处印象：务实爱玩梗的熟人"),
            "got: {scrubbed_sum}"
        );
    }
}
