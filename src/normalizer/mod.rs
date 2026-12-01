mod cards;

pub use cards::{
    extract_record_file_from_onebot_msg, parse_qq_json_card, summarize_forward_nodes,
    summarize_forward_nodes_with_media, summarize_onebot_msg_data, ForwardSummary,
    QuotedMsgFallback,
};

use crate::config::BridgeConfig;
use crate::models::{MediaAttachment, MediaKind, NormalizedMessage, Scene};
use crate::util::truncate_chars;
use serde_json::Value;
use sha2::{Digest, Sha256};
use uuid::Uuid;

const MAX_INBOUND_TEXT_CHARS: usize = 16_000;

#[derive(Debug)]
pub enum InboundFrame {
    ApiResponse {
        echo: String,
        status: String,
        retcode: i64,
        message_id: Option<String>,
        data: Option<Value>,
    },
    MetaHeartbeat,
    IgnoredEvent(&'static str),
    Message(NormalizedMessage),
}

#[derive(Default)]
struct ParsedContent {
    text_parts: Vec<String>,
    user_text_parts: Vec<String>,
    mention_bot: bool,
    mentioned_targets: Vec<String>,
    mentioned_qqs: Vec<String>,
    has_forward: bool,
    reply_to_message: bool,
    reply_to_message_id: Option<String>,
    has_non_text_segment: bool,
    media: Vec<MediaAttachment>,
}

pub fn parse_onebot_frame(raw_json: &str, cfg: &BridgeConfig) -> Result<InboundFrame, String> {
    let val: Value =
        serde_json::from_str(raw_json).map_err(|e| format!("OneBot JSON 解析失败: {e}"))?;

    if val.get("post_type").is_none() {
        if let Some(echo) = val.get("echo").and_then(|v| v.as_str()) {
            let status = val
                .get("status")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown")
                .to_string();
            let retcode = val.get("retcode").and_then(|v| v.as_i64()).unwrap_or(-1);
            let data = val.get("data").cloned();
            let message_id = data
                .as_ref()
                .and_then(|d| val_to_id_string(d.get("message_id")));
            return Ok(InboundFrame::ApiResponse {
                echo: echo.to_string(),
                status,
                retcode,
                message_id,
                data,
            });
        }
        return Ok(InboundFrame::IgnoredEvent("unknown_non_post_frame"));
    }

    let post_type = val.get("post_type").and_then(|v| v.as_str()).unwrap_or("");
    match post_type {
        "meta_event" => return Ok(InboundFrame::MetaHeartbeat),
        "message_sent" => return Ok(InboundFrame::IgnoredEvent("self_message_sent")),
        "notice" => return Ok(InboundFrame::IgnoredEvent("group_or_friend_notice")),
        "request" => return Ok(InboundFrame::IgnoredEvent("friend_or_group_request")),
        "message" => {}
        _ => return Ok(InboundFrame::IgnoredEvent("unsupported_post_type")),
    }

    let message_type = val
        .get("message_type")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let scene = match message_type {
        "private" => Scene::Private,
        "group" => Scene::Group,
        _ => return Ok(InboundFrame::IgnoredEvent("unsupported_message_type")),
    };

    if let Some(sub_type) = val.get("sub_type").and_then(|v| v.as_str()) {
        if matches!(sub_type, "notice" | "anon") {
            return Ok(InboundFrame::IgnoredEvent("ignored_sub_type"));
        }
    }

    let sender_id = val_to_id_string(val.get("user_id")).unwrap_or_default();
    if sender_id.is_empty() {
        return Ok(InboundFrame::IgnoredEvent("missing_user_id"));
    }

    let group_id = if scene == Scene::Group {
        let gid = val_to_id_string(val.get("group_id")).unwrap_or_default();
        if gid.is_empty() {
            return Ok(InboundFrame::IgnoredEvent("missing_group_id"));
        }
        Some(gid)
    } else {
        None
    };

    let platform_message_id = val_to_id_string(val.get("message_id")).unwrap_or_default();
    let timestamp = val.get("time").and_then(|v| v.as_i64()).unwrap_or(0);
    let sender_name = extract_sender_name(&val, &sender_id);

    let mut parsed = ParsedContent::default();
    match val.get("message") {
        Some(Value::Array(segments)) => {
            parse_segment_array(segments, &cfg.bot_qq, &mut parsed);
        }
        Some(Value::String(cq_str)) => {
            parse_cq_string(cq_str, &cfg.bot_qq, &mut parsed);
        }
        _ => {
            if let Some(raw_msg) = val.get("raw_message").and_then(|v| v.as_str()) {
                parse_cq_string(raw_msg, &cfg.bot_qq, &mut parsed);
            }
        }
    }

    let raw_text = parsed.text_parts.join("").trim().to_string();
    let text = if raw_text.chars().count() > MAX_INBOUND_TEXT_CHARS {
        truncate_chars(&raw_text, MAX_INBOUND_TEXT_CHARS)
    } else {
        raw_text
    };
    // 仅对非合并转发的用户原文判定 name_matched，防止转发历史里出现机器人外号误唤醒！
    let user_text = parsed.user_text_parts.join("").trim().to_string();
    let lower_user_text = user_text.to_lowercase();
    let name_matched = !user_text.is_empty()
        && cfg
            .bot_aliases
            .iter()
            .any(|alias| matches_bot_alias(&lower_user_text, &alias.to_lowercase()));
    let is_pure_forward = parsed.has_forward && user_text.is_empty() && !parsed.mention_bot;

    let raw_event_hash = compute_event_hash(
        scene,
        group_id.as_deref().unwrap_or(""),
        &sender_id,
        &platform_message_id,
        timestamp,
        &text,
    );
    let target_part = group_id.as_deref().unwrap_or(&sender_id);
    let dedup_key = if !platform_message_id.is_empty() {
        format!("{}:{}:msg:{}", scene.as_str(), target_part, platform_message_id)
    } else {
        format!("{}:{}:hash:{}", scene.as_str(), target_part, raw_event_hash)
    };

    Ok(InboundFrame::Message(NormalizedMessage {
        event_id: Uuid::new_v4().to_string(),
        platform_message_id,
        dedup_key,
        scene,
        group_id,
        sender_id,
        sender_name,
        timestamp,
        text,
        mention_bot: parsed.mention_bot,
        mentioned_targets: parsed.mentioned_targets,
        mentioned_qqs: parsed.mentioned_qqs,
        is_pure_forward,
        reply_to_message: parsed.reply_to_message,
        reply_to_message_id: parsed.reply_to_message_id,
        name_matched,
        media: parsed.media,
        has_non_text_segment: parsed.has_non_text_segment,
        raw_event_hash,
    }))
}

fn extract_sender_name(val: &Value, fallback_sender_id: &str) -> String {
    val.get("sender")
        .and_then(|s| {
            let card = s
                .get("card")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|v| !v.is_empty());
            let nick = s
                .get("nickname")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|v| !v.is_empty());
            card.or(nick)
        })
        .unwrap_or(fallback_sender_id)
        .to_string()
}

