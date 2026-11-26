use super::html_extract::decode_html_entities;

pub(super) struct HtmlTableState {
    headers: Vec<String>,
    row_cells: Vec<String>,
    pub(super) row_tags: Vec<String>,
    pub(super) cell_buf: String,
    pub(super) in_row: bool,
    pub(super) in_cell: bool,
    pub(super) row_has_th: bool,
    pub(super) row_has_td: bool,
    pub(super) cell_colspan: usize,
}

impl HtmlTableState {
    pub(super) fn new() -> Self {
        Self {
            headers: Vec::new(),
            row_cells: Vec::new(),
            row_tags: Vec::new(),
            cell_buf: String::new(),
            in_row: false,
            in_cell: false,
            row_has_th: false,
            row_has_td: false,
            cell_colspan: 1,
        }
    }

    pub(super) fn finish_cell(&mut self) {
        if !self.in_cell {
            return;
        }
        let cleaned = normalize_inline_ws(&self.cell_buf);
        self.row_cells.push(cleaned);
        for _ in 1..self.cell_colspan.min(8) {
            self.row_cells.push(String::new());
        }
        self.cell_buf.clear();
        self.cell_colspan = 1;
        self.in_cell = false;
    }

    pub(super) fn finish_row(&mut self, out: &mut String) {
        self.finish_cell();
        if !self.in_row {
            return;
        }
        self.in_row = false;
        let cells = std::mem::take(&mut self.row_cells);
        let tags = std::mem::take(&mut self.row_tags);
        let has_th = self.row_has_th;
        let has_td = self.row_has_td;
        self.row_has_th = false;
        self.row_has_td = false;

        let non_empty_count = cells.iter().filter(|c| !c.is_empty()).count();
        if non_empty_count == 0 {
            return;
        }

        let extra_tags: Vec<String> = tags
            .into_iter()
            .filter(|t| !cells.iter().any(|c| c == t))
            .collect();
        let tag_badge = if extra_tags.is_empty() {
            String::new()
        } else {
            format!(" [{}]", extra_tags.join("/"))
        };

        // 仅当整行由表头单元格（th 且不含 td）组成时才锁定为列表头，避免行首 th + 数据 td 的行头结构误锁表头
        if self.headers.is_empty()
            && has_th
            && !has_td
            && cells.len() >= 3
            && non_empty_count >= 2
        {
            self.headers = cells.clone();
            if !out.ends_with('\n') {
                out.push('\n');
            }
            out.push_str("表头: ");
            out.push_str(&cells.join(" | "));
            if !tag_badge.is_empty() {
                out.push_str(&tag_badge);
            }
            out.push('\n');
            return;
        }

        if !out.ends_with('\n') {
            out.push('\n');
        }
        if !self.headers.is_empty() && cells.len() == self.headers.len() {
            let mut parts: Vec<String> = Vec::with_capacity(cells.len());
            for (idx, (hdr, val)) in self.headers.iter().zip(cells.iter()).enumerate() {
                if val.is_empty() {
                    continue;
                }
                if idx == 0 {
                    parts.push(format!("{val}{tag_badge}"));
                } else if hdr.is_empty() {
                    parts.push(val.clone());
                } else {
                    parts.push(format!("{hdr}={val}"));
                }
            }
            if !parts.is_empty() {
                out.push_str(&parts.join(" | "));
                out.push('\n');
            }
        } else if cells.len() >= 3 {
            let mut rendered: Vec<String> = cells
                .iter()
                .map(|c| if c.is_empty() { "-".to_string() } else { c.clone() })
                .collect();
            if !tag_badge.is_empty() {
                if let Some(first) = rendered.first_mut() {
                    first.push_str(&tag_badge);
                }
            }
            out.push_str(&rendered.join(" | "));
            out.push('\n');
        } else {
            let rendered: Vec<&str> = cells
                .iter()
                .filter(|c| !c.is_empty())
                .map(String::as_str)
                .collect();
            if !rendered.is_empty() {
                out.push_str(&rendered.join(" | "));
                if !tag_badge.is_empty() {
                    out.push_str(&tag_badge);
                }
                out.push('\n');
            }
        }
    }
}

