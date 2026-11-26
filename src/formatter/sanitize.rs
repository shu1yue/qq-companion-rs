use super::{NO_REPLY_TOKEN, WAIT_TOKEN};
use crate::models::TriggerKind;

/// 仅在非 ```` ``` ```` 代码块段落折叠连续多空格，100% 保护 Python/YAML/Rust/JSON 缩进。
pub(super) fn collapse_spaces_preserving_code(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for (idx, chunk) in input.split("```").enumerate() {
        if idx % 2 == 1 {
            out.push_str("```");
            out.push_str(chunk);
            out.push_str("```");
        } else {
            let mut prev_space = false;
            for ch in chunk.chars() {
                if ch == ' ' {
                    if !prev_space {
                        out.push(' ');
                    }
                    prev_space = true;
                } else {
                    prev_space = false;
                    out.push(ch);
                }
            }
        }
    }
    out
}

/// 在所有非代码块段落中剥离系统内部占位符、伪协议前缀、`<@QQ>` 与 OneBot `[CQ:at,...]` 艾特码。
pub(super) fn strip_internal_placeholders(input: &str) -> String {
    const PLACEHOLDERS: [&str; 6] = [
        "[未查看的历史图片]",
        "[未查看图片]",
        "[图片]",
        "[语音转写失败]",
        "[表情包]",
        "【未查看的历史图片】",
    ];
    let mut out = String::with_capacity(input.len());
    for (idx, chunk) in input.split("```").enumerate() {
        if idx % 2 == 1 {
            out.push_str("```");
            out.push_str(chunk);
            out.push_str("```");
        } else {
            let mut s = chunk.to_string();
            for p in PLACEHOLDERS {
                if s.contains(p) {
                    s = s.replace(p, "");
                }
            }
            s = strip_leaked_protocol_prefixes(&s);
            s = strip_raw_angle_and_cq_mentions(&s);
            out.push_str(&s);
        }
    }
    out.trim().to_string()
}

/// 逐行剥离思考预算截断时泄入的伪协议前缀（如 `[消息]:`、`[HH:MM:SS] 助手(我):`、`[助手(我)]:`）
fn strip_leaked_protocol_prefixes(input: &str) -> String {
    const PREFIXES: [&str; 22] = [
        "[消息]:",
        "[消息]：",
        "【消息】:",
        "【消息】：",
        "[文字]:",
        "[文字]：",
        "[文本]:",
        "[文本]：",
        "[回复]:",
        "[回复]：",
        "[正文]:",
        "[正文]：",
        "[助手]:",
        "[助手]：",
        "[助手(我)]:",
        "[助手(我)]：",
        "助手(我):",
        "助手(我)：",
        "小星(我):",
        "小星(我)：",
        "回复:",
        "回复：",
    ];
    let lines: Vec<String> = input
        .split('\n')
        .map(|line| {
            let mut cur = line.trim_start();
            // 剥离行首泄漏的 `[HH:MM:SS] `
            if cur.starts_with('[') && cur.len() >= 10 && cur.as_bytes()[9] == b']' {
                let inner = &cur[1..9];
                if inner.as_bytes()[2] == b':'
                    && inner.as_bytes()[5] == b':'
                    && inner
                        .bytes()
                        .enumerate()
                        .all(|(i, b)| i == 2 || i == 5 || b.is_ascii_digit())
                {
                    let rest = cur[10..].trim_start();
                    if !rest.is_empty() {
                        cur = rest;
                    }
                }
            }
            loop {
                let mut stripped_any = false;
                for p in PREFIXES {
                    if let Some(rest) = cur.strip_prefix(p) {
                        let candidate = rest.trim_start();
                        if !candidate.is_empty() {
                            cur = candidate;
                            stripped_any = true;
                            break;
                        }
                    }
                }
                if !stripped_any {
                    break;
                }
            }
            cur.to_string()
        })
        .collect();
    lines.join("\n")
}

