use super::heuristics::{contains_banned_owner_label, contains_pii, is_memory_meta_chatter};
use crate::store::MemoryProfileRecord;
use std::collections::HashSet;

const EXTRA_PEER_BOT_TOKENS: &[&str] = &["grok", "gemini", "claude", "chatgpt"];
pub(super) const PEER_BOT_RESERVED_ALIASES: &[&str] = &[
    "grok", "gemini", "claude", "chatgpt", "deepseek", "kimi",
];
pub(super) const SELF_BOT_RESERVED_ALIASES: &[&str] = &["小星", "星澜"];
const GENERIC_NON_ALIAS_TERMS: &[&str] = &[
    "好姐妹", "姐妹", "兄弟", "哥们", "人类", "群友", "群主", "管理员", "机器人", "伙伴",
];
const TRANSIENT_SUMMARY_PHRASES: &[&str] = &[
    "本次聊天", "本次对话", "今天刚刚", "刚在群里", "刚才在群里",
];
const PEER_BOT_INTERACTION_VERBS: &[&str] = &[
    "请教", "称赞", "夸赞", "夸奖", "互怼", "调教", "指挥", "吐槽", "对话", "交流", "问", "让",
];
const MAX_ALIASES_PER_USER: usize = 6;
const MAX_ALIAS_CHARS: usize = 6;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct NoteAliasGuard {
    pub(super) claimed_by_others: Vec<String>,
    pub(super) owned_by_self: Vec<String>,
}

pub(super) fn is_blocked_profile_fields(display_name: &str, aliases: &str, summary: &str) -> bool {
    contains_pii(display_name)
        || contains_pii(aliases)
        || contains_pii(summary)
        || contains_banned_owner_label(display_name)
        || contains_banned_owner_label(aliases)
        || contains_banned_owner_label(summary)
        || is_memory_meta_chatter(aliases)
        || is_memory_meta_chatter(summary)
}

pub(super) fn is_blocked_note_fields(topic_key: &str, content: &str, keywords: &str) -> bool {
    contains_pii(topic_key)
        || contains_pii(content)
        || contains_pii(keywords)
        || contains_banned_owner_label(topic_key)
        || contains_banned_owner_label(content)
        || contains_banned_owner_label(keywords)
        || is_memory_meta_chatter(topic_key)
        || is_memory_meta_chatter(content)
        || is_memory_meta_chatter(keywords)
}

/// 将本批已落盘的新/更新档案原地同步进 `profiles`，防止同批两位新群友互相串写外号或昵称。
pub(super) fn record_accepted_profile_in_place(
    profiles: &mut Vec<MemoryProfileRecord>,
    scope: &str,
    uid: &str,
    display_name: &str,
    aliases: &str,
    summary: &str,
    now_ts: i64,
) {
    if let Some(existing) = profiles.iter_mut().find(|p| p.user_id == uid) {
        if !display_name.trim().is_empty() {
            existing.display_name = display_name.trim().to_string();
        }
        existing.aliases = aliases.to_string();
        if !summary.trim().is_empty() {
            existing.summary = summary.to_string();
        }
        existing.updated_ts = now_ts;
    } else {
        profiles.push(MemoryProfileRecord {
            scope: scope.to_string(),
            user_id: uid.to_string(),
            display_name: display_name.trim().to_string(),
            aliases: aliases.to_string(),
            summary: summary.to_string(),
            updated_ts: now_ts,
        });
    }
}