/// 提取 `<tr>` 标签里的语义属性（如 `data-param3="彩色"`、`data-rarity="..."`）
pub(super) fn extract_tr_semantic_tags(tag_inner: &str) -> Vec<String> {
    let mut tags = Vec::new();
    let lower = tag_inner.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut pos = 0usize;

    while let Some(rel) = lower[pos..].find("data-") {
        let attr_start = pos + rel;
        let after_data = &lower[attr_start + 5..];
        let name_len = after_data
            .find(|c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_')
            .unwrap_or(after_data.len());
        let attr_suffix = &after_data[..name_len];
        let is_semantic_attr = attr_suffix.starts_with("param")
            || matches!(
                attr_suffix,
                "rarity" | "grade" | "tier" | "type" | "category" | "faction" | "tag"
            );

        let mut cur = attr_start + 5 + name_len;
        while cur < bytes.len() && bytes[cur].is_ascii_whitespace() {
            cur += 1;
        }
        if cur >= bytes.len() || bytes[cur] != b'=' {
            pos = cur;
            continue;
        }
        cur += 1;
        while cur < bytes.len() && bytes[cur].is_ascii_whitespace() {
            cur += 1;
        }
        if cur >= bytes.len() {
            break;
        }
        let (val_raw, next_pos) = if bytes[cur] == b'"' || bytes[cur] == b'\'' {
            let quote = bytes[cur] as char;
            let val_start = cur + 1;
            if let Some(end_rel) = tag_inner[val_start..].find(quote) {
                (&tag_inner[val_start..val_start + end_rel], val_start + end_rel + 1)
            } else {
                break;
            }
        } else {
            let end_rel = tag_inner[cur..]
                .find(|c: char| c.is_whitespace() || c == '/')
                .unwrap_or(tag_inner.len() - cur);
            (&tag_inner[cur..cur + end_rel], cur + end_rel)
        };
        pos = next_pos;

        if !is_semantic_attr {
            continue;
        }
        let decoded = normalize_inline_ws(&decode_html_entities(val_raw));
        if decoded.is_empty()
            || decoded.chars().count() > 24
            || decoded
                .chars()
                .all(|c| c.is_ascii_digit() || matches!(c, '.' | '-' | '_' | ',' | '|'))
            || matches!(decoded.to_ascii_lowercase().as_str(), "true" | "false" | "null" | "none")
        {
            continue;
        }
        if !tags.contains(&decoded) {
            tags.push(decoded);
        }
    }

    tags
}

/// 通用 RGB→HSL 表头底色归类
pub(super) fn extract_style_bg_color_tag(tag_inner: &str) -> Option<&'static str> {
    let lower = tag_inner.to_ascii_lowercase();
    let style_pos = lower.find("style")?;
    let after_style = &lower[style_pos + 5..];
    let eq_pos = after_style.find('=')?;
    let after_eq = after_style[eq_pos + 1..].trim_start();
    let quote = after_eq.as_bytes().first().copied()?;
    let style_val = if quote == b'"' || quote == b'\'' {
        let rest = &after_eq[1..];
        let end = rest.find(quote as char)?;
        &rest[..end]
    } else {
        let end = after_eq
            .find(|c: char| c.is_whitespace() || c == '/')
            .unwrap_or(after_eq.len());
        &after_eq[..end]
    };

    let bg_val = style_val.split(';').find_map(|decl| {
        let (k, v) = decl.split_once(':')?;
        let key = k.trim();
        if key == "background" || key == "background-color" {
            Some(v.trim())
        } else {
            None
        }
    })?;

    if bg_val.contains("gradient(") {
        let mut distinct_hues: Vec<u16> = Vec::new();
        let mut scan = bg_val;
        while let Some(pos) = scan.find('#') {
            if let Some((r, g, b, consumed)) = parse_hex_rgb(&scan[pos..]) {
                if let Some((h, s, l)) = rgb_to_hsl(r, g, b) {
                    if s >= 0.25 && (0.15..=0.90).contains(&l) {
                        let bucket = ((h / 30.0).round() as u16) % 12;
                        if !distinct_hues.contains(&bucket) {
                            distinct_hues.push(bucket);
                        }
                    }
                }
                scan = &scan[pos + consumed..];
            } else {
                scan = &scan[pos + 1..];
            }
        }
        if distinct_hues.len() >= 3 {
            return Some("彩色渐变");
        }
    }

    if let Some(pos) = bg_val.find('#') {
        if let Some((r, g, b, _)) = parse_hex_rgb(&bg_val[pos..]) {
            return classify_rgb_color_name(r, g, b);
        }
    }

    if let Some(pos) = bg_val.find("rgb") {
        if let Some(open) = bg_val[pos..].find('(') {
            let inner_start = pos + open + 1;
            if let Some(close) = bg_val[inner_start..].find(')') {
                let nums: Vec<u8> = bg_val[inner_start..inner_start + close]
                    .split(',')
                    .take(3)
                    .filter_map(|p| p.trim().parse::<u8>().ok())
                    .collect();
                if nums.len() == 3 {
                    return classify_rgb_color_name(nums[0], nums[1], nums[2]);
                }
            }
        }
    }

    for tok in bg_val.split(|c: char| !c.is_ascii_alphabetic()) {
        match tok {
            "purple" | "violet" | "blueviolet" | "mediumpurple" | "orchid" => return Some("紫色"),
            "gold" | "goldenrod" | "yellow" => return Some("金黄色"),
            "orange" | "darkorange" => return Some("橙色"),
            "blue" | "royalblue" | "dodgerblue" | "deepskyblue" | "cornflowerblue" => {
                return Some("蓝色")
            }
            "green" | "limegreen" | "seagreen" | "forestgreen" => return Some("绿色"),
            "red" | "crimson" | "firebrick" => return Some("红色"),
            "pink" | "hotpink" | "deeppink" => return Some("粉色"),
            _ => {}
        }
    }
    None
}