fn compute_event_hash(
    scene: Scene,
    group_id: &str,
    sender_id: &str,
    platform_message_id: &str,
    timestamp: i64,
    text: &str,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(scene.as_str().as_bytes());
    hasher.update(b"|");
    hasher.update(group_id.as_bytes());
    hasher.update(b"|");
    hasher.update(sender_id.as_bytes());
    hasher.update(b"|");
    hasher.update(platform_message_id.as_bytes());
    hasher.update(b"|");
    hasher.update(timestamp.to_string().as_bytes());
    hasher.update(b"|");
    hasher.update(text.as_bytes());
    hex::encode(hasher.finalize())
}

fn parse_segment_array(segments: &[Value], bot_qq: &str, out: &mut ParsedContent) {
    for seg in segments {
        let seg_type = seg.get("type").and_then(|v| v.as_str()).unwrap_or("");
        let data = seg.get("data").unwrap_or(&Value::Null);
        match seg_type {
            "text" => {
                if let Some(t) = data.get("text").and_then(|v| v.as_str()) {
                    out.text_parts.push(t.to_string());
                    out.user_text_parts.push(t.to_string());
                }
            }
            "at" => {
                if let Some(qq) = val_to_id_string(data.get("qq")) {
                    if qq == bot_qq {
                        out.mention_bot = true;
                    } else if qq != "all" {
                        if !out.mentioned_qqs.contains(&qq) {
                            out.mentioned_qqs.push(qq.clone());
                        }
                        let label = data
                            .get("name")
                            .and_then(|v| v.as_str())
                            .map(|s| s.trim().trim_start_matches('@').to_string())
                            .filter(|s| !s.is_empty())
                            .unwrap_or_else(|| format!("QQ:{qq}"));
                        // 若该 @旁人 出现在 @机器人之后或句中，原位保留 `@称呼` 防止挖空主宾语（如“你觉得 @张三 打得过 @李四 吗”）
                        let inline_after_text = out.mention_bot
                            || out.text_parts.iter().any(|p| !p.trim().is_empty());
                        if inline_after_text {
                            let token = format!("@{label}");
                            out.text_parts.push(token.clone());
                            out.user_text_parts.push(token);
                        }
                        if !out.mentioned_targets.contains(&label) {
                            out.mentioned_targets.push(label);
                        }
                    }
                }
            }
            "reply" => {
                out.reply_to_message = true;
                if out.reply_to_message_id.is_none() {
                    out.reply_to_message_id = val_to_id_string(data.get("id"));
                }
            }
            "face" => out.has_non_text_segment = true,
            "image" => {
                out.has_non_text_segment = true;
                out.media.push(parse_image_segment_data(data));
            }
            "record" => {
                out.has_non_text_segment = true;
                out.media.push(MediaAttachment {
                    kind: MediaKind::Record,
                    url: data.get("url").and_then(|v| v.as_str()).map(String::from),
                    file: data.get("file").and_then(|v| v.as_str()).map(String::from),
                    is_sticker: false,
                });
            }
            "file" => {
                out.has_non_text_segment = true;
                out.media.push(MediaAttachment {
                    kind: MediaKind::File,
                    url: data.get("url").and_then(|v| v.as_str()).map(String::from),
                    file: data.get("file").and_then(|v| v.as_str()).map(String::from),
                    is_sticker: false,
                });
            }
            "json" => {
                if let Some(summary) = data
                    .get("data")
                    .and_then(|v| v.as_str())
                    .and_then(parse_qq_json_card)
                {
                    out.text_parts.push(summary.clone());
                    out.user_text_parts.push(summary);
                } else {
                    out.has_non_text_segment = true;
                }
            }
            "forward" => {
                out.has_forward = true;
                let inline = data
                    .get("content")
                    .and_then(|v| v.as_array())
                    .and_then(|arr| summarize_forward_nodes_with_media(arr, 12, 600));
                if let Some(fwd) = inline {
                    out.text_parts.push(fwd.text);
                    for img in fwd.images {
                        out.media.push(img);
                    }
                } else {
                    out.has_non_text_segment = true;
                    let fwd_id = val_to_id_string(data.get("id").or_else(|| data.get("resid")));
                    out.media.push(MediaAttachment {
                        kind: MediaKind::Forward,
                        url: None,
                        file: fwd_id,
                        is_sticker: false,
                    });
                }
            }
            "video" => {
                out.has_non_text_segment = true;
                out.media.push(MediaAttachment {
                    kind: MediaKind::Video,
                    url: data.get("url").and_then(|v| v.as_str()).map(String::from),
                    file: data.get("file").and_then(|v| v.as_str()).map(String::from),
                    is_sticker: false,
                });
            }
            other if !other.is_empty() => {
                out.has_non_text_segment = true;
                out.media.push(MediaAttachment {
                    kind: MediaKind::Other(other.to_string()),
                    url: None,
                    file: None,
                    is_sticker: false,
                });
            }
            _ => {}
        }
    }
}