/// 清理 Discord 风格 `<@100001>` / `<@!100001>` / `<@QQ:100001>` / `<@100001 昵称>` 与原始 `[CQ:at,qq=...]`
fn strip_raw_angle_and_cq_mentions(input: &str) -> String {
    let mut pass1 = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(pos) = rest.find("<@") {
        pass1.push_str(&rest[..pos]);
        let after = &rest[pos + 2..];
        let trimmed_sigil = after
            .strip_prefix('!')
            .or_else(|| after.strip_prefix("QQ:"))
            .or_else(|| after.strip_prefix("qq:"))
            .unwrap_or(after);
        if let Some(end) = trimmed_sigil.find('>') {
            let inner = trimmed_sigil[..end].trim();
            let first_tok = inner.split_whitespace().next().unwrap_or("");
            if (5..=15).contains(&first_tok.len())
                && first_tok.bytes().all(|b| b.is_ascii_digit())
            {
                let consumed = 2 + (after.len() - trimmed_sigil.len()) + end + 1;
                rest = &rest[pos + consumed..];
                continue;
            }
        }
        pass1.push_str("<@");
        rest = after;
    }
    pass1.push_str(rest);

    // 同步清理误吐出的 OneBot `[CQ:at,qq=12345]`
    let mut pass2 = String::with_capacity(pass1.len());
    let mut rem = pass1.as_str();
    while let Some(pos) = rem.find("[CQ:at,") {
        pass2.push_str(&rem[..pos]);
        if let Some(close) = rem[pos..].find(']') {
            rem = &rem[pos + close + 1..];
            continue;
        }
        pass2.push_str("[CQ:at,");
        rem = &rem[pos + 7..];
    }
    pass2.push_str(rem);
    pass2
}

/// 剥离非代码块段落中的 `---` 水平分割线与末尾短客服尾巴（限 <=80 字，绝不误斩真实多段内容）
pub(super) fn strip_qwen_customer_service_tail(input: &str) -> String {
    const CS_TAIL_HINTS: [&str; 7] = [
        "需要我帮你",
        "需要我为你",
        "还有什么可以帮",
        "还有什么需要",
        "要我帮你",
        "想了解更多",
        "如果你需要",
    ];
    let fence_count = input.matches("```").count();
    let (locked_prefix, inspect_part) = if fence_count == 0 {
        ("", input)
    } else if fence_count.is_multiple_of(2) {
        if let Some(last_close) = input.rfind("```") {
            let split_at = last_close + 3;
            (&input[..split_at], &input[split_at..])
        } else {
            return input.to_string();
        }
    } else {
        return input.to_string();
    };

    let lines: Vec<&str> = inspect_part.lines().collect();
    if let Some(sep_idx) = lines.iter().rposition(|l| {
        let t = l.trim();
        t == "---" || t == "***" || t == "___"
    }) {
        let tail = lines[sep_idx + 1..].join("\n");
        let tail_trimmed = tail.trim();
        let head_part = lines[..sep_idx].join("\n");
        let combined_head = if locked_prefix.is_empty() {
            head_part.trim().to_string()
        } else if head_part.trim().is_empty() {
            locked_prefix.trim().to_string()
        } else {
            format!("{locked_prefix}{head_part}").trim().to_string()
        };
        if !combined_head.is_empty()
            && tail_trimmed.chars().count() <= 55
            && !tail_trimmed.starts_with("方案")
            && !tail_trimmed.starts_with("步骤")
            && CS_TAIL_HINTS.iter().any(|kw| tail_trimmed.contains(kw))
        {
            return combined_head;
        }
    }

    let filtered: Vec<&str> = lines
        .into_iter()
        .filter(|l| {
            let t = l.trim();
            t != "---" && t != "***" && t != "___"
        })
        .collect();
    let cleaned_tail = filtered.join("\n");
    if locked_prefix.is_empty() {
        cleaned_tail.trim().to_string()
    } else if cleaned_tail.trim().is_empty() {
        locked_prefix.trim().to_string()
    } else {
        format!("{locked_prefix}\n{}", cleaned_tail.trim_start())
            .trim()
            .to_string()
    }
}

