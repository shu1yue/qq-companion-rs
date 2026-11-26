use super::html_table::{
    extract_style_bg_color_tag, extract_tr_semantic_tags, parse_colspan_attr, HtmlTableState,
};

/// 将原始 HTML 清洗为保留段落与精确列对齐表格（`列名=值`）的纯文本：
/// - 彻底修复未闭合 `<` 导致的死循环 DoS 漏洞（无闭合 `>` 时直接按纯文本吐出并推进至末尾）；
/// - 兼容 `</script >` / `</style >` 等含空白的闭合标签。
pub(super) fn extract_readable_html_text(raw: &str) -> String {
    let raw_lower = raw.to_ascii_lowercase();
    let mut out = String::with_capacity(raw.len().min(64 * 1024));
    let bytes = raw.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut skip_tag_name: Option<&'static str> = None;
    let mut table_stack: Vec<HtmlTableState> = Vec::new();
    let mut last_emitted_bg_color: Option<&'static str> = None;

    while i < len {
        if let Some(end_name) = skip_tag_name {
            if let Some(after_end) = find_closing_tag_end(&raw_lower[i..], end_name) {
                i += after_end;
                skip_tag_name = None;
                continue;
            } else {
                break;
            }
        }

        if bytes[i] == b'<' {
            if raw[i..].starts_with("<!--") {
                if let Some(rel) = raw[i + 4..].find("-->") {
                    i += 4 + rel + 3;
                    continue;
                } else {
                    break;
                }
            }
            if let Some(rel_end) = raw[i + 1..].find('>') {
                let tag_inner = raw[i + 1..i + 1 + rel_end].trim();
                skip_tag_name = handle_html_tag(
                    tag_inner,
                    &mut table_stack,
                    &mut last_emitted_bg_color,
                    &mut out,
                );
                i += 1 + rel_end + 1;
                continue;
            } else {
                // 关键 P0 修复：末尾/截断处遇到无闭合 `>` 的 `<`，将其余纯文本吐出并立即终止，绝不死循环！
                let tail = decode_html_entities(&raw[i..]);
                append_text(&mut table_stack, &mut out, &tail);
                break;
            }
        }

        let next_lt = raw[i..].find('<').map(|rel| i + rel).unwrap_or(len);
        debug_assert!(next_lt > i);
        let chunk = decode_html_entities(&raw[i..next_lt]);
        append_text(&mut table_stack, &mut out, &chunk);
        i = next_lt.max(i + 1);
    }

    while let Some(mut tbl) = table_stack.pop() {
        tbl.finish_row(&mut out);
    }

    collapse_blank_lines(&out)
}

fn append_text(table_stack: &mut [HtmlTableState], out: &mut String, text: &str) {
    if let Some(tbl) = table_stack.last_mut().filter(|t| t.in_cell) {
        tbl.cell_buf.push_str(text);
    } else {
        out.push_str(text);
    }
}

fn handle_html_tag(
    tag_inner: &str,
    table_stack: &mut Vec<HtmlTableState>,
    last_emitted_bg_color: &mut Option<&'static str>,
    out: &mut String,
) -> Option<&'static str> {
    let tag_name = tag_inner
        .trim_start_matches('/')
        .split(|c: char| c.is_whitespace() || c == '/')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    let is_closing = tag_inner.starts_with('/');
    let is_self_closing = tag_inner.ends_with('/');

    let skip = if !is_closing && !is_self_closing {
        match tag_name.as_str() {
            "script" => Some("script"),
            "style" => Some("style"),
            "noscript" => Some("noscript"),
            "svg" => Some("svg"),
            "nav" => Some("nav"),
            "footer" => Some("footer"),
            _ => None,
        }
    } else {
        None
    };

    match tag_name.as_str() {
        "table" if !is_closing && !is_self_closing => {
            table_stack.push(HtmlTableState::new());
        }
        "table" if is_closing => {
            if let Some(mut tbl) = table_stack.pop() {
                if let Some(parent) = table_stack.last_mut().filter(|t| t.in_cell) {
                    tbl.finish_row(&mut parent.cell_buf);
                } else {
                    tbl.finish_row(out);
                }
            }
        }
        "tr" if !is_closing => {
            finish_top_table_row(table_stack, out);
            if let Some(tbl) = table_stack.last_mut() {
                tbl.in_row = true;
                tbl.row_tags = extract_tr_semantic_tags(tag_inner);
            }
        }
        "tr" if is_closing => {
            finish_top_table_row(table_stack, out);
        }
        "td" | "th" if !is_closing => {
            if let Some(tbl) = table_stack.last_mut() {
                tbl.finish_cell();
                tbl.in_row = true;
                if tag_name == "th" {
                    tbl.row_has_th = true;
                    if let Some(color_name) = extract_style_bg_color_tag(tag_inner) {
                        if *last_emitted_bg_color != Some(color_name) {
                            *last_emitted_bg_color = Some(color_name);
                            if !tbl.row_tags.iter().any(|t| t == color_name) {
                                tbl.row_tags.push(format!("底色:{color_name}"));
                            }
                        }
                    }
                } else {
                    tbl.row_has_td = true;
                }
                tbl.in_cell = true;
                tbl.cell_colspan = parse_colspan_attr(tag_inner);
            }
        }
        "td" | "th" if is_closing => {
            if let Some(tbl) = table_stack.last_mut() {
                tbl.finish_cell();
            }
        }
        "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
            if !is_closing {
                *last_emitted_bg_color = None;
            }
            emit_block_break(table_stack, out);
        }
        "br" | "p" | "div" | "li" | "header" | "section" | "article" | "blockquote" | "pre" => {
            if tag_name == "div"
                && !is_closing
                && tag_inner.to_ascii_lowercase().contains("tabpanel")
            {
                *last_emitted_bg_color = None;
            }
            emit_block_break(table_stack, out);
        }
        _ => {}
    }

    skip
}

