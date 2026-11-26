use super::sanitize::{collapse_spaces_preserving_code, strip_think_blocks};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VoiceDirective {
    pub wants_voice: bool,
    pub instruction: Option<String>,
    pub cleaned_text: String,
}

/// 从模型输出中提取自主语音标记（支持 `[VOICE]` 及 `[VOICE:演技导演词]`），仅在非代码块区域生效，
/// 先剥离 `<think>...</think>` 防止内心独白中的 `[VOICE]` 误触发语音，并保持代码块缩进完整无损。
pub fn extract_voice_directive(input: &str) -> VoiceDirective {
    let without_think = strip_think_blocks(input);
    let mut wants_voice = false;
    let mut instruction: Option<String> = None;
    let mut out = String::with_capacity(without_think.len());

    for (idx, chunk) in without_think.split("```").enumerate() {
        if idx % 2 == 1 {
            out.push_str("```");
            out.push_str(chunk);
            out.push_str("```");
            continue;
        }
        let mut rest = chunk;
        while !rest.is_empty() {
            let maybe_open = rest.char_indices().find(|&(_, ch)| matches!(ch, '[' | '【'));
            let Some((open_idx, open_ch)) = maybe_open else {
                out.push_str(rest);
                break;
            };
            let close_ch = if open_ch == '[' { ']' } else { '】' };
            out.push_str(&rest[..open_idx]);
            let after_open = &rest[open_idx + open_ch.len_utf8()..];
            if let Some(close_rel) = after_open.find(close_ch) {
                let inner = after_open[..close_rel].trim();
                let upper = inner.to_ascii_uppercase();
                if upper == "VOICE" {
                    wants_voice = true;
                    rest = &after_open[close_rel + close_ch.len_utf8()..];
                    continue;
                }
                if upper.starts_with("VOICE:") || upper.starts_with("VOICE：") {
                    if let Some(colon_idx) = inner.find([':', '：']) {
                        let inst = inner[colon_idx + inner[colon_idx..].chars().next().map_or(1, char::len_utf8)..].trim();
                        if !inst.is_empty() {
                            instruction = Some(inst.to_string());
                        }
                        wants_voice = true;
                        rest = &after_open[close_rel + close_ch.len_utf8()..];
                        continue;
                    }
                }
            }
            out.push(open_ch);
            rest = after_open;
        }
    }

    let cleaned = collapse_spaces_preserving_code(&out);
    VoiceDirective {
        wants_voice,
        instruction,
        cleaned_text: cleaned.trim().to_string(),
    }
}

/// 剥离非 Qwen-Audio 兼容的圆括号发声标签（如 `(chuckle)` / `(sigh)` / `(laughs)` / `(gasp)`），大小写无关，保留 `[sigh]`/`[giggles]`。
pub fn strip_tts_non_qwen_tags(input: &str) -> String {
    const TAG_NAMES: [&str; 11] = [
        "chuckle", "chuckles", "laugh", "laughs", "laughter", "sigh", "sighs", "giggle", "giggles",
        "gasp", "whisper",
    ];
    let mut out = String::with_capacity(input.len());
    for (idx, chunk) in input.split("```").enumerate() {
        if idx % 2 == 1 {
            out.push_str("```");
            out.push_str(chunk);
            out.push_str("```");
            continue;
        }
        let mut rest = chunk;
        while !rest.is_empty() {
            let maybe_open = rest.char_indices().find(|&(_, ch)| matches!(ch, '(' | '（'));
            let Some((open_idx, open_ch)) = maybe_open else {
                out.push_str(rest);
                break;
            };
            let close_ch = if open_ch == '(' { ')' } else { '）' };
            out.push_str(&rest[..open_idx]);
            let after_open = &rest[open_idx + open_ch.len_utf8()..];
            if let Some(close_rel) = after_open.find(close_ch) {
                let inner = after_open[..close_rel].trim().to_ascii_lowercase();
                if TAG_NAMES.contains(&inner.as_str()) {
                    rest = &after_open[close_rel + close_ch.len_utf8()..];
                    continue;
                }
            }
            out.push(open_ch);
            rest = after_open;
        }
    }
    collapse_spaces_preserving_code(&out).trim().to_string()
}