pub(super) fn parse_image_segment_data(data: &Value) -> MediaAttachment {
    let sub_type_is_sticker = data
        .get("sub_type")
        .or_else(|| data.get("subType"))
        .and_then(|v| v.as_i64().or_else(|| v.as_str().and_then(|s| s.parse::<i64>().ok())))
        .map(|n| n == 1)
        .unwrap_or(false);
    let summary_is_sticker = data
        .get("summary")
        .and_then(|v| v.as_str())
        .map(|s| s.contains("表情"))
        .unwrap_or(false);
    MediaAttachment {
        kind: MediaKind::Image,
        url: data.get("url").and_then(|v| v.as_str()).map(String::from),
        file: data.get("file").and_then(|v| v.as_str()).map(String::from),
        is_sticker: sub_type_is_sticker || summary_is_sticker,
    }
}

pub(super) fn val_to_id_string(v: Option<&Value>) -> Option<String> {
    match v {
        Some(Value::Number(n)) => Some(n.to_string()),
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        }
        _ => None,
    }
}

fn parse_cq_string(input: &str, bot_qq: &str, out: &mut ParsedContent) {
    let mut rest = input;
    while let Some(start) = rest.find("[CQ:") {
        let before = &rest[..start];
        if !before.is_empty() {
            let u = unescape_cq(before);
            out.text_parts.push(u.clone());
            out.user_text_parts.push(u);
        }
        let after_start = &rest[start + 4..];
        let Some(end) = after_start.find(']') else {
            let u = unescape_cq(rest);
            out.text_parts.push(u.clone());
            out.user_text_parts.push(u);
            return;
        };
        let body = &after_start[..end];
        let mut parts = body.split(',');
        let cq_type = parts.next().unwrap_or("").trim();
        let mut kv = std::collections::HashMap::new();
        for p in parts {
            if let Some((k, v)) = p.split_once('=') {
                kv.insert(k.trim(), unescape_cq(v.trim()));
            }
        }
        apply_cq_tag(cq_type, &kv, bot_qq, out);
        rest = &after_start[end + 1..];
    }
    if !rest.is_empty() {
        let u = unescape_cq(rest);
        out.text_parts.push(u.clone());
        out.user_text_parts.push(u);
    }
}

