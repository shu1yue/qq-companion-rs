mod sanitize;
mod voice;

pub use voice::{
    extract_spoken_tts_text, extract_voice_directive, strip_qwen_audio_vocal_tags,
    strip_tts_expression_tags, strip_tts_non_qwen_tags, VoiceDirective,
};

use crate::models::{FormattedReply, TriggerKind};
use crate::util::truncate_chars;
use sanitize::{
    collapse_spaces_preserving_code, looks_like_bullet_essay, strip_ai_em_dashes,
    strip_internal_placeholders, strip_markdown_hr_and_assistant_tail, strip_qq_markdown_noise,
    strip_think_blocks, strip_trailing_period,
};

pub const NO_REPLY_TOKEN: &str = "<NO_REPLY>";
const WAIT_TOKEN: &str = "<WAIT>";

/// 清洗模型原始输出并执行反“八股 / 协议泄漏”硬性约束，同时 100% 保护代码块缩进与围栏完整性。
pub fn sanitize_and_format_reply(
    raw: &str,
    trigger: TriggerKind,
    max_segments: usize,
    max_segment_chars: usize,
    group_random_max_chars: usize,
    banned_cliches: &[String],
) -> FormattedReply {
    let without_think = strip_think_blocks(raw);
    let trimmed = without_think.trim();

    if trimmed.is_empty() {
        return FormattedReply::EmptyAnomaly;
    }

    let lower_trimmed = trimmed.to_ascii_lowercase();
    if trimmed.eq_ignore_ascii_case(NO_REPLY_TOKEN)
        || trimmed.eq_ignore_ascii_case(WAIT_TOKEN)
        || trimmed.eq_ignore_ascii_case("[WAIT]")
        || trimmed.eq_ignore_ascii_case("WAIT")
    {
        return FormattedReply::Silent;
    }

    if lower_trimmed.contains("<no_reply>")
        || lower_trimmed.contains("<wait>")
        || lower_trimmed.contains("<tool_calls>")
        || lower_trimmed.contains("<invoke ")
    {
        return FormattedReply::MixedMarkerAnomaly;
    }

    let no_placeholders = strip_internal_placeholders(trimmed);
    let cleaned = strip_qq_markdown_noise(no_placeholders.trim());
    let no_cs_tail = strip_markdown_hr_and_assistant_tail(cleaned.trim());
    let no_em_dash = strip_ai_em_dashes(no_cs_tail.trim());
    let final_clean = collapse_spaces_preserving_code(no_em_dash.trim());
    let cleaned_trimmed = final_clean.trim();
    if cleaned_trimmed.is_empty() {
        return FormattedReply::Silent;
    }

    if matches!(trigger, TriggerKind::GroupRandom | TriggerKind::GroupFollowUp)
        && matches!(
            cleaned_trimmed,
            "哈哈" | "哈哈哈" | "确实" | "好家伙" | "笑死"
        )
    {
        return FormattedReply::Silent;
    }

    if matches!(trigger, TriggerKind::GroupRandom | TriggerKind::GroupFollowUp) {
        let max_chars = if group_random_max_chars == 0 {
            0
        } else if trigger == TriggerKind::GroupRandom {
            group_random_max_chars
        } else {
            group_random_max_chars.saturating_add(160)
        };
        if max_chars > 0 && cleaned_trimmed.chars().count() > max_chars {
            return FormattedReply::ClicheOrEssayVetoed("random_reply_too_long_essay");
        }
        if trigger == TriggerKind::GroupRandom && looks_like_bullet_essay(cleaned_trimmed) {
            return FormattedReply::ClicheOrEssayVetoed("random_reply_bullet_list");
        }
        if trigger == TriggerKind::GroupRandom
            && banned_cliches
                .iter()
                .any(|c| !c.is_empty() && cleaned_trimmed.contains(c.as_str()))
        {
            return FormattedReply::ClicheOrEssayVetoed("banned_fish_cliche_detected");
        }
    }

    let effective_max_segments = if trigger == TriggerKind::GroupRandom {
        1
    } else {
        max_segments.max(1)
    };

    let segments: Vec<String> = split_into_segments(
        cleaned_trimmed,
        effective_max_segments,
        max_segment_chars.max(20),
    )
    .into_iter()
    .map(|seg| strip_trailing_period(&seg))
    .filter(|seg| !seg.is_empty())
    .collect();

    if segments.is_empty() {
        FormattedReply::EmptyAnomaly
    } else {
        FormattedReply::Reply(segments)
    }
}