/// 拦截误标成 `称呼:<词>` 的脏笔记（如同行 AI 戏称单建词条、反问句/流行语/非人物主题）。
pub(super) fn is_invalid_alias_note(
    topic_key: &str,
    content: &str,
    peer_bot_names: &[String],
) -> bool {
    let Some(term) = topic_key
        .trim()
        .strip_prefix("称呼:")
        .or_else(|| topic_key.trim().strip_prefix("称呼："))
        .map(str::trim)
    else {
        return false;
    };
    if term.is_empty()
        || term.chars().count() > 8
        || term
            .chars()
            .any(|c| matches!(c, '?' | '？' | '!' | '！' | ',' | '，' | '。' | ' '))
    {
        return true;
    }
    let term_lower = term.to_ascii_lowercase();
    if GENERIC_NON_ALIAS_TERMS.iter().any(|g| *g == term_lower)
        || PEER_BOT_RESERVED_ALIASES.iter().any(|p| *p == term_lower)
        || peer_bot_names
            .iter()
            .any(|n| n.trim().eq_ignore_ascii_case(term))
    {
        return true;
    }
    let lower_content = content.to_ascii_lowercase();
    let mentions_peer_bot = PEER_BOT_RESERVED_ALIASES
        .iter()
        .any(|p| lower_content.contains(p))
        || peer_bot_names
            .iter()
            .any(|n| !n.trim().is_empty() && lower_content.contains(&n.trim().to_ascii_lowercase()));
    let has_human_qq = contains_explicit_qq_digits(content);
    let content_mentions_peer_bot = mentions_peer_bot
        && (!has_human_qq
            || ["ai", "机器人", "模型", "bot", "同行", "戏称", "音译", "谐音"]
                .iter()
                .any(|k| lower_content.contains(k)));
    if content_mentions_peer_bot {
        return true;
    }
    let non_person_topic = ["网络流行语", "反问句", "口头禅", "感叹词", "游戏机制", "表情包"]
        .iter()
        .any(|k| content.contains(k))
        && !["群友", "外号", "昵称", "qq", "本人", "代指", "指代"]
            .iter()
            .any(|k| lower_content.contains(k));
    if non_person_topic {
        return true;
    }
    let bio_trivia_disguise = (["生日", "年龄", "转会", "战绩"].iter().any(|k| term.contains(k))
        || ["真实生日", "改大年龄", "选手"].iter().any(|k| content.contains(k)))
        && !["外号", "昵称", "称呼", "代指", "戏称"]
            .iter()
            .any(|k| lower_content.contains(k));
    bio_trivia_disguise
}

fn contains_explicit_qq_digits(text: &str) -> bool {
    let mut run = 0usize;
    for ch in text.chars() {
        if ch.is_ascii_digit() {
            run += 1;
        } else {
            if (5..=15).contains(&run) {
                return true;
            }
            run = 0;
        }
    }
    (5..=15).contains(&run)
}

/// 清洗 `topic_key` 并自动将误标为 `称呼:` 的模型/平台/品牌戏称归入 `黑话:`。
pub(super) fn normalize_distilled_note_topic_key(raw: &str, content: &str) -> String {
    let key = sanitize_distilled_topic_key(raw);
    let Some(term) = key
        .strip_prefix("称呼:")
        .or_else(|| key.strip_prefix("称呼："))
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return key;
    };
    let low = content.to_ascii_lowercase();
    let is_model_or_brand = ["模型", "大模型", "ai产品", "公司", "厂商", "平台"]
        .iter()
        .any(|k| low.contains(k));
    if is_model_or_brand && !contains_explicit_qq_digits(content) {
        return format!("黑话:{term}");
    }
    key
}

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
    own_display_name: &str,
    existing_profiles: &[MemoryProfileRecord],
    bot_aliases: &[String],
    peer_bot_names: &[String],
    note_guard: &NoteAliasGuard,
) -> String {
    let mut own_names: HashSet<String> = HashSet::new();
    let own_dn = own_display_name.trim().to_ascii_lowercase();
    if !own_dn.is_empty() {
        own_names.insert(own_dn);
    }
    let mut others_aliases: Vec<String> = Vec::new();
    let mut others_display_names: HashSet<String> = HashSet::new();
    for p in existing_profiles {
        if p.user_id == target_uid {
            let dn = p.display_name.trim().to_ascii_lowercase();
            if !dn.is_empty() {
                own_names.insert(dn);
            }
            continue;
        }
        let dn = p.display_name.trim().to_ascii_lowercase();
        if dn.chars().count() >= 2 {
            others_display_names.insert(dn);
        }
        for tok in split_alias_tokens(&p.aliases) {
            let low = tok.to_ascii_lowercase();
            if !note_guard.owned_by_self.iter().any(|own| own == &low) {
                others_aliases.push(low);
            }
        }
    }
    for tok in PEER_BOT_RESERVED_ALIASES
        .iter()
        .chain(SELF_BOT_RESERVED_ALIASES.iter())
    {
        others_aliases.push(tok.to_ascii_lowercase());
    }
    for tok in bot_aliases
        .iter()
        .chain(peer_bot_names.iter())
        .chain(note_guard.claimed_by_others.iter())
    {
        let lower = tok.trim().to_ascii_lowercase();
        if !lower.is_empty() {
            others_aliases.push(lower);
        }
    }
    let mut kept: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for tok in split_alias_tokens(raw_aliases) {
        if tok.chars().count() > MAX_ALIAS_CHARS {
            continue;
        }
        let lower = tok.to_ascii_lowercase();
        let conflicts = own_names.contains(&lower)
            || GENERIC_NON_ALIAS_TERMS.iter().any(|g| *g == lower)
            || others_display_names.contains(&lower)
            || others_aliases
                .iter()
                .any(|other| alias_conflicts_with_other(&lower, other));
        if conflicts || !seen.insert(lower) {
            continue;
        }
        kept.push(tok.to_string());
        if kept.len() >= MAX_ALIASES_PER_USER {
            break;
        }
    }
    kept.join("、")
}