/// 将非代码块、非行内代码中的 AI 高频书面双破折号 `——` 自然化为中文逗号或句号（保留行首署名如 `—— 鲁迅`），
/// 既让发出消息摆脱书面焊接感，也防止破折号回写进历史记忆造成自我强化复读。
pub(super) fn strip_ai_em_dashes(input: &str) -> String {
    if !input.contains("——") {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len());
    for (idx, chunk) in input.split("```").enumerate() {
        if idx % 2 == 1 {
            out.push_str("```");
            out.push_str(chunk);
            out.push_str("```");
        } else {
            out.push_str(&strip_em_dashes_preserving_inline_code(chunk));
        }
    }
    out
}

fn strip_em_dashes_preserving_inline_code(chunk: &str) -> String {
    let mut out = String::with_capacity(chunk.len());
    let mut rest = chunk;
    while let Some(open) = rest.find('`') {
        out.push_str(&replace_prose_em_dashes(&rest[..open]));
        let after_open = &rest[open + 1..];
        if let Some(close) = after_open.find('`') {
            out.push('`');
            out.push_str(&after_open[..close]);
            out.push('`');
            rest = &after_open[close + 1..];
        } else {
            out.push('`');
            out.push_str(&replace_prose_em_dashes(after_open));
            return out;
        }
    }
    out.push_str(&replace_prose_em_dashes(rest));
    out
}

fn replace_prose_em_dashes(text: &str) -> String {
    if !text.contains("——") {
        return text.to_string();
    }
    const PIVOT_STARTS: [&str; 11] = [
        "不过", "其实", "反正", "顺便", "倒是", "所以", "当然", "好在", "结果", "合着", "但",
    ];
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(pos) = rest.find("——") {
        let before = &rest[..pos];
        let after = &rest[pos + "——".len()..];
        let before_trimmed = before.trim_end_matches(' ');
        // 行首 `—— 署名` 保留原样
        let at_line_start = before_trimmed.is_empty() || before_trimmed.ends_with('\n');
        if at_line_start {
            out.push_str(before);
            out.push_str("——");
            rest = after;
            continue;
        }
        out.push_str(before_trimmed);
        let after_trimmed = after.trim_start_matches(' ');
        let prev_is_punct = before_trimmed.chars().next_back().is_some_and(|c| {
            matches!(c, '，' | '。' | '！' | '？' | '；' | '：' | ',' | '!' | '?')
        });
        if !prev_is_punct && !after_trimmed.is_empty() && !after_trimmed.starts_with('\n') {
            if PIVOT_STARTS.iter().any(|p| after_trimmed.starts_with(p)) {
                out.push('。');
            } else {
                out.push('，');
            }
        }
        rest = after_trimmed;
    }
    out.push_str(rest);
    out
}

/// 剥离“赛博豆包”高频口癖：句首“好家伙”与群聊句尾连续干笑“哈哈/哈哈哈/哈哈哈哈”（绝不残留单个“哈”，且不误伤“娃哈哈”）
pub(super) fn strip_doubao_tics(input: &str, trigger: TriggerKind) -> String {
    if input.contains("```") {
        return input.to_string();
    }
    let mut s = input.trim().to_string();
    for prefix in ["好家伙，", "好家伙,", "好家伙！", "好家伙 ", "好家伙"] {
        if let Some(rest) = s.strip_prefix(prefix) {
            let trimmed_rest = rest.trim_start_matches(['，', ',', '！', '!', ' ']);
            if !trimmed_rest.is_empty() {
                s = trimmed_rest.to_string();
                break;
            }
        }
    }
    s = strip_trailing_period(&s);

    if trigger != TriggerKind::PrivateChat && s.chars().count() >= 7 {
        let without_punct = s.trim_end_matches(['~', '～', '！', '!', ' ']);
        let ha_count = without_punct.chars().rev().take_while(|&c| c == '哈').count();
        if ha_count >= 2 && !without_punct.ends_with("娃哈哈") {
            let trim_bytes: usize = without_punct
                .chars()
                .rev()
                .take(ha_count)
                .map(char::len_utf8)
                .sum();
            let stem = without_punct[..without_punct.len() - trim_bytes]
                .trim_end_matches(['，', ',', ' ', '。']);
            if stem.chars().count() >= 4 && !stem.ends_with('娃') {
                s = stem.to_string();
            }
        }
    }
    s
}