/// 代码围栏感知分段器：优先在自然句读/段落处拆分，绝不输出未闭合的 ```` ``` ```` 代码围栏。
fn split_into_segments(text: &str, max_segments: usize, max_chars: usize) -> Vec<String> {
    let total_chars = text.chars().count();
    if total_chars <= max_chars || max_segments == 1 {
        let mut single = truncate_chars(text, max_chars * max_segments);
        close_unbalanced_code_fence(&mut single);
        return vec![single];
    }

    let mut result = Vec::with_capacity(max_segments);
    let mut remaining = text.trim().to_string();

    while !remaining.is_empty() && result.len() < max_segments {
        let rem_chars = remaining.chars().count();
        if rem_chars <= max_chars {
            let mut tail = remaining;
            close_unbalanced_code_fence(&mut tail);
            result.push(tail);
            break;
        }

        if result.len() + 1 == max_segments {
            let mut last = truncate_chars(&remaining, max_chars.saturating_sub(1));
            if remaining.chars().count() > max_chars {
                last.push('…');
            }
            close_unbalanced_code_fence(&mut last);
            result.push(last);
            break;
        }

        let split_byte_idx = find_natural_split(&remaining, max_chars);
        let first_part = remaining[..split_byte_idx].trim();
        let rest_part = remaining[split_byte_idx..].trim_start();
        if !first_part.is_empty() {
            if first_part.matches("```").count() % 2 == 1 {
                let header = last_fence_header(first_part);
                let mut closed = first_part.to_string();
                closed.push_str("\n```");
                result.push(closed);
                // 若后半段恰好以独立闭合围栏 ``` 开头，直接消费掉它，避免构造出空围栏幽灵气泡
                let rest_after_close = if let Some(after_fence) = rest_part.strip_prefix("```") {
                    if let Some((first_line, tail)) = after_fence.split_once('\n') {
                        if first_line.trim().is_empty() {
                            Some(tail.trim_start())
                        } else {
                            None
                        }
                    } else if after_fence.trim().is_empty() {
                        Some("")
                    } else {
                        None
                    }
                } else {
                    None
                };
                remaining = if let Some(after_close) = rest_after_close {
                    after_close.to_string()
                } else if rest_part.is_empty() {
                    String::new()
                } else {
                    format!("{header}\n{rest_part}")
                };
            } else {
                result.push(first_part.to_string());
                remaining = rest_part.to_string();
            }
        } else {
            remaining = rest_part.to_string();
        }
    }

    result
}

fn close_unbalanced_code_fence(s: &mut String) {
    if s.matches("```").count() % 2 == 1 {
        if !s.ends_with('\n') {
            s.push('\n');
        }
        s.push_str("```");
    }
}

fn last_fence_header(s: &str) -> String {
    if let Some(pos) = s.rfind("```") {
        let after = &s[pos..];
        // 仅当围栏后存在换行且首行是简洁语言标识（如 ```rust / ```python）时才复用；
        // 避免单行超长围栏把整行代码误当语言头无限复读或丢尾。
        if let Some((first_line, _)) = after.split_once('\n') {
            let header = first_line.trim_end();
            if header.starts_with("```")
                && header.chars().count() <= 24
                && !header.contains(' ')
            {
                return header.to_string();
            }
        }
    }
    "```".to_string()
}