fn apply_cq_tag(
    cq_type: &str,
    kv: &std::collections::HashMap<&str, String>,
    bot_qq: &str,
    out: &mut ParsedContent,
) {
    match cq_type {
        "at" => {
            if let Some(qq) = kv.get("qq").map(|s| s.as_str()) {
                if qq == bot_qq {
                    out.mention_bot = true;
                } else if !qq.is_empty() && qq != "all" {
                    let qq_owned = qq.to_string();
                    if !out.mentioned_qqs.contains(&qq_owned) {
                        out.mentioned_qqs.push(qq_owned);
                    }
                    let label = kv
                        .get("name")
                        .map(|s| s.trim().trim_start_matches('@').to_string())
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| format!("QQ:{qq}"));
                    let inline_after_text = out.mention_bot
                        || out.text_parts.iter().any(|p| !p.trim().is_empty());
                    if inline_after_text {
                        let token = format!("@{label}");
                        out.text_parts.push(token.clone());
                        out.user_text_parts.push(token);
                    }
                    if !out.mentioned_targets.contains(&label) {
                        out.mentioned_targets.push(label);
                    }
                }
            }
        }
        "reply" => {
            out.reply_to_message = true;
            if out.reply_to_message_id.is_none() {
                out.reply_to_message_id = kv
                    .get("id")
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty());
            }
        }
        "image" => {
            out.has_non_text_segment = true;
            let is_sticker = kv.get("sub_type").map(|s| s.as_str()) == Some("1")
                || kv.get("subType").map(|s| s.as_str()) == Some("1")
                || kv.get("summary").map(|s| s.contains("表情")).unwrap_or(false);
            out.media.push(MediaAttachment {
                kind: MediaKind::Image,
                url: kv.get("url").cloned(),
                file: kv.get("file").cloned(),
                is_sticker,
            });
        }
        "record" => {
            out.has_non_text_segment = true;
            out.media.push(MediaAttachment {
                kind: MediaKind::Record,
                url: kv.get("url").cloned(),
                file: kv.get("file").cloned(),
                is_sticker: false,
            });
        }
        "file" => {
            out.has_non_text_segment = true;
            out.media.push(MediaAttachment {
                kind: MediaKind::File,
                url: kv.get("url").cloned(),
                file: kv.get("file").cloned(),
                is_sticker: false,
            });
        }
        "json" => {
            if let Some(summary) = kv.get("data").and_then(|raw| parse_qq_json_card(raw)) {
                out.text_parts.push(summary.clone());
                out.user_text_parts.push(summary);
            } else {
                out.has_non_text_segment = true;
            }
        }
        "forward" => {
            out.has_forward = true;
            out.has_non_text_segment = true;
            out.media.push(MediaAttachment {
                kind: MediaKind::Forward,
                url: None,
                file: kv.get("id").or_else(|| kv.get("resid")).cloned(),
                is_sticker: false,
            });
        }
        "video" => {
            out.has_non_text_segment = true;
            out.media.push(MediaAttachment {
                kind: MediaKind::Video,
                url: kv.get("url").cloned(),
                file: kv.get("file").cloned(),
                is_sticker: false,
            });
        }
        _ => out.has_non_text_segment = true,
    }
}