pub(super) fn strip_trailing_period(input: &str) -> String {
    let t = input.trim();
    if t.contains("```") || t.ends_with("。。") {
        return t.to_string();
    }
    t.strip_suffix('。').unwrap_or(t).trim_end().to_string()
}

/// 剥离代码块（```...```）与行内反引号（`...`）之外的 `**加粗**` 与 `#` 标题，同时保护数学幂 `2**10`。
pub(super) fn strip_qq_markdown_noise(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for (idx, chunk) in input.split("```").enumerate() {
        if idx % 2 == 1 {
            out.push_str("```");
            out.push_str(chunk);
            out.push_str("```");
        } else {
            let no_bold = strip_bold_preserving_inline_code(chunk);
            let mut cleaned_lines = Vec::new();
            for line in no_bold.split('\n') {
                let l_trim = line.trim_start();
                if l_trim.starts_with("#### ")
                    || l_trim.starts_with("### ")
                    || l_trim.starts_with("## ")
                    || l_trim.starts_with("# ")
                {
                    let stripped = l_trim.trim_start_matches('#').trim_start();
                    cleaned_lines.push(stripped.to_string());
                } else {
                    cleaned_lines.push(line.to_string());
                }
            }
            out.push_str(&cleaned_lines.join("\n"));
        }
    }
    out
}

fn strip_bold_preserving_inline_code(chunk: &str) -> String {
    let mut out = String::with_capacity(chunk.len());
    let mut rest = chunk;
    while let Some(open) = rest.find('`') {
        out.push_str(&strip_bold_pairs_only(&rest[..open]));
        let after_open = &rest[open + 1..];
        if let Some(close) = after_open.find('`') {
            out.push('`');
            out.push_str(&after_open[..close]);
            out.push('`');
            rest = &after_open[close + 1..];
        } else {
            out.push('`');
            out.push_str(&strip_bold_pairs_only(after_open));
            return out;
        }
    }
    out.push_str(&strip_bold_pairs_only(rest));
    out
}

/// 仅剥离成对的 `**文本**`（保护 `2**10` / `x**2` 幂运算与 `src/**/*.rs` 通配符）
fn strip_bold_pairs_only(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(open) = rest.find("**") {
        let prev_ch = rest[..open].chars().next_back();
        let after_open = &rest[open + 2..];
        let next_ch = after_open.chars().next();
        let is_exponent_op = prev_ch.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
            && next_ch.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
        let is_path_glob = prev_ch == Some('/') || next_ch == Some('/');
        if is_exponent_op || is_path_glob {
            out.push_str(&rest[..open + 2]);
            rest = after_open;
            continue;
        }
        if let Some(close) = after_open.find("**") {
            out.push_str(&rest[..open]);
            out.push_str(&after_open[..close]);
            rest = &after_open[close + 2..];
        } else {
            out.push_str(rest);
            return out;
        }
    }
    out.push_str(rest);
    out
}

pub(super) fn looks_like_bullet_essay(text: &str) -> bool {
    let mut in_code = false;
    for line in text.lines() {
        let t = line.trim_start();
        if t.matches("```").count() % 2 == 1 {
            in_code = !in_code;
            continue;
        }
        if in_code || t.starts_with("```") {
            continue;
        }
        if t.starts_with("1. ")
            || t.starts_with("1、")
            || t.starts_with("- ")
            || t.starts_with("• ")
        {
            return true;
        }
    }
    false
}