fn find_natural_split(s: &str, max_chars: usize) -> usize {
    let mut char_indices: Vec<(usize, char)> = s.char_indices().take(max_chars + 1).collect();
    if char_indices.len() <= max_chars {
        return s.len();
    }
    let Some((hard_limit_byte, _)) = char_indices.pop() else {
        return s.len();
    };
    let window = &s[..hard_limit_byte];

    let min_search_char = max_chars / 3;
    let min_byte = char_indices
        .get(min_search_char)
        .map(|(b, _)| *b)
        .unwrap_or(0);
    let search_slice = &window[min_byte..];

    // 若硬截断位置落在了未闭合的 ``` 代码围栏内部，优先退回到该围栏开始之前切分；
    // 若围栏本身从位置 0 开始（超大单代码块），退而优先按换行切分并由上层自动闭合/续开围栏。
    let fence_count = window.matches("```").count();
    if fence_count % 2 == 1 {
        if let Some(open_pos) = window.rfind("```") {
            if open_pos > 0 {
                return open_pos;
            }
            if let Some(rel) = search_slice.rfind('\n') {
                return min_byte + rel + 1;
            }
        }
    }

    for pat in ["\n\n", "\n", "。", "！", "？", "!", "?", "；", ";"] {
        if let Some(rel) = search_slice.rfind(pat) {
            let candidate = min_byte + rel + pat.len();
            if s[..candidate].matches("```").count().is_multiple_of(2) {
                return candidate;
            }
        }
    }

    // 防止硬切分恰好把 ``` 三个反引号从中间撕成两半
    if window.ends_with('`') && s[hard_limit_byte..].starts_with('`') {
        let back_pos = window.trim_end_matches('`').len();
        if back_pos > 0 {
            return back_pos;
        }
    }

    hard_limit_byte
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_python_indentation_in_code_blocks() {
        let raw = "看下这段改法：\n```python\ndef foo():\n    if True:\n        return 42\n```\n记着加锁";
        let vd = extract_voice_directive(raw);
        let cleaned = strip_tts_expression_tags(&vd.cleaned_text);
        let res = sanitize_and_format_reply(&cleaned, TriggerKind::GroupMention, 3, 600, 0, &[]);
        match res {
            FormattedReply::Reply(segs) => {
                let joined = segs.join("\n");
                assert!(joined.contains("    if True:\n        return 42"), "got: {joined}");
            }
            other => panic!("expected Reply, got {other:?}"),
        }
    }

    #[test]
    fn strips_leaked_prefix_and_mentions_even_when_code_block_present() {
        let raw = "[消息]: <@100001> [CQ:at,qq=123456] 代码在这里\n```rust\nlet x = 2**10;\n```";
        let res = sanitize_and_format_reply(raw, TriggerKind::GroupMention, 2, 600, 0, &[]);
        match res {
            FormattedReply::Reply(segs) => {
                let text = segs.join("\n");
                assert!(!text.contains("[消息]:"));
                assert!(!text.contains("<@100001>"));
                assert!(!text.contains("[CQ:at"));
                assert!(text.contains("let x = 2**10;"));
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn preserves_inline_backticks_and_natural_laughter() {
        let raw = "好家伙，传 `**kwargs` 和 2**10 都没事，笑死我了哈哈哈哈。";
        let res = sanitize_and_format_reply(raw, TriggerKind::GroupMention, 2, 600, 0, &[]);
        match res {
            FormattedReply::Reply(segs) => {
                assert!(segs[0].contains("`**kwargs`"));
                assert!(segs[0].contains("2**10"));
                assert!(segs[0].starts_with("好家伙"), "不再硬剪自然开头词: {}", segs[0]);
                assert!(segs[0].ends_with("哈哈哈哈"), "不再硬剪自然笑声但仍剥离句末句号: {}", segs[0]);
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn tts_text_strips_leading_stage_direction_and_handles_english_period() {
        let segs = vec![
            "（轻笑）\nGood night.\nSee you tomorrow.\n翻译：晚安，明天见。".to_string(),
        ];
        let spoken = extract_spoken_tts_text(&segs);
        assert_eq!(spoken, "Good night. See you tomorrow.");
    }

    #[test]
    fn v461_think_voice_guard_tts_meta_and_fence_closure() {
        // 1) <think> 内的 [VOICE] 绝不误触发语音
        let vd = extract_voice_directive("<think>纠结一下要不要用 [VOICE:温柔]</think>还是打字吧");
        assert!(!vd.wants_voice);
        assert_eq!(vd.cleaned_text, "还是打字吧");

        // 2) 行尾译文先剥离保留台词、普通句中“注：”不误杀、多组括号不误杀
        let spoken = extract_spoken_tts_text(&[
            "Good night! （翻译：晚安！）\n重点关注：明天降价\n（轻笑）这题很简单（真的）".to_string(),
        ]);
        assert!(spoken.contains("Good night!"), "got: {spoken}");
        assert!(!spoken.contains("晚安"), "got: {spoken}");
        assert!(spoken.contains("重点关注：明天降价"), "got: {spoken}");
        assert!(spoken.contains("这题很简单"), "got: {spoken}");

        // 3) 小写 <no_reply> 与孤立反引号不伪造尾反引号
        assert!(matches!(
            sanitize_and_format_reply("<no_reply>", TriggerKind::GroupRandom, 2, 300, 0, &[]),
            FormattedReply::Silent
        ));
        assert!(matches!(
            sanitize_and_format_reply("嗯嗯 <no_reply>", TriggerKind::GroupRandom, 2, 300, 0, &[]),
            FormattedReply::MixedMarkerAnomaly
        ));
        match sanitize_and_format_reply(
            "这里有个 ` 孤立反引号和 **加粗**",
            TriggerKind::GroupMention,
            2,
            300,
            0,
            &[],
        ) {
            FormattedReply::Reply(segs) => {
                assert_eq!(segs[0], "这里有个 ` 孤立反引号和 加粗");
            }
            other => panic!("unexpected {other:?}"),
        }

        // 4) 超大单代码块跨段拆分时每段围栏均保持闭合且续段重开语言头
        let big_code = format!(
            "```python\n{}\n```",
            (0..20).map(|i| format!("print('line_{i:02}_abcdefg')")).collect::<Vec<_>>().join("\n")
        );
        let segs = split_into_segments(&big_code, 3, 180);
        assert!(segs.len() >= 2, "expected split, got: {segs:?}");
        for seg in &segs {
            assert_eq!(
                seg.matches("```").count() % 2,
                0,
                "segment has unbalanced code fence: {seg}"
            );
        }
        assert!(segs[1].starts_with("```python\n"), "seg1={}", segs[1]);
    }

    #[test]
    fn v462_single_line_fence_followup_bullets_mention_filler_and_sanitize_guards() {
        // 1) 单行超大围栏（无换行）拆分时绝不把代码正文当语言头复读或丢尾
        let single_line = format!("```{}{}", "a".repeat(160), "TAIL_OK");
        let segs = split_into_segments(&single_line, 3, 90);
        assert!(segs.len() >= 2, "got {segs:?}");
        for seg in &segs {
            assert_eq!(seg.matches("```").count() % 2, 0, "unbalanced: {seg}");
        }
        assert!(
            segs.join("\n").contains("TAIL_OK"),
            "single-line fence tail must not be lost: {segs:?}"
        );
        assert!(
            !segs[1].starts_with("```aaaa"),
            "code body must not become fence header: {}",
            segs[1]
        );

        // 2) GroupMention 显式点名回复“确实”不再被吞，GroupFollowUp 允许列表与多段输出
        assert!(matches!(
            sanitize_and_format_reply("确实", TriggerKind::GroupMention, 2, 300, 0, &[]),
            FormattedReply::Reply(ref segs) if segs[0] == "确实"
        ));
        assert!(matches!(
            sanitize_and_format_reply(
                "给你列两条：\n1. 先加锁\n2. 再回滚",
                TriggerKind::GroupFollowUp,
                2,
                300,
                0,
                &[]
            ),
            FormattedReply::Reply(_)
        ));
        // 代码块内部的 `- ` 列表不得触发 GroupRandom 八股误杀
        assert!(matches!(
            sanitize_and_format_reply(
                "```yaml\n- item1\n- item2\n```",
                TriggerKind::GroupRandom,
                1,
                300,
                0,
                &[]
            ),
            FormattedReply::Reply(_)
        ));

        // 3) 保护娃哈哈、数学幂 x**2、路径 glob src/**/*.rs、长方案二不误斩、代码块后客服尾照斩
        match sanitize_and_format_reply(
            "这瓶饮料叫娃哈哈！顺便 x**2 + y**2 和 src/**/*.rs 别乱删，**强调词**去掉",
            TriggerKind::GroupMention,
            2,
            300,
            0,
            &[],
        ) {
            FormattedReply::Reply(segs) => {
                assert!(segs[0].contains("娃哈哈"), "got {}", segs[0]);
                assert!(segs[0].contains("x**2 + y**2"), "got {}", segs[0]);
                assert!(segs[0].contains("src/**/*.rs"), "got {}", segs[0]);
                assert!(segs[0].contains("强调词") && !segs[0].contains("**强调词**"));
            }
            other => panic!("unexpected {other:?}"),
        }
        match sanitize_and_format_reply(
            "```rust\nfn ok() {}\n```\n---\n需要我帮你进一步优化吗？",
            TriggerKind::GroupMention,
            2,
            400,
            0,
            &[],
        ) {
            FormattedReply::Reply(segs) => {
                assert!(!segs.join("\n").contains("需要我帮你"), "got {segs:?}");
                assert!(segs.join("\n").contains("fn ok()"));
            }
            other => panic!("unexpected {other:?}"),
        }
        let long_plan = "方案一：直接重启\n---\n方案二：如果你需要零停机迁移，请先做只读镜像校验、再灰度切流量、接着核对 WAL 日志水位并保留回滚快照，确认全部监控指标平稳后再摘除旧节点并清理临时目录";
        match sanitize_and_format_reply(long_plan, TriggerKind::GroupMention, 2, 500, 0, &[]) {
            FormattedReply::Reply(segs) => {
                assert!(
                    segs.join("\n").contains("方案二"),
                    "over-80-char real section must not be stripped: {segs:?}"
                );
            }
            other => panic!("unexpected {other:?}"),
        }

        // 4) 书面双破折号 —— 物理自然化清洗（保护代码块、行内代码与行首署名）
        match sanitize_and_format_reply(
            "喝那锅汤呗——不过话说回来，阿明你这哪是磕CP——你是甲方下需求。\n`let s = \"——\";`\n```rust\nlet x = \"——\";\n```\n—— 鲁迅",
            TriggerKind::GroupMention,
            2,
            500,
            0,
            &[],
        ) {
            FormattedReply::Reply(segs) => {
                let joined = segs.join("\n");
                assert!(joined.contains("喝那锅汤呗。不过话说回来"), "got: {joined}");
                assert!(joined.contains("阿明你这哪是磕CP，你是甲方下需求"), "got: {joined}");
                assert!(joined.contains("`let s = \"——\";`"), "inline code preserved: {joined}");
                assert!(joined.contains("let x = \"——\";"), "code block preserved: {joined}");
                assert!(joined.contains("—— 鲁迅"), "line-start attribution preserved: {joined}");
            }
            other => panic!("unexpected {other:?}"),
        }
    }
}