fn parse_hex_rgb(s: &str) -> Option<(u8, u8, u8, usize)> {
    let hex_body = s.strip_prefix('#')?;
    let hex_len = hex_body.bytes().take_while(|b| b.is_ascii_hexdigit()).count();
    if hex_len == 6 || hex_len == 8 {
        let r = u8::from_str_radix(&hex_body[0..2], 16).ok()?;
        let g = u8::from_str_radix(&hex_body[2..4], 16).ok()?;
        let b = u8::from_str_radix(&hex_body[4..6], 16).ok()?;
        Some((r, g, b, 1 + hex_len))
    } else if hex_len == 3 || hex_len == 4 {
        let r = u8::from_str_radix(&hex_body[0..1], 16).ok()? * 17;
        let g = u8::from_str_radix(&hex_body[1..2], 16).ok()? * 17;
        let b = u8::from_str_radix(&hex_body[2..3], 16).ok()? * 17;
        Some((r, g, b, 1 + hex_len))
    } else {
        None
    }
}

fn rgb_to_hsl(r: u8, g: u8, b: u8) -> Option<(f32, f32, f32)> {
    let max_u = r.max(g).max(b);
    let min_u = r.min(g).min(b);
    if max_u - min_u < 28 {
        return None;
    }
    let rf = r as f32 / 255.0;
    let gf = g as f32 / 255.0;
    let bf = b as f32 / 255.0;
    let max_f = max_u as f32 / 255.0;
    let min_f = min_u as f32 / 255.0;
    let delta = max_f - min_f;
    let l = (max_f + min_f) * 0.5;
    let denom = 1.0 - (2.0 * l - 1.0).abs();
    let s = if denom > 1e-6 { delta / denom } else { 0.0 };
    let mut h = if max_u == r {
        60.0 * (((gf - bf) / delta) % 6.0)
    } else if max_u == g {
        60.0 * (((bf - rf) / delta) + 2.0)
    } else {
        60.0 * (((rf - gf) / delta) + 4.0)
    };
    if h < 0.0 {
        h += 360.0;
    }
    Some((h, s, l))
}

fn classify_rgb_color_name(r: u8, g: u8, b: u8) -> Option<&'static str> {
    let (h, s, l) = rgb_to_hsl(r, g, b)?;
    if s < 0.25 || !(0.15..=0.90).contains(&l) {
        return None;
    }
    let name = if !(18.0..342.0).contains(&h) {
        if l > 0.72 { "粉色" } else { "红色" }
    } else if h < 34.0 {
        "橙色"
    } else if h < 68.0 {
        "金黄色"
    } else if h < 165.0 {
        "绿色"
    } else if h < 195.0 {
        "青色"
    } else if h < 245.0 {
        "蓝色"
    } else if h < 305.0 {
        "紫色"
    } else {
        "粉色"
    };
    Some(name)
}

pub(super) fn parse_colspan_attr(tag_inner: &str) -> usize {
    let lower = tag_inner.to_ascii_lowercase();
    let Some(pos) = lower.find("colspan") else {
        return 1;
    };
    let rest = tag_inner[pos + 7..].trim_start();
    let Some(rest) = rest.strip_prefix('=') else {
        return 1;
    };
    let rest = rest.trim_start().trim_start_matches(['"', '\'']);
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse::<usize>().ok().filter(|&n| n >= 1).unwrap_or(1)
}

fn normalize_inline_ws(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut prev_ws = false;
    for ch in input.chars() {
        if ch.is_whitespace() {
            if !prev_ws {
                out.push(' ');
                prev_ws = true;
            }
        } else {
            out.push(ch);
            prev_ws = false;
        }
    }
    out.trim().to_string()
}