fn finish_top_table_row(table_stack: &mut [HtmlTableState], out: &mut String) {
    let len = table_stack.len();
    if len >= 2 {
        let (parents, current) = table_stack.split_at_mut(len - 1);
        let parent = &mut parents[len - 2];
        if parent.in_cell {
            current[0].finish_row(&mut parent.cell_buf);
            return;
        }
    }
    if let Some(tbl) = table_stack.last_mut() {
        tbl.finish_row(out);
    }
}

fn emit_block_break(table_stack: &mut [HtmlTableState], out: &mut String) {
    if let Some(tbl) = table_stack.last_mut().filter(|t| t.in_cell) {
        if !tbl.cell_buf.ends_with(' ') && !tbl.cell_buf.is_empty() {
            tbl.cell_buf.push(' ');
        }
    } else if !out.ends_with('\n') {
        out.push('\n');
    }
}

/// 在已预降为 ASCII 小写的切片中匹配允许末尾含空白的闭合标签，如 `</script>` 或 `</SCRIPT >`，保持整体 O(N) 复杂度。
fn find_closing_tag_end(lower_slice: &str, tag_name: &str) -> Option<usize> {
    let needle = format!("</{tag_name}");
    let mut pos = 0usize;
    while let Some(rel) = lower_slice[pos..].find(&needle) {
        let start = pos + rel;
        let after = start + needle.len();
        let rest = &lower_slice[after..];
        let trimmed = rest.trim_start();
        if trimmed.starts_with('>') {
            let ws_len = rest.len() - trimmed.len();
            return Some(after + ws_len + 1);
        }
        pos = after;
    }
    None
}

pub(super) fn decode_html_entities(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp + 1..];
        if let Some(semi) = after.find(';').filter(|&i| i <= 10) {
            let ent = &after[..semi];
            let decoded = match ent {
                "amp" => Some("&".to_string()),
                "lt" => Some("<".to_string()),
                "gt" => Some(">".to_string()),
                "quot" => Some("\"".to_string()),
                "apos" | "#39" => Some("'".to_string()),
                "nbsp" => Some(" ".to_string()),
                "mdash" => Some("—".to_string()),
                "ndash" => Some("–".to_string()),
                "hellip" => Some("…".to_string()),
                _ if ent.starts_with("#x") || ent.starts_with("#X") => {
                    u32::from_str_radix(&ent[2..], 16)
                        .ok()
                        .and_then(char::from_u32)
                        .map(|c| c.to_string())
                }
                _ if ent.starts_with('#') => ent[1..]
                    .parse::<u32>()
                    .ok()
                    .and_then(char::from_u32)
                    .map(|c| c.to_string()),
                _ => None,
            };
            if let Some(ch) = decoded {
                out.push_str(&ch);
                rest = &after[semi + 1..];
                continue;
            }
        }
        out.push('&');
        rest = after;
    }
    out.push_str(rest);
    out
}

pub(super) fn collapse_blank_lines(input: &str) -> String {
    let mut lines: Vec<String> = Vec::new();
    for raw_line in input.replace('\r', "").lines() {
        let mut cleaned = String::with_capacity(raw_line.len());
        let mut prev_ws = false;
        for ch in raw_line.chars() {
            if ch.is_whitespace() {
                if !prev_ws {
                    cleaned.push(' ');
                    prev_ws = true;
                }
            } else {
                cleaned.push(ch);
                prev_ws = false;
            }
        }
        let trimmed = cleaned.trim().trim_matches('|').trim();
        if !trimmed.is_empty() {
            lines.push(trimmed.to_string());
        }
    }
    lines.join("\n")
}

