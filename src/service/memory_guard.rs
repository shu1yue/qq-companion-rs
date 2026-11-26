use crate::store::MemoryProfileRecord;
use std::collections::HashSet;

const EXTRA_PEER_BOT_TOKENS: &[&str] = &["grok", "gemini", "claude", "chatgpt"];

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

/// 防止蒸馏模型在多人混聊时把 B 群友已有的专属外号串写进 A 群友的 `aliases`。
pub(super) fn strip_conflicting_aliases(
    raw_aliases: &str,
    target_uid: &str,
    existing_profiles: &[MemoryProfileRecord],
) -> String {
    let mut others_aliases: HashSet<String> = HashSet::new();
    for p in existing_profiles {
        if p.user_id == target_uid {
            continue;
        }
        for tok in split_alias_tokens(&p.aliases) {
            others_aliases.insert(tok.to_ascii_lowercase());
        }
    }
    let mut kept: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for tok in split_alias_tokens(raw_aliases) {
        let lower = tok.to_ascii_lowercase();
        if others_aliases.contains(&lower) || !seen.insert(lower) {
            continue;
        }
        kept.push(tok.to_string());
    }
    kept.join("、")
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
        assert_eq!(sanitize_distilled_topic_key("[重要度4] topic_key=\"群梗:画大饼\""), "群梗:画大饼");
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
                aliases: "杰哥".into(),
                summary: String::new(),
                updated_ts: 0,
            },
        ];
        assert_eq!(
            strip_conflicting_aliases("杰哥、老周", "200002", &existing),
            "杰哥"
        );
        assert_eq!(
            strip_conflicting_aliases("阿陈、陈同学、杰哥", "200003", &existing),
            "阿陈、陈同学"
        );
    }
}