/// 剥离 Qwen-Audio-3.1-TTS 专属方括号细粒度表演标签（如 `[sigh]` / `[giggles]` / `[gasp]`）
pub fn strip_qwen_audio_vocal_tags(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for (idx, chunk) in input.split("```").enumerate() {
        if idx % 2 == 1 {
            out.push_str("```");
            out.push_str(chunk);
            out.push_str("```");
            continue;
        }
        let mut rest = chunk;
        while !rest.is_empty() {
            let maybe_open = rest.char_indices().find(|&(_, ch)| matches!(ch, '[' | '【'));
            let Some((open_idx, open_ch)) = maybe_open else {
                out.push_str(rest);
                break;
            };
            let close_ch = if open_ch == '[' { ']' } else { '】' };
            out.push_str(&rest[..open_idx]);
            let after_open = &rest[open_idx + open_ch.len_utf8()..];
            if let Some(close_rel) = after_open.find(close_ch) {
                let inner = after_open[..close_rel].trim().to_ascii_lowercase();
                if matches!(
                    inner.as_str(),
                    "sigh"
                        | "sighs"
                        | "giggles"
                        | "giggle"
                        | "laughter"
                        | "laugh"
                        | "laughs"
                        | "chuckle"
                        | "chuckles"
                        | "gasp"
                        | "gasps"
                        | "angry"
                        | "whisper"
                        | "sob"
                        | "snicker"
                        | "yawn"
                ) {
                    rest = &after_open[close_rel + close_ch.len_utf8()..];
                    continue;
                }
            }
            out.push(open_ch);
            rest = after_open;
        }
    }
    collapse_spaces_preserving_code(&out).trim().to_string()
}

/// 当走纯文字回发、计算口播字数或记入聊天记录时，彻底剥离所有 TTS 专属表演标签。
pub fn strip_tts_expression_tags(input: &str) -> String {
    let without_non_qwen = strip_tts_non_qwen_tags(input);
    strip_qwen_audio_vocal_tags(&without_non_qwen)
}

/// 为 TTS 语音合成提取“纯待朗读台词”：
/// - 剔除所有纯括号舞台说明行（包含第 0 行，只要仍有剩余台词）和“翻译：/译文：/配送完毕/注：”旁白行；
/// - 正确处理英文句点 `.`（不强插中文逗号）。
pub fn extract_spoken_tts_text(raw_segments: &[String]) -> String {
    let mut paragraphs: Vec<String> = Vec::new();
    for seg in raw_segments {
        for line in seg.lines() {
            let trimmed = line.trim();
            if !trimmed.is_empty() {
                paragraphs.push(trimmed.to_string());
            }
        }
    }
    if paragraphs.is_empty() {
        return String::new();
    }

    let non_meta: Vec<String> = paragraphs
        .iter()
        .map(|line| strip_inline_translation_tail(line))
        .filter(|line| !line.is_empty() && !is_tts_meta_narration_line(line))
        .collect();

    let spoken_lines = if non_meta.is_empty() {
        paragraphs
            .into_iter()
            .map(|line| strip_inline_translation_tail(&line))
            .filter(|s| !s.is_empty())
            .collect()
    } else {
        non_meta
    };

    let mut speech_text = String::new();
    for seg in spoken_lines {
        if !speech_text.is_empty() {
            let last_char = speech_text.chars().last();
            let ends_ascii_sentence = matches!(last_char, Some('.' | '!' | '?' | ';' | ','));
            let ends_cjk_punct = matches!(
                last_char,
                Some('，' | '。' | '！' | '？' | '；' | '、' | '…')
            );
            if ends_ascii_sentence {
                speech_text.push(' ');
            } else if !ends_cjk_punct {
                speech_text.push('，');
            }
        }
        speech_text.push_str(&seg);
    }
    speech_text
}

fn is_tts_meta_narration_line(line: &str) -> bool {
    let t = line.trim();
    const PREFIX_CUES: [&str; 12] = [
        "翻译：",
        "翻译:",
        "译文：",
        "译文:",
        "注：",
        "注:",
        "备注：",
        "备注:",
        "（翻译",
        "(翻译",
        "（译文",
        "(译文",
    ];
    if PREFIX_CUES.iter().any(|kw| t.starts_with(kw)) {
        return true;
    }
    const SHORT_META_CUES: [&str; 4] = ["配送完毕", "播报完毕", "台词结束", "语音结束"];
    if SHORT_META_CUES
        .iter()
        .any(|kw| t.starts_with(kw) || (t.chars().count() <= 16 && t.contains(kw)))
    {
        return true;
    }
    if let Some(inner) = t.strip_prefix('（').and_then(|s| s.strip_suffix('）')) {
        if !inner.contains('（') && !inner.contains('）') {
            return true;
        }
    }
    if let Some(inner) = t.strip_prefix('(').and_then(|s| s.strip_suffix(')')) {
        if !inner.contains('(') && !inner.contains(')') {
            return true;
        }
    }
    false
}

fn strip_inline_translation_tail(line: &str) -> String {
    let mut out = line.trim();
    for marker in [
        "（翻译：",
        "（翻译:",
        "(翻译：",
        "(翻译:",
        "（译文：",
        "（译文:",
        "(译文：",
        "(译文:",
        " 翻译：",
        " 翻译:",
    ] {
        if let Some(pos) = out.find(marker) {
            let head = out[..pos].trim();
            if !head.is_empty() {
                out = head;
                break;
            }
        }
    }
    out.to_string()
}