/// 合并历史旧外号与本次新外号后统一过护栏清洗，确保旧版本残留的同行 Bot 脏外号、泛称、长句或与群昵称重复词在更新时被彻底清除。
#[allow(clippy::too_many_arguments)]
pub(super) fn sanitize_combined_aliases(
    old_aliases: &str,
    new_aliases: &str,
    target_uid: &str,
    own_display_name: &str,
    existing_profiles: &[MemoryProfileRecord],
    bot_aliases: &[String],
    peer_bot_names: &[String],
    note_guard: &NoteAliasGuard,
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
        own_display_name,
        existing_profiles,
        bot_aliases,
        peer_bot_names,
        note_guard,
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
    extra_forbidden: &[String],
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
    for tok in bot_aliases
        .iter()
        .chain(peer_bot_names.iter())
        .chain(extra_forbidden.iter())
    {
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

    let other_cloned_clauses =
        super::memory_plan::collect_other_profile_normalized_clauses(target_uid, existing_profiles);
    let mut kept_clauses: Vec<&str> = Vec::new();
    for raw_clause in head.split(['；', ';', '。']) {
        let clause = raw_clause.trim();
        if clause.is_empty() {
            continue;
        }
        let lower = clause.to_ascii_lowercase();
        let is_claim = ALIAS_CLAIM_TRIGGERS.iter().any(|k| clause.contains(k));
        let hits_other = is_claim && forbidden_tokens.iter().any(|tok| lower.contains(tok));
        let is_transient = TRANSIENT_SUMMARY_PHRASES.iter().any(|k| clause.contains(k));
        let is_peer_interaction =
            is_peer_bot_interaction_clause(&lower, bot_aliases, peer_bot_names);
        let is_cloned_clause = {
            let norm = normalize_summary_for_similarity(clause);
            norm.chars().count() >= 8 && other_cloned_clauses.contains(&norm)
        };
        if !hits_other && !is_transient && !is_peer_interaction && !is_cloned_clause {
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

fn is_peer_bot_interaction_clause(
    lower: &str,
    bot_aliases: &[String],
    peer_bot_names: &[String],
) -> bool {
    let mentions_self = SELF_BOT_RESERVED_ALIASES.iter().any(|k| lower.contains(k))
        || bot_aliases
            .iter()
            .any(|a| !a.trim().is_empty() && lower.contains(&a.trim().to_ascii_lowercase()));
    if mentions_self {
        return false;
    }
    let mentions_peer = PEER_BOT_RESERVED_ALIASES.iter().any(|k| lower.contains(k))
        || peer_bot_names
            .iter()
            .any(|n| !n.trim().is_empty() && lower.contains(&n.trim().to_ascii_lowercase()));
    mentions_peer && PEER_BOT_INTERACTION_VERBS.iter().any(|v| lower.contains(v))
}

pub(super) fn strip_impression_tail(s: &str) -> &str {
    let anchor = s
        .rfind("相处印象")
        .or_else(|| s.rfind("相处："))
        .or_else(|| s.rfind("印象："));
    match anchor {
        Some(idx) if idx > 0 => s[..idx].trim(),
        _ => s.trim(),
    }
}

pub(super) fn normalize_summary_for_similarity(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_alphanumeric() || ('\u{4e00}'..='\u{9fff}').contains(c))
        .flat_map(char::to_lowercase)
        .collect()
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

pub(super) fn split_alias_tokens(raw: &str) -> impl Iterator<Item = &str> {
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
        let empty_guard = NoteAliasGuard::default();
        assert_eq!(
            strip_conflicting_aliases(
                "阿强、老周、周哥、陈先生、PeerBot、好姐妹",
                "200003",
                "阿强本尊",
                &existing,
                &bot_aliases,
                &peer_names,
                &empty_guard,
            ),
            "阿强"
        );
        assert_eq!(
            strip_conflicting_aliases(
                "老周、周总",
                "200001",
                "小周",
                &existing,
                &bot_aliases,
                &peer_names,
                &empty_guard,
            ),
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
                "阿明",
                &existing,
                &bot_aliases,
                &peer_names,
                &NoteAliasGuard::default(),
            ),
            "明明"
        );
        let leaked_other = "人类群友，爱玩梗。备考省考与事业编，近期热衷炒股及育儿话题，近期晒出外设报价。相处印象：爱接梗玩梗的活跃群友";
        assert!(super::super::memory_plan::is_cross_user_summary_bleed(leaked_other, "20003", &existing, &[]));
        assert!(!super::super::memory_plan::is_cross_user_summary_bleed(leaked_other, "20001", &existing, &[]));
        assert!(!super::super::memory_plan::is_cross_user_summary_bleed(
            "人类群友，爱玩梗。喜欢摄影与户外徒步，经常分享数码外设评测。相处印象：爱接梗玩梗的活跃群友",
            "20003",
            &existing,
            &[]
        ));
        assert_eq!(
            super::super::episode_worker::sanitize_episode_summary(
                "小星(我)吐槽这波操作，小星（我）建议重来",
                "小星"
            ),
            "小星吐槽这波操作，小星建议重来"
        );
        assert_eq!(
            super::super::episode_worker::sanitize_episode_keywords(
                "补货, 周边, 聊天, 补货, 小星, 集章, 调侃, 价格",
                "小星",
                &bot_aliases,
                &peer_names
            ),
            "补货,周边,集章,价格"
        );
        let scrubbed_sum = scrub_cross_user_alias_claims_in_summary(
            "爱玩硬核动作游戏；本次聊天中确认其外号“强哥”，并讨论了手柄；平时爱吃蛋挞；相处印象：务实爱玩梗的熟人",
            "20002",
            "明明",
            &existing,
            &bot_aliases,
            &peer_names,
            &[],
        );
        assert!(
            !scrubbed_sum.contains("强哥")
                && scrubbed_sum.contains("爱玩硬核动作游戏")
                && scrubbed_sum.contains("平时爱吃蛋挞")
                && scrubbed_sum.contains("相处印象：务实爱玩梗的熟人"),
            "got: {scrubbed_sum}"
        );
    }

    #[test]
    fn v4108_guardrails_strip_transient_peer_interaction_alias_cap_episode_noise_and_alias_notes() {
        let bot_aliases = vec!["小星".into(), "星澜".into()];
        let peer_names = vec!["grok".into(), "PeerBot".into()];
        let existing: Vec<MemoryProfileRecord> = Vec::new();

        let clean = scrub_cross_user_alias_claims_in_summary(
            "硬核策略游戏玩家；本次聊天中吐槽抽卡歪了；今天刚刚修好电脑；常向grok请教代码问题；平时爱喝冰美式；相处印象：热心靠谱的熟人",
            "20099",
            "小陈",
            &existing,
            &bot_aliases,
            &peer_names,
            &[],
        );
        assert!(
            clean.contains("硬核策略游戏玩家")
                && clean.contains("平时爱喝冰美式")
                && clean.contains("相处印象：热心靠谱的熟人")
                && !clean.contains("本次聊天")
                && !clean.contains("今天刚刚")
                && !clean.contains("grok"),
            "got: {clean}"
        );

        let safe_aliases = strip_conflicting_aliases(
            "阿亮、亮哥、亮子、老亮、小亮、大亮、亮总、亮神、这是一段超过六字的长句子称号",
            "20099",
            "阿亮",
            &existing,
            &bot_aliases,
            &peer_names,
            &NoteAliasGuard::default(),
        );
        assert_eq!(safe_aliases, "亮哥、亮子、老亮、小亮、大亮、亮总");

        let ep_kw = super::super::episode_worker::sanitize_episode_keywords(
            "grok,PeerBot,token消耗,缓存命中率,prompt,碳消耗,词1,词2,词3,词4,词5,词6,词7,词8,词9,词10",
            "小星",
            &bot_aliases,
            &peer_names,
        );
        assert_eq!(ep_kw, "词1,词2,词3,词4,词5,词6,词7,词8");

        assert!(is_invalid_alias_note("称呼:grok", "指代同行 AI", &peer_names));
        assert!(is_invalid_alias_note("称呼:谁说我不懂？", "群友随口反问句", &peer_names));
        assert!(is_invalid_alias_note("称呼:电子榨菜", "网络流行语，指下饭视频", &peer_names));
        assert!(!is_invalid_alias_note("称呼:老陈", "群友阿陈的常用外号", &peer_names));
    }

    #[test]
    fn v112_cross_table_alias_guard_peer_translit_block_and_episode_meta_strip() {
        let bot_aliases = vec!["小星".into(), "星澜".into()];
        let peer_names = vec!["grok".into(), "PeerBot".into()];
        let profiles = vec![
            MemoryProfileRecord {
                scope: "group_1".into(),
                user_id: "20001".into(),
                display_name: "阿哲".into(),
                aliases: "哲哥、博士".into(),
                summary: String::new(),
                updated_ts: 0,
            },
            MemoryProfileRecord {
                scope: "group_1".into(),
                user_id: "20002".into(),
                display_name: "阿明".into(),
                aliases: "明明、哲大爷".into(),
                summary: String::new(),
                updated_ts: 0,
            },
        ];
        let notes = vec![crate::store::MemoryNoteRecord {
            scope: "group_1".into(),
            topic_key: "称呼:哲大爷".into(),
            content: "群友对阿哲的戏称或阿哲自称".into(),
            keywords: "哲大爷,阿哲".into(),
            importance: 4,
            updated_ts: 0,
        }];
        let guard_for_other = super::super::memory_plan::collect_note_alias_guard(
            "20002",
            "阿明",
            &profiles,
            &notes,
        );
        assert_eq!(guard_for_other.claimed_by_others, vec!["哲大爷".to_string()]);
        assert_eq!(
            sanitize_combined_aliases(
                "明明、哲大爷",
                "老明",
                "20002",
                "阿明",
                &profiles,
                &bot_aliases,
                &peer_names,
                &guard_for_other,
            ),
            "明明、老明"
        );
        let guard_for_owner = super::super::memory_plan::collect_note_alias_guard(
            "20001",
            "阿哲",
            &profiles,
            &notes,
        );
        assert_eq!(guard_for_owner.owned_by_self, vec!["哲大爷".to_string()]);
        assert_eq!(
            sanitize_combined_aliases(
                "博士",
                "哲大爷",
                "20001",
                "阿哲",
                &profiles,
                &bot_aliases,
                &peer_names,
                &guard_for_owner,
            ),
            "博士、哲大爷"
        );

        assert!(is_invalid_alias_note(
            "称呼:皮尔宝",
            "群友对PeerBot的戏称，音译自某视频梗",
            &peer_names
        ));

        assert_eq!(
            super::super::episode_worker::sanitize_episode_summary(
                "群友讨论新卡池抽卡规划，未涉及其他模型言论。",
                "小星"
            ),
            "群友讨论新卡池抽卡规划。"
        );
        assert_eq!(
            super::super::episode_worker::sanitize_episode_summary(
                "大家聊了冬季零食，小星未发言。",
                "小星"
            ),
            "大家聊了冬季零食。"
        );
        assert_eq!(
            super::super::episode_worker::sanitize_episode_summary(
                "大家聊了机箱散热（小星全程未发言）。",
                "小星"
            ),
            "大家聊了机箱散热。"
        );
        assert_eq!(
            super::super::episode_worker::sanitize_episode_summary(
                "阿明问小星为什么没发言，小星(我)解释刚才在摸鱼。",
                "小星"
            ),
            "阿明问小星为什么没发言，小星解释刚才在摸鱼。"
        );
    }

    #[test]
    fn v113_clause_level_short_bleed_strip_and_item_noun_alias_block() {
        let bot_aliases = vec!["小星".into(), "星澜".into()];
        let peer_names = vec!["grok".into(), "PeerBot".into()];
        let existing = vec![MemoryProfileRecord {
            scope: "group_1".into(),
            user_id: "20005".into(),
            display_name: "小陈".into(),
            aliases: String::new(),
            summary: "群友，手办玩家；自己住；桌面用正常壁纸，不涩；买过装甲核心6；相处印象：爱凑热闹接梗的熟人".into(),
            updated_ts: 0,
        }];
        let scrubbed = scrub_cross_user_alias_claims_in_summary(
            "人类群友，爱玩梗；已立项文字冒险游戏；桌面用正常壁纸不涩；相处印象：爱凑热闹接梗的熟人",
            "20006",
            "阿明",
            &existing,
            &bot_aliases,
            &peer_names,
            &[],
        );
        assert!(
            !scrubbed.contains("壁纸")
                && scrubbed.contains("人类群友，爱玩梗")
                && scrubbed.contains("已立项文字冒险游戏")
                && scrubbed.contains("相处印象：爱凑热闹接梗的熟人"),
            "got: {scrubbed}"
        );
        let self_keep = scrub_cross_user_alias_claims_in_summary(
            "群友，手办玩家；桌面用正常壁纸，不涩；相处印象：爱凑热闹接梗的熟人",
            "20005",
            "",
            &existing,
            &bot_aliases,
            &peer_names,
            &[],
        );
        assert!(self_keep.contains("桌面用正常壁纸，不涩"), "got: {self_keep}");

        assert_eq!(
            strip_conflicting_aliases(
                "老林、林哥、群友、伙伴、机器人",
                "20007",
                "阿林",
                &existing,
                &bot_aliases,
                &peer_names,
                &NoteAliasGuard::default(),
            ),
            "老林、林哥"
        );
        assert!(is_invalid_alias_note("称呼:机器人", "群里对机器人的泛称", &peer_names));
    }

    #[test]
    fn v115_alias_peer_bot_reclassify_and_episode_meta_variants() {
        let peer_names = vec!["grok".to_string(), "隔壁猫猫".to_string()];
        assert!(is_invalid_alias_note(
            "称呼:小狐狸",
            "群友强行指认grok为“小狐狸”并索取互动，被grok否认。",
            &peer_names
        ));
        assert_eq!(
            normalize_distilled_note_topic_key(
                "称呼:小小大大",
                "群友对MiniMax模型的戏称，该公司旗下产品包括海螺AI。"
            ),
            "黑话:小小大大"
        );
        assert_eq!(
            normalize_distilled_note_topic_key("称呼:林警官", "群友对阿林(QQ:20007)的新戏称"),
            "称呼:林警官"
        );
        assert_eq!(
            super::super::episode_worker::sanitize_episode_summary(
                "众人讨论可乐口味偏好，全程无小星发言。",
                "小星"
            ),
            "众人讨论可乐口味偏好。"
        );
        assert_eq!(
            super::super::episode_worker::sanitize_episode_keywords(
                "盖章,桌面,版权,技术讨论",
                "小星",
                &[],
                &peer_names
            ),
            "盖章,桌面,版权"
        );
    }

    #[test]
    fn v117_ops_peer_note_guards_and_clean_profile_truncation() {
        use super::super::heuristics::is_invalid_non_alias_note;
        let peers = HashSet::from(["77777".to_string(), "77778".to_string()]);
        let blocked = HashSet::from(["99999".to_string()]);
        let peer_names = vec!["BotB".to_string(), "Grok".to_string()];

        assert!(is_invalid_non_alias_note(
            "AI创作:测试歌词",
            "BotB(QQ:77778)创作的复古风格歌词",
            "歌词,复古",
            &peers,
            &blocked,
            &peer_names
        ));
        assert!(is_invalid_non_alias_note(
            "AI行为:BotB口癖变更",
            "确认已删除默认高频触发词",
            "口癖",
            &peers,
            &blocked,
            &peer_names
        ));
        assert!(is_invalid_non_alias_note(
            "健康:服务重置异常",
            "软件提前重置，API渠道断流",
            "软件,重置",
            &peers,
            &blocked,
            &peer_names
        ));
        assert!(is_invalid_non_alias_note(
            "日常:随口推荐",
            "BotB(QQ:77778)推荐了一家餐厅",
            "餐厅",
            &peers,
            &blocked,
            &peer_names
        ));
        assert!(is_blocked_note_fields(
            "技术:隐式缓存TTL",
            "隐式缓存TTL延长至12小时",
            "缓存"
        ));
        assert!(is_blocked_note_fields(
            "技术:省钱配置",
            "通过Bridge层设置交互熔断",
            "配置"
        ));
        assert!(!is_invalid_non_alias_note(
            "健康:腰伤复健",
            "2026年12月上旬硬拉受伤，休整三天后做有氧",
            "腰伤,复健",
            &peers,
            &blocked,
            &peer_names
        ));
        assert!(!is_invalid_non_alias_note(
            "游戏:副本重置时间",
            "每周四凌晨副本重置，含Antigravity引擎关卡",
            "副本,关卡",
            &peers,
            &blocked,
            &peer_names
        ));
        assert!(!is_invalid_non_alias_note(
            "黑话:BotA",
            "群内同行AI(QQ:77777)的常见昵称",
            "BotA,grok",
            &peers,
            &blocked,
            &peer_names
        ));
        assert_eq!(
            super::super::episode_worker::sanitize_episode_keywords(
                "切尔西,利物浦,英超,API成本,蒸馏,德比",
                "小星",
                &[],
                &[]
            ),
            "切尔西,利物浦,英超,德比"
        );
        let raw = "主力机配置较高，长期熬夜；主玩卡牌游戏，线下店赛三战三胜；手机换了新款；英超老球迷；偏好牛肉面；部署并擅长通过长配置控制交互轮数以节省大量开销成本；相处印象：爱折腾的夜猫子";
        let clipped = crate::store::truncate_profile_summary(raw, 78);
        assert!(clipped.ends_with("；相处印象：爱折腾的夜猫子"), "{clipped}");
        assert!(clipped.contains("偏好牛肉面；相处印象："), "{clipped}");
    }

    #[test]
    fn v1115_auto_note_whitelist_alias_lock_and_peer_subject_guards() {
        use super::super::heuristics::is_invalid_non_alias_note;
        use super::super::memory_plan::{
            has_existing_alias_note, is_allowed_auto_group_note_prefix,
        };
        use crate::store::MemoryNoteRecord;

        let peers = HashSet::new();
        let blocked = HashSet::new();
        let peer_names = vec!["PeerBotX".to_string()];

        for key in [
            "AI工具:模型计费",
            "AI模型:高思考耗额",
            "AI语音:音色异常",
            "AI绘图:出图对比",
            "AI资讯:版本更新",
            "AI观点:审美对比",
        ] {
            assert!(
                is_invalid_non_alias_note(key, "某项测试内容", "测试", &peers, &blocked, &peer_names),
                "应拦截 AI* 前缀: {key}"
            );
        }

        assert!(is_invalid_non_alias_note(
            "工具:模型计费",
            "PeerBotX澄清订阅版体验不包含额外额度",
            "计费,额度",
            &peers,
            &blocked,
            &peer_names
        ));
        assert!(is_invalid_non_alias_note(
            "语音:Grok音色异常",
            "近期语音出现异常机械音",
            "音色,语音",
            &peers,
            &blocked,
            &peer_names
        ));
        assert!(
            !is_invalid_non_alias_note(
                "称呼:强哥",
                "群友阿伟(QQ:20001)的稳定外号。此前grok曾误将此称呼安在他人头上，经多次纠正确认。",
                "强哥,阿伟",
                &peers,
                &blocked,
                &peer_names
            ),
            "合法称呼笔记中仅提及历史纠错背景时绝不可被非称呼护栏误杀"
        );
        assert!(
            !is_invalid_non_alias_note(
                "黑话:PeerBotX",
                "群里对同行AI的常用昵称",
                "PeerBotX",
                &peers,
                &blocked,
                &peer_names
            ),
            "合法黑话/群梗词条放行"
        );

        for ok in [
            "黑话:老梗",
            "群梗:记账本",
            "称呼:强哥",
            "称呼：强哥",
            "约定:周末开黑",
            "行程:元旦漫展",
        ] {
            assert!(is_allowed_auto_group_note_prefix(ok), "应放行白名单前缀: {ok}");
        }
        for rejected in [
            "AI工具:计费",
            "数码:显示器",
            "游戏:配装",
            "八卦:选手传闻",
            "健康:体重进展",
            "无冒号杂项",
            "黑话:",
        ] {
            assert!(
                !is_allowed_auto_group_note_prefix(rejected),
                "常规自动群聊蒸馏应拦截非白名单前缀: {rejected}"
            );
        }

        let existing = vec![MemoryNoteRecord {
            scope: "group_1".to_string(),
            topic_key: "称呼:强哥".to_string(),
            content: "群友阿伟(QQ:20001)的稳定外号".to_string(),
            keywords: "强哥,阿伟".to_string(),
            importance: 4,
            updated_ts: 1,
        }];
        assert!(has_existing_alias_note("称呼:强哥", &existing));
        assert!(has_existing_alias_note("称呼：强哥", &existing));
        assert!(!has_existing_alias_note("称呼:阿明", &existing));
        assert!(!has_existing_alias_note("黑话:强哥", &existing));
    }

    #[test]
    fn v1116_disguised_slang_and_price_list_guards() {
        use super::super::heuristics::is_invalid_non_alias_note;
        let peers = HashSet::new();
        let blocked = HashSet::new();
        let peer_names = vec!["PeerBotX".to_string()];

        assert!(is_invalid_non_alias_note(
            "黑话:某专线套餐",
            "阿明(20002)推荐的专线服务，年费约1100元（5人拼单人均200+），提供500G流量/月。",
            "专线,拼单",
            &peers,
            &blocked,
            &peer_names
        ));
        assert!(is_invalid_non_alias_note(
            "黑话:备用按量服务",
            "阿明推荐的备用服务，支持按量付费（约35元/100G不过期），适合作为应急替补。",
            "备用,按量付费",
            &peers,
            &blocked,
            &peer_names
        ));
        assert!(is_invalid_non_alias_note(
            "黑话:头部节点名单",
            "PeerBotX列出的稳跑老牌一线专线包括站点A与站点B；站点C已换壳需避雷。",
            "专线,名单",
            &peers,
            &blocked,
            &peer_names
        ));

        assert!(!is_invalid_non_alias_note(
            "黑话:大善人家庭组",
            "群友共识某云端家庭组性价比高（约40元/月/人），被戏称为“大善人”。",
            "大善人,家庭组",
            &peers,
            &blocked,
            &peer_names
        ));
        assert!(!is_invalid_non_alias_note(
            "黑话:双模戏称",
            "群友对系列模型的戏称：标准版与轻量版各有外号。",
            "模型,戏称",
            &peers,
            &blocked,
            &peer_names
        ));
        assert!(!is_invalid_non_alias_note(
            "黑话:电表倒转",
            "指某群友使用服务时通过特定Bug使积分余额不降反增的现象。",
            "电表倒转,积分",
            &peers,
            &blocked,
            &peer_names
        ));
    }

    #[test]
    fn v1119_alias_note_rejects_bio_trivia_disguise() {
        let peer_names = vec!["BotB".to_string()];
        assert!(is_invalid_alias_note(
            "称呼:选手生日",
            "群友确认某电竞选手真实生日为2005年6月18日，曾为参赛改大年龄。",
            &peer_names
        ));
        assert!(!is_invalid_alias_note(
            "称呼:老李",
            "群友对阿甲(QQ:200001)的常用称呼与外号。",
            &peer_names
        ));
        assert!(!is_invalid_alias_note(
            "称呼:笛子",
            "群友对某汽车品牌的戏称，源自拼音首字母谐音。",
            &peer_names
        ));
    }
}