/// 按 `max_chars` 上限围绕最多 8 个焦点词公平轮询截取核心窗口，兼顾中文长词兜底与零饿死。
pub(super) fn slice_with_focus(text: &str, focus: Option<&str>, max_chars: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    let total = chars.len();
    if total <= max_chars {
        return text.to_string();
    }

    let terms: Vec<Vec<char>> = focus
        .unwrap_or("")
        .split(|c: char| {
            c.is_whitespace()
                || matches!(c, ',' | '，' | '、' | ';' | '；' | '/' | '|' | '+' | ':' | '：')
        })
        .map(str::trim)
        .filter(|s| s.chars().count() >= 2)
        .take(8)
        .map(|s| s.chars().map(|c| c.to_ascii_lowercase()).collect())
        .collect();

    if terms.is_empty() {
        let mut head: String = chars[..max_chars].iter().collect();
        head.push_str(
            "\n[网页较长，已按上限截取前部分；如需定位具体条目或数值，可带 focus 关键词再次调用 read_webpage]",
        );
        return head;
    }

    let lower_chars: Vec<char> = chars.iter().map(|c| c.to_ascii_lowercase()).collect();
    let intro_len = (max_chars / 5).min(800);
    let half_window = (max_chars / 5).clamp(300, 750);

    let mut per_term_hits: Vec<Vec<(usize, usize)>> = Vec::new();
    for term in &terms {
        let mut hits = find_term_hit_ranges(&lower_chars, term, intro_len, half_window, 4);
        // 中文复合长词（>=5 字）整词未命中时，回退 2~3 字片段（防整句 focus 全盘漏抓）
        if hits.is_empty() && term.len() >= 5 && term.iter().any(|c| !c.is_ascii()) {
            let chunk_size = if term.len() >= 6 { 3 } else { 2 };
            let mut sub_start = 0usize;
            while sub_start + chunk_size <= term.len() && hits.len() < 3 {
                let sub = &term[sub_start..sub_start + chunk_size];
                hits.extend(find_term_hit_ranges(
                    &lower_chars,
                    sub,
                    intro_len,
                    half_window,
                    2,
                ));
                sub_start += chunk_size;
            }
        }
        if !hits.is_empty() {
            per_term_hits.push(hits);
        }
    }

    if per_term_hits.is_empty() {
        let mut head: String = chars[..max_chars].iter().collect();
        head.push_str("\n[未在正文中直接匹配到 focus 词，已按上限返回前部分内容]");
        return head;
    }

    // 轮询公平分配预算：首轮先给每个命中的 focus 词分配严格不超总预算的窗口，
    // 后续轮次仅在严格不溢出 max_chars 时补充，彻底杜绝靠前词条把靠后词条挤出截断线。
    let mut ranges: Vec<(usize, usize)> = vec![(0, intro_len)];
    let mut est_used = intro_len;
    let sep_reserve = per_term_hits.len().saturating_mul(5);
    let first_pass_budget =
        (max_chars.saturating_sub(intro_len + sep_reserve) / per_term_hits.len().max(1)).max(120);

    for pass in 0..4 {
        for term_hits in &per_term_hits {
            let Some(&(s, e)) = term_hits.get(pass) else {
                continue;
            };
            let (adj_s, adj_e) = if pass == 0 && e.saturating_sub(s) > first_pass_budget {
                let center = s + (e - s) / 3;
                let ns = center.saturating_sub(first_pass_budget / 3);
                let ne = (ns + first_pass_budget).min(total);
                (ns, ne)
            } else {
                (s, e)
            };
            let span = adj_e.saturating_sub(adj_s).saturating_add(5);
            if pass > 0 && est_used.saturating_add(span) > max_chars {
                continue;
            }
            ranges.push((adj_s, adj_e));
            est_used = est_used.saturating_add(span);
        }
    }

    ranges.sort_by_key(|r| r.0);
    let mut merged: Vec<(usize, usize)> = Vec::new();
    for (s, e) in ranges {
        if let Some(last) = merged.last_mut() {
            if s <= last.1 + 40 {
                last.1 = last.1.max(e);
                continue;
            }
        }
        merged.push((s, e));
    }

    let mut out = String::new();
    let mut used = 0usize;
    for (idx, (s, e)) in merged.into_iter().enumerate() {
        if used >= max_chars {
            break;
        }
        if idx > 0 {
            out.push_str("\n...\n");
            used += 5;
        }
        let budget = max_chars.saturating_sub(used);
        if budget == 0 {
            break;
        }
        let take_end = e.min(s + budget);
        out.extend(chars[s..take_end].iter());
        used += take_end - s;
    }
    if used >= max_chars {
        out.push_str("\n[已按 WEB_FETCH_MAX_CHARS 上限围绕焦点词截取]");
    }
    out
}

