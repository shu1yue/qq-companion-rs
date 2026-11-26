use super::{parse_image_segment_data, val_to_id_string};
use crate::models::MediaAttachment;
use serde_json::Value;

const MAX_SHARE_CARD_URL_CHARS: usize = 1024;
const MAX_FORWARD_EXTRACTED_IMAGES: usize = 4;

#[derive(Debug, Clone)]
pub struct ForwardSummary {
    pub text: String,
    pub images: Vec<MediaAttachment>,
}

#[derive(Debug, Clone)]
pub struct QuotedMsgFallback {
    pub sender_id: String,
    pub sender_name: String,
    pub is_bot_self: bool,
    pub summary_line: String,
    pub raw_content: String,
    pub images: Vec<MediaAttachment>,
    pub record_file: Option<String>,
}

pub fn extract_record_file_from_onebot_msg(data: &Value) -> Option<String> {
    let arr = data.get("message").and_then(|v| v.as_array())?;
    for seg in arr {
        if seg.get("type").and_then(|v| v.as_str()) == Some("record") {
            if let Some(f) = seg
                .get("data")
                .and_then(|d| d.get("file"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return Some(f.to_string());
            }
        }
    }
    None
}

/// 纯确定性解析 QQ 分享卡片（B站小程序、小红书/公众号/新闻图文卡片、合并转发预览）。
/// 保留完整链接（最高 1024 字符），绝不在 180 字符处腰斩带 query 参数的长分享 URL。
pub fn parse_qq_json_card(raw_json: &str) -> Option<String> {
    let val: Value = serde_json::from_str(raw_json.trim()).ok()?;
    let prompt = val
        .get("prompt")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .unwrap_or("");
    let meta = val.get("meta");

    let mut source = String::new();
    let mut title = String::new();
    let mut desc = String::new();
    let mut url = String::new();

    if let Some(d1) = meta.and_then(|m| m.get("detail_1")) {
        source = d1.get("title").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
        desc = d1.get("desc").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
        url = d1
            .get("qqdocurl")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                d1.get("url")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or("")
            .to_string();
    } else if let Some(news) = meta.and_then(|m| m.get("news")) {
        source = news.get("tag").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
        title = news.get("title").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
        desc = news.get("desc").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
        url = news
            .get("jumpUrl")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                news.get("url")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or("")
            .to_string();
    } else if let Some(music) = meta.and_then(|m| m.get("music")) {
        source = music.get("tag").and_then(|v| v.as_str()).unwrap_or("音乐").trim().to_string();
        title = music.get("title").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
        desc = music.get("desc").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
        url = music
            .get("jumpUrl")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                music
                    .get("musicUrl")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or("")
            .to_string();
    } else if let Some(detail) = meta.and_then(|m| m.get("detail")) {
        source = detail
            .get("source")
            .and_then(|v| v.as_str())
            .unwrap_or("聊天记录")
            .trim()
            .to_string();
        if let Some(arr) = detail.get("news").and_then(|v| v.as_array()) {
            let previews: Vec<&str> = arr
                .iter()
                .filter_map(|item| item.get("text").and_then(|t| t.as_str()))
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .take(4)
                .collect();
            desc = previews.join(" / ");
        }
    }

    let mut parts: Vec<String> = Vec::new();
    if !source.is_empty() {
        parts.push(source);
    }
    if !title.is_empty() {
        parts.push(title);
    }
    if !desc.is_empty() && desc != parts.last().map(|s| s.as_str()).unwrap_or("") {
        let short_desc: String = desc.chars().take(120).collect();
        parts.push(short_desc);
    }
    if parts.is_empty() && !prompt.is_empty() {
        let short_prompt: String = prompt.chars().take(120).collect();
        parts.push(short_prompt);
    }
    if parts.is_empty() {
        return None;
    }
    if url.starts_with("http://") || url.starts_with("https://") {
        let safe_url: String = url.chars().take(MAX_SHARE_CARD_URL_CHARS).collect();
        parts.push(safe_url);
    }
    Some(format!("[分享卡片: {}]", parts.join(" | ")))
}

pub fn summarize_forward_nodes(
    nodes: &[Value],
    max_nodes: usize,
    max_chars: usize,
) -> Option<String> {
    summarize_forward_nodes_with_media(nodes, max_nodes, max_chars).map(|s| s.text)
}

/// 展开合并转发节点，同时提取内嵌的正经图片附件（最多 4 张），避免转发里的截图丢失。
pub fn summarize_forward_nodes_with_media(
    nodes: &[Value],
    max_nodes: usize,
    max_chars: usize,
) -> Option<ForwardSummary> {
    let mut lines: Vec<String> = Vec::new();
    let mut images: Vec<MediaAttachment> = Vec::new();
    let mut total_chars = 0usize;

    let mut text_budget_full = false;
    for node in nodes.iter().take(max_nodes.max(1)) {
        let sender = extract_forward_sender(node);
        let content_val = node
            .get("message")
            .or_else(|| node.get("data").and_then(|d| d.get("content")))
            .or_else(|| node.get("data").and_then(|d| d.get("message")))
            .or_else(|| node.get("content"))
            .or_else(|| node.get("raw_message"));

        let body = extract_forward_node_content(content_val, &mut images);
        if text_budget_full || body.is_empty() {
            continue;
        }
        // 单节点文本放宽至 420 字，避免转发里的 B 站/新闻分享卡片末尾 URL 被腰斩；超文本上限后仍继续收集后半段节点图片
        let body_clipped: String = body.chars().take(420).collect();
        let entry = format!("{sender}: {body_clipped}");
        let entry_len = entry.chars().count();
        if total_chars > 0 && total_chars + entry_len + 3 > max_chars {
            text_budget_full = true;
            continue;
        }
        total_chars += entry_len + 3;
        lines.push(entry);
    }

    if lines.is_empty() && images.is_empty() {
        return None;
    }
    let more_suffix = if nodes.len() > lines.len() {
        format!(" …(共{}条)", nodes.len())
    } else {
        String::new()
    };
    let text = if lines.is_empty() {
        format!("[转发聊天记录: 包含 {} 张图片{more_suffix}]", images.len())
    } else {
        format!("[转发聊天记录: {}{more_suffix}]", lines.join(" | "))
    };
    Some(ForwardSummary { text, images })
}

/// 解析 OneBot 11 `get_msg` 返回的 `data` 字段，用于引用早于内存缓冲的旧消息时完整还原说话人、原文和附带图片。
pub fn summarize_onebot_msg_data(
    data: &Value,
    bot_qq: &str,
    bot_name: &str,
) -> Option<QuotedMsgFallback> {
    let sender_id = val_to_id_string(
        data.get("user_id")
            .or_else(|| data.get("sender").and_then(|s| s.get("user_id"))),
    )
    .unwrap_or_default();
    let is_bot_self = !bot_qq.is_empty() && sender_id == bot_qq;
    let sender_name = data
        .get("sender")
        .and_then(|s| {
            s.get("card")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .or_else(|| {
                    s.get("nickname")
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .filter(|v| !v.is_empty())
                })
        })
        .unwrap_or(if is_bot_self { bot_name } else { &sender_id })
        .to_string();

    let mut images = Vec::new();
    let content_val = data.get("message").or_else(|| data.get("raw_message"));
    let record_file = extract_record_file_from_onebot_msg(data);
    let raw_content = extract_forward_node_content(content_val, &mut images);
    if raw_content.is_empty() && images.is_empty() && record_file.is_none() {
        return None;
    }
    let display = if raw_content.is_empty() {
        if record_file.is_some() {
            "[语音]".to_string()
        } else {
            "[图片]".to_string()
        }
    } else {
        raw_content.chars().take(480).collect()
    };
    let summary_line = if is_bot_self {
        format!("{bot_name}(我): {display}")
    } else if sender_id.is_empty() {
        format!("{sender_name}: {display}")
    } else {
        format!("{sender_name}(QQ:{sender_id}): {display}")
    };
    Some(QuotedMsgFallback {
        sender_id,
        sender_name,
        is_bot_self,
        summary_line,
        raw_content: display,
        images,
        record_file,
    })
}

fn extract_forward_sender(node: &Value) -> &str {
    node.get("sender")
        .and_then(|s| {
            s.get("card")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    s.get("nickname")
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                })
        })
        .or_else(|| {
            node.get("data")
                .and_then(|d| d.get("nickname"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .or_else(|| {
            node.get("nickname")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("群友")
}

fn extract_forward_node_content(
    val: Option<&Value>,
    images: &mut Vec<MediaAttachment>,
) -> String {
    match val {
        Some(Value::String(s)) => s.trim().replace('\n', " "),
        Some(Value::Array(arr)) => {
            let mut parts: Vec<String> = Vec::new();
            for seg in arr {
                let seg_type = seg.get("type").and_then(|v| v.as_str()).unwrap_or("");
                let data = seg.get("data").unwrap_or(&Value::Null);
                match seg_type {
                    "text" => {
                        if let Some(t) = data.get("text").and_then(|v| v.as_str()) {
                            let clean = t.trim().replace('\n', " ");
                            if !clean.is_empty() {
                                parts.push(clean);
                            }
                        }
                    }
                    "at" => {
                        if let Some(qq) = val_to_id_string(data.get("qq")) {
                            let label = data
                                .get("name")
                                .and_then(|v| v.as_str())
                                .map(|s| s.trim().trim_start_matches('@'))
                                .filter(|s| !s.is_empty())
                                .unwrap_or(&qq);
                            parts.push(format!("@{label}"));
                        }
                    }
                    "image" => {
                        let att = parse_image_segment_data(data);
                        if !att.is_sticker && images.len() < MAX_FORWARD_EXTRACTED_IMAGES {
                            images.push(att);
                        }
                        parts.push("[图片]".to_string());
                    }
                    "record" => parts.push("[语音]".to_string()),
                    "video" => parts.push("[视频]".to_string()),
                    "json" => {
                        if let Some(raw) = data.get("data").and_then(|v| v.as_str()) {
                            if let Some(card) = parse_qq_json_card(raw) {
                                parts.push(card);
                            } else {
                                parts.push("[卡片]".to_string());
                            }
                        }
                    }
                    "forward" => {
                        if let Some(sub) = data
                            .get("content")
                            .and_then(|v| v.as_array())
                            .and_then(|arr| summarize_forward_nodes(arr, 4, 200))
                        {
                            parts.push(sub);
                        } else {
                            parts.push("[嵌套转发]".to_string());
                        }
                    }
                    _ => {}
                }
            }
            parts.join(" ").trim().to_string()
        }
        _ => String::new(),
    }
}