fn unescape_cq(s: &str) -> String {
    s.replace("&#91;", "[")
        .replace("&#93;", "]")
        .replace("&#44;", ",")
        .replace("&amp;", "&")
}

pub fn matches_bot_alias(lower_text: &str, lower_alias: &str) -> bool {
    let alias = lower_alias.trim();
    if alias.is_empty() {
        return false;
    }
    if !alias.is_ascii() {
        return lower_text.contains(alias);
    }
    let bytes = lower_text.as_bytes();
    let mut offset = 0usize;
    while let Some(rel) = lower_text[offset..].find(alias) {
        let start = offset + rel;
        let end = start + alias.len();
        let prev_is_ascii_word =
            start > 0 && (bytes[start - 1].is_ascii_alphanumeric() || bytes[start - 1] == b'_');
        let next_is_ascii_word =
            end < bytes.len() && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_');
        let next_is_model_hyphen =
            end + 1 < bytes.len() && bytes[end] == b'-' && bytes[end + 1].is_ascii_alphanumeric();
        if !prev_is_ascii_word && !next_is_ascii_word && !next_is_model_hyphen {
            return true;
        }
        offset = end;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::{matches_bot_alias, parse_segment_array, ParsedContent};
    use serde_json::json;

    #[test]
    fn ascii_alias_word_boundary_ignores_model_names() {
        assert!(matches_bot_alias("qwen 在吗", "qwen"));
        assert!(matches_bot_alias("问下qwen今晚吃啥", "qwen"));
        assert!(matches_bot_alias("qwen3.7plus 问问qwen", "qwen"));
        assert!(!matches_bot_alias("日常水群用qwen3.7plus正经用qwen4max", "qwen"));
        assert!(!matches_bot_alias("qwen-max 和 qwen-plus 价格差五倍", "qwen"));
        assert!(matches_bot_alias("星澜今晚吃啥", "星澜"));
    }

    #[test]
    fn normalizer_tracks_mentioned_qqs_and_pure_forward_flag() {
        let mut out = ParsedContent::default();
        let segs = vec![
            json!({ "type": "at", "data": { "qq": "77777", "name": "BotB" } }),
            json!({ "type": "text", "data": { "text": " 你看这个" } }),
        ];
        parse_segment_array(&segs, "10001", &mut out);
        assert_eq!(out.mentioned_qqs, vec!["77777".to_string()]);
        assert!(!out.has_forward);

        let mut fwd_out = ParsedContent::default();
        let fwd_segs = vec![json!({
            "type": "forward",
            "data": {
                "id": "fwd-1",
                "content": [
                    { "sender": { "nickname": "老王" }, "raw_message": "小星刚才真厉害" }
                ]
            }
        })];
        parse_segment_array(&fwd_segs, "10001", &mut fwd_out);
        assert!(fwd_out.has_forward);
        assert!(
            fwd_out.user_text_parts.is_empty(),
            "纯转发聊天记录卡片内容不应混入用户本人文本导致误触发叫名唤醒"
        );
    }
}