fn find_term_hit_ranges(
    lower_chars: &[char],
    term: &[char],
    intro_len: usize,
    half_window: usize,
    max_hits: usize,
) -> Vec<(usize, usize)> {
    let total = lower_chars.len();
    if term.is_empty() || term.len() > total {
        return Vec::new();
    }
    let mut hits = Vec::new();
    let mut pos = intro_len.saturating_sub(term.len());
    while pos + term.len() <= total && hits.len() < max_hits {
        if lower_chars[pos..pos + term.len()] == term[..] {
            let start = pos.saturating_sub(half_window / 2);
            let end = (pos + term.len() + half_window).min(total);
            hits.push((start, end));
            pos = end;
        } else {
            pos += 1;
        }
    }
    hits
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unclosed_angle_bracket_never_loops_forever() {
        let truncated = "<p>正常正文</p><div class=\"cut_off_at_1_5mb";
        let out = extract_readable_html_text(truncated);
        assert!(out.contains("正常正文"));
        assert!(out.contains("<div class=\"cut_off_at_1_5mb"));

        let plain = "价格 a < b 且没有闭合尖括号";
        let out2 = extract_readable_html_text(plain);
        assert_eq!(out2, plain);
    }

    #[test]
    fn skips_script_with_spaces_in_closing_tag() {
        let html = "<p>前面</p><script>var x = 1;</script ><p>后面</p>";
        let out = extract_readable_html_text(html);
        assert!(out.contains("前面"));
        assert!(out.contains("后面"));
        assert!(!out.contains("var x = 1"));
    }

    #[test]
    fn handles_many_svg_blocks_in_linear_time() {
        let mut html = String::from("<p>开始</p>");
        for _ in 0..500 {
            html.push_str("<SVG><path d=\"M0 0\"/></SVG >");
        }
        html.push_str("<p>结束</p>");
        let out = extract_readable_html_text(&html);
        assert!(out.contains("开始"));
        assert!(out.contains("结束"));
        assert!(!out.contains("M0 0"));
    }

    #[test]
    fn v462_preserves_article_header_row_headers_nested_tables_and_fair_focus() {
        // 1) HTML5 <article><header><h1>标题</h1><time>日期</time></header> 必须保留
        let article = "<article><header><h1>英伟达最新公告</h1><time>2026-11-24</time></header><p>正文内容</p></article>";
        let txt = extract_readable_html_text(article);
        assert!(txt.contains("英伟达最新公告") && txt.contains("2026-11-24"), "got: {txt}");

        // 2) 行首 th + 数据 td 绝不能误锁为列表头
        let row_hdr_tbl = "<table><tr><th>生命</th><td>1000</td><td>2000</td></tr><tr><th>攻击</th><td>300</td><td>600</td></tr></table>";
        let tbl_txt = extract_readable_html_text(row_hdr_tbl);
        assert!(!tbl_txt.contains("表头:"), "row header must not lock column headers: {tbl_txt}");
        assert!(tbl_txt.contains("生命 | 1000 | 2000") && tbl_txt.contains("攻击 | 300 | 600"), "got: {tbl_txt}");

        // 3) 嵌套表格行写回父单元格，绝不溢出顶层乱序
        let nested = "<table><tr><td>外左<table><tr><td>内A</td><td>内B</td></tr></table></td><td>外右</td></tr></table>";
        let nested_txt = extract_readable_html_text(nested);
        assert!(nested_txt.contains("外左") && nested_txt.contains("内A") && nested_txt.contains("外右"), "got: {nested_txt}");

        // 4) focus 公平轮询：靠前高频词不得饿死靠后词；复合长中文词支持子串兜底
        let mut big = String::from("开篇导语。");
        for i in 0..8 {
            big.push_str(&format!("前文段落{i} 出现早词ALPHA "));
            big.push_str(&"填充字".repeat(220));
        }
        big.push_str("尾部核心段 出现晚词OMEGA 以及满破满级最终数值9999");
        let sliced = slice_with_focus(&big, Some("早词ALPHA 晚词OMEGA"), 1600);
        assert!(sliced.contains("早词ALPHA") && sliced.contains("晚词OMEGA"), "got: {sliced}");
        let sliced_cjk = slice_with_focus(&big, Some("满破满级最终面板"), 1600);
        assert!(sliced_cjk.contains("9999"), "compound CJK fallback should hit: {sliced_cjk}");
    }
}