pub(super) fn strip_think_blocks(input: &str) -> String {
    let mut current = input.to_string();
    loop {
        let lower = current.to_ascii_lowercase();
        let Some(start) = lower.find("<think>") else {
            break;
        };
        if let Some(rel_end) = lower[start + 7..].find("</think>") {
            let end_idx = start + 7 + rel_end + 8;
            current.replace_range(start..end_idx, "");
        } else {
            current.truncate(start);
            break;
        }
    }
    let lower_after = current.to_ascii_lowercase();
    if let Some(last_close) = lower_after.rfind("</think>") {
        current = current[last_close + 8..].to_string();
    }
    strip_leaked_meta_drafts(&current)
}

fn strip_leaked_meta_drafts(input: &str) -> String {
    let trimmed = input.trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case(NO_REPLY_TOKEN)
        || trimmed.eq_ignore_ascii_case(WAIT_TOKEN)
        || trimmed.contains("```")
    {
        return input.to_string();
    }

    let lower = trimmed.to_ascii_lowercase();
    const FINAL_MARKERS: [&str; 8] = [
        "final response:",
        "final response：",
        "final answer:",
        "final answer：",
        "final reply:",
        "final reply：",
        "final:",
        "final：",
    ];
    let mut best_marker: Option<(usize, usize)> = None;
    for marker in FINAL_MARKERS {
        if let Some(pos) = lower.rfind(marker) {
            let valid_boundary = pos == 0
                || !trimmed[..pos]
                    .chars()
                    .next_back()
                    .map(|c| c.is_ascii_alphanumeric())
                    .unwrap_or(false);
            if valid_boundary && best_marker.map(|(p, _)| pos > p).unwrap_or(true) {
                best_marker = Some((pos, marker.len()));
            }
        }
    }
    if let Some((pos, mlen)) = best_marker {
        let prefix = trimmed[..pos].trim();
        let prefix_lower = prefix.to_ascii_lowercase();
        const META_CUES: [&str; 12] = [
            "wait,",
            "wait ",
            "actually,",
            "let me ",
            "no angle brackets",
            "draft:",
            "rephrase",
            "hold on",
            "better:",
            "oops",
            "thinking",
            "should i",
        ];
        let looks_like_meta_prefix = (!prefix.is_empty()
            && META_CUES.iter().any(|cue| prefix_lower.contains(cue)))
            || (prefix.starts_with('<') && prefix.contains('>'));
        if looks_like_meta_prefix {
            let candidate = strip_matching_outer_quotes(trimmed[pos + mlen..].trim());
            if !candidate.is_empty() {
                return candidate.to_string();
            }
        }
    }

    if lower.starts_with("wait, no ")
        || lower.starts_with("wait, let me ")
        || lower.starts_with("let me rephrase")
        || lower.starts_with("draft:")
        || lower.contains("\nwait, ")
        || lower.contains("\nwait —")
        || lower.contains("\nlet me rephrase")
        || lower.contains("\nactually, let me")
    {
        return String::new();
    }

    if trimmed.starts_with('<') && trimmed.ends_with('>') && trimmed.len() > 2 {
        let inner = trimmed[1..trimmed.len() - 1].trim();
        let inner_lower = inner.to_ascii_lowercase();
        let has_cjk = inner.chars().any(|c| ('\u{4E00}'..='\u{9FFF}').contains(&c));
        if has_cjk
            && inner.chars().count() >= 8
            && !inner.contains('<')
            && !inner.contains('>')
            && !inner_lower.starts_with("http")
            && !inner.starts_with('@')
        {
            return inner.to_string();
        }
    }

    input.to_string()
}

fn strip_matching_outer_quotes(s: &str) -> &str {
    let t = s.trim();
    const PAIRS: [(char, char); 4] = [('"', '"'), ('“', '”'), ('\'', '\''), ('「', '」')];
    for (open, close) in PAIRS {
        if let Some(rest) = t.strip_prefix(open) {
            if let Some(inner) = rest.strip_suffix(close) {
                if !inner.trim().is_empty() {
                    return inner.trim();
                }
            }
        }
    }
    t
}
