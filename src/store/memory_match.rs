/// 按上限截断文本并避开在 ASCII 英文单词/数字中间腰斩（例如 `Mod` 不会截成 `Mo`），
/// 若预算尾段附近存在干净标点边界，优先回退到标点处收口。
fn truncate_chars_clean_boundary(s: &str, max_chars: usize) -> String {
    let trimmed = s.trim();
    if max_chars == 0 || trimmed.chars().count() <= max_chars {
        return trimmed.to_string();
    }
    let chars: Vec<char> = trimmed.chars().collect();
    let mut end = max_chars.min(chars.len());
    // 若刚好切在 ASCII 字母/数字中间，向前回退到完整单词之前（最多回退 16 字符防误删过长）
    if end < chars.len()
        && chars[end].is_ascii_alphanumeric()
        && chars[end.saturating_sub(1)].is_ascii_alphanumeric()
    {
        let mut back = end;
        let floor = end.saturating_sub(16);
        while back > floor && chars[back - 1].is_ascii_alphanumeric() {
            back -= 1;
        }
        if back > floor {
            end = back;
        }
    }
    // 若尾段 36 字符内存在分句标点（且至少保留 65% 预算），优先在强分句标点（；;。）或逗号处干净收尾，避免截出半截中文词
    let min_keep = (max_chars * 65) / 100;
    let search_floor = end.saturating_sub(36).max(min_keep);
    let strong_break = (search_floor..end)
        .rev()
        .find(|&idx| matches!(chars[idx], '；' | ';' | '。'));
    if let Some(idx) = strong_break.or_else(|| {
        (search_floor..end)
            .rev()
            .find(|&idx| matches!(chars[idx], '，' | ','))
    }) {
        end = idx;
    }
    chars[..end]
        .iter()
        .collect::<String>()
        .trim_end_matches(|c: char| {
            c.is_whitespace() || matches!(c, '。' | '；' | ';' | '，' | ',' | '|' | '、' | '(' | '（')
        })
        .to_string()
}

/// 220 字智能截断并保底保留末尾的 `相处印象` / `相处：` / `印象：` 段落
pub fn truncate_profile_summary(summary: &str, max_chars: usize) -> String {
    let trimmed = summary.trim();
    if trimmed.chars().count() <= max_chars {
        return trimmed.to_string();
    }
    let anchor_byte = trimmed
        .rfind("相处印象")
        .or_else(|| trimmed.rfind("相处："))
        .or_else(|| trimmed.rfind("印象："));
    if let Some(byte_idx) = anchor_byte {
        let tail = trimmed[byte_idx..].trim();
        let tail_chars = tail.chars().count();
        if tail_chars >= max_chars {
            return truncate_chars_clean_boundary(tail, max_chars);
        }
        let head_raw = trimmed[..byte_idx].trim_end_matches(|c: char| {
            c.is_whitespace() || matches!(c, '。' | '；' | ';' | '，' | ',' | '|' | '、')
        });
        if head_raw.is_empty() {
            return tail.to_string();
        }
        let sep = "；";
        let sep_chars = sep.chars().count();
        let head_budget = max_chars.saturating_sub(tail_chars + sep_chars);
        if head_budget == 0 {
            return tail.to_string();
        }
        let clipped_head = truncate_chars_clean_boundary(head_raw, head_budget);
        return if clipped_head.is_empty() {
            tail.to_string()
        } else {
            format!("{clipped_head}{sep}{tail}")
        };
    }
    truncate_chars_clean_boundary(trimmed, max_chars)
}

/// 归一化笔记 `topic_key` 核心主题词（剥离前导分类前缀如 `黑话:`/`科普:` 与尾随括号英文副标如 `(Cthulhu Tales)`），
/// 用于拦截同一话题因换分类前缀或乱配括号副标造成的重复裂变建条。
pub(super) fn normalize_note_topic_core(key: &str) -> String {
    let mut s = key.trim();
    if let Some(pos) = s.find([':', '：']) {
        let prefix = s[..pos].trim();
        let rest = s[pos + s[pos..].chars().next().map_or(1, char::len_utf8)..].trim();
        if !prefix.is_empty() && prefix.chars().count() <= 4 && !rest.is_empty() {
            s = rest;
        }
    }
    let mut core = s.to_string();
    for (open, close) in [('(', ')'), ('（', '）'), ('[', ']'), ('【', '】')] {
        if let Some(without_close) = core.strip_suffix(close) {
            if let Some(start) = without_close.rfind(open) {
                let left = without_close[..start].trim();
                if !left.is_empty() {
                    core = left.to_string();
                }
            }
        }
    }
    core.chars()
        .filter(|c| c.is_alphanumeric() || ('\u{4e00}'..='\u{9fff}').contains(c))
        .flat_map(char::to_lowercase)
        .collect()
}

pub(super) fn find_near_duplicate_note_row(
    conn: &rusqlite::Connection,
    scope: &str,
    candidate_topic_key: &str,
    bounded_content: &str,
) -> Result<Option<(String, String, String, i64)>, super::StoreError> {
    let cand_core = normalize_note_topic_core(candidate_topic_key);
    let mut stmt = conn.prepare(
        "SELECT topic_key, content, keywords, importance FROM memory_notes WHERE scope = ?1 ORDER BY updated_ts DESC LIMIT 200",
    )?;
    let rows = stmt.query_map(rusqlite::params![scope], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, i64>(3)?,
        ))
    })?;
    for row in rows {
        let rec = row?;
        let topic_collides =
            cand_core.chars().count() >= 2 && normalize_note_topic_core(&rec.0) == cand_core;
        if topic_collides || is_near_duplicate_note_content(bounded_content, &rec.1) {
            return Ok(Some(rec));
        }
    }
    Ok(None)
}

pub(super) fn is_near_duplicate_note_content(cand: &str, existing: &str) -> bool {
    let norm = |s: &str| -> String {
        s.chars()
            .filter(|c| c.is_alphanumeric() || ('\u{4e00}'..='\u{9fff}').contains(c))
            .flat_map(char::to_lowercase)
            .collect()
    };
    let a = norm(cand);
    let b = norm(existing);
    let len_a = a.chars().count();
    let len_b = b.chars().count();
    if len_a < 24 || len_b < 24 {
        return false;
    }
    if a.starts_with(&b) || b.starts_with(&a) {
        return true;
    }
    let bigrams = |s: &str| -> std::collections::HashSet<(char, char)> {
        let cs: Vec<char> = s.chars().collect();
        cs.windows(2).map(|w| (w[0], w[1])).collect()
    };
    let ba = bigrams(&a);
    let bb = bigrams(&b);
    let min_len = ba.len().min(bb.len());
    if min_len < 20 {
        return false;
    }
    let shared = ba.intersection(&bb).count();
    let union = ba.len() + bb.len() - shared;
    let jaccard = if union > 0 { shared as f64 / union as f64 } else { 0.0 };
    shared >= 20 && jaccard >= 0.65
}

pub(super) fn build_bot_aliases_lower(bot_aliases: &[String]) -> Vec<String> {
    let mut out: Vec<String> = ["小星", "星澜", "助手", "机器人"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    for alias in bot_aliases {
        let low = alias.trim().to_lowercase();
        if !low.is_empty() && !out.iter().any(|x| x == &low) {
            out.push(low);
        }
    }
    out
}

pub(super) fn is_bot_alias_token(kw_lower: &str, bot_aliases_lower: &[String]) -> bool {
    bot_aliases_lower.iter().any(|a| a == kw_lower)
}

pub(super) fn keyword_matches_query(query_lower: &str, kw_lower: &str) -> bool {
    if kw_lower.is_empty() {
        return false;
    }
    let is_pure_digits = kw_lower.bytes().all(|b| b.is_ascii_digit());
    if is_pure_digits {
        if kw_lower.len() < 4 {
            return false;
        }
        let bytes = query_lower.as_bytes();
        let mut offset = 0usize;
        while let Some(rel) = query_lower[offset..].find(kw_lower) {
            let start = offset + rel;
            let end = start + kw_lower.len();
            let prev_is_digit = start > 0 && bytes[start - 1].is_ascii_digit();
            let next_is_digit = end < bytes.len() && bytes[end].is_ascii_digit();
            if !prev_is_digit && !next_is_digit {
                return true;
            }
            offset = start + 1;
        }
        return false;
    }

    if kw_lower.chars().count() < 2 {
        return false;
    }

    if kw_lower.bytes().any(|b| b.is_ascii_alphanumeric()) {
        let bytes = query_lower.as_bytes();
        let kw_bytes = kw_lower.as_bytes();
        let check_left = kw_bytes
            .first()
            .map(|b| b.is_ascii_alphanumeric())
            .unwrap_or(false);
        let check_right = kw_bytes
            .last()
            .map(|b| b.is_ascii_alphanumeric())
            .unwrap_or(false);
        let mut offset = 0usize;
        while let Some(rel) = query_lower[offset..].find(kw_lower) {
            let start = offset + rel;
            let end = start + kw_lower.len();
            let left_ok =
                !check_left || start == 0 || !bytes[start - 1].is_ascii_alphanumeric();
            let right_ok =
                !check_right || end == bytes.len() || !bytes[end].is_ascii_alphanumeric();
            if left_ok && right_ok {
                return true;
            }
            let step = query_lower[start..]
                .chars()
                .next()
                .map(|c| c.len_utf8())
                .unwrap_or(1);
            offset = start + step;
        }
        return false;
    }

    query_lower.contains(kw_lower)
}

/// 剥离查询文本中的时间戳 `[HH:MM:SS]`、`QQ:\d+` 与群聊发言人/引用元数据前缀
pub(super) fn strip_query_metadata(raw: &str) -> String {
    let mut cleaned_lines = Vec::new();
    for line in raw.lines() {
        let mut s = line.trim();
        if s.starts_with('[') && s.len() >= 10 && s.as_bytes()[9] == b']' {
            let inner = &s[1..9];
            let is_time = inner == "--:--:--"
                || (inner.as_bytes()[2] == b':'
                    && inner.as_bytes()[5] == b':'
                    && inner
                        .bytes()
                        .enumerate()
                        .all(|(i, b)| i == 2 || i == 5 || b.is_ascii_digit()));
            if is_time {
                s = s[10..].trim_start();
            }
        }
        if let Some(colon_idx) = s.find("): ") {
            let prefix = &s[..colon_idx];
            if prefix.contains("(QQ:") || prefix.contains("(qq:") || prefix.ends_with("(我") {
                s = s[colon_idx + 3..].trim_start();
            }
        }
        loop {
            let trimmed = s.trim_start();
            if let Some(rest) = trimmed
                .strip_prefix("[回复 ")
                .or_else(|| trimmed.strip_prefix("[对 "))
            {
                if let Some(close) = rest.find(']') {
                    s = &rest[close + 1..];
                    continue;
                }
            }
            s = trimmed;
            break;
        }
        let line_clean = strip_inline_time_and_qq(s);
        let t = line_clean.trim();
        if !t.is_empty() {
            cleaned_lines.push(t.to_string());
        }
    }
    cleaned_lines.join("\n")
}

fn strip_inline_time_and_qq(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'[' && i + 9 < bytes.len() && bytes[i + 9] == b']' {
            let inner = &bytes[i + 1..i + 9];
            let is_time = inner[2] == b':'
                && inner[5] == b':'
                && inner
                    .iter()
                    .enumerate()
                    .all(|(idx, b)| idx == 2 || idx == 5 || b.is_ascii_digit());
            if is_time {
                i += 10;
                continue;
            }
        }
        if i + 3 < bytes.len()
            && (bytes[i] == b'Q' || bytes[i] == b'q')
            && (bytes[i + 1] == b'Q' || bytes[i + 1] == b'q')
            && bytes[i + 2] == b':'
            && bytes[i + 3].is_ascii_digit()
        {
            i += 3;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            continue;
        }
        if let Some(ch) = s[i..].chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

pub(super) fn split_tokens(raw: &str) -> Vec<&str> {
    raw.split([',', '，', '、', '/', '|', ' ', ';', '；', ':', '：'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect()
}

pub(super) fn merge_csv_tokens(old_raw: &str, new_raw: &str) -> String {
    let mut seen: Vec<String> = Vec::new();
    let mut total_chars = 0usize;
    for tok in split_tokens(old_raw).into_iter().chain(split_tokens(new_raw)) {
        if seen.len() >= 12 {
            break;
        }
        if !seen.iter().any(|s| s.eq_ignore_ascii_case(tok)) {
            let tlen = tok.chars().count();
            if total_chars > 0 && total_chars + tlen + 1 > 140 {
                break;
            }
            total_chars += tlen + 1;
            seen.push(tok.to_string());
        }
    }
    seen.join("、")
}

pub fn format_existing_profiles_for_distill(store: &super::Store, scope: &str) -> String {
    format_existing_profiles_for_distill_with_speakers(store, scope, &[])
}

/// 为记忆提炼构造已有档案与笔记参考：
/// - 优先注入本批聊天记录中**实际出镜说话人**的已有档案（彻底修复 40 人以上大群按 QQ 字典序截断清空老群友档案的问题）；
/// - 笔记目录附带旧正文精简摘要（60 字），支持更新事实而不丢旧细节。
pub fn format_existing_profiles_for_distill_with_speakers(
    store: &super::Store,
    scope: &str,
    active_uids: &[String],
) -> String {
    let mut sections = Vec::new();
    if let Ok(all_profiles) = store.list_memory_profiles(scope) {
        if !all_profiles.is_empty() {
            let mut prioritized = Vec::new();
            let mut others = Vec::new();
            for p in all_profiles {
                if active_uids.iter().any(|u| u == &p.user_id) {
                    prioritized.push(p);
                } else {
                    others.push(p);
                }
            }
            others.sort_by_key(|a| std::cmp::Reverse(a.updated_ts));
            let remaining_slots = 40usize.saturating_sub(prioritized.len());
            prioritized.extend(others.into_iter().take(remaining_slots));
            prioritized.sort_by(|a, b| a.user_id.cmp(&b.user_id));
            let p_lines: Vec<String> = prioritized
                .into_iter()
                .map(|p| {
                    format!(
                        "- QQ:{} 昵称:{} 外号:{} 摘要:{}",
                        p.user_id, p.display_name, p.aliases, p.summary
                    )
                })
                .collect();
            sections.push(p_lines.join("\n"));
        }
    }
    if let Ok(catalog) = store.list_note_catalog_asc(scope, 240) {
        if !catalog.is_empty() {
            let n_lines: Vec<String> = catalog
                .into_iter()
                .map(|(topic_key, imp, content)| {
                    let preview: String = content.chars().take(48).collect();
                    format!("- [重要度{imp}] topic_key=\"{topic_key}\" | {preview}")
                })
                .collect();
            sections.push(format!(
                "【已有记忆笔记目录（同一话题请严格只复用双引号里的纯 topic_key 字符串，严禁把重要度标签抄进 topic_key，并在旧内容基础上合并更新）】\n{}",
                n_lines.join("\n")
            ));
        }
    }
    sections.join("\n\n")
}

pub(super) fn format_static_memory_lines(
    scope: &str,
    profiles: &[super::MemoryProfileRecord],
    core_notes: &[super::MemoryNoteRecord],
) -> Option<String> {
    if profiles.is_empty() && core_notes.is_empty() {
        return None;
    }
    let is_private = scope.starts_with("private_");
    let mut lines = Vec::new();
    lines.push(if is_private {
        "【长期记忆背景（对他的长期了解与核心备忘，像老朋友一样自然知晓即可，不要提及来源）】"
            .to_string()
    } else {
        "【群聊长期背景（常驻群友档案与核心群梗，像老朋友一样自然知晓即可，不要提及来源）】"
            .to_string()
    });
    if !profiles.is_empty() {
        lines.push(if is_private {
            "[长期了解与档案]".to_string()
        } else {
            "[群友档案与外号]".to_string()
        });
        for p in profiles {
            let alias_part = if p.aliases.trim().is_empty() {
                String::new()
            } else {
                format!("（外号：{}）", p.aliases)
            };
            if p.summary.trim().is_empty() {
                lines.push(format!("- {}(QQ:{}){}", p.display_name, p.user_id, alias_part));
            } else {
                lines.push(format!(
                    "- {}(QQ:{}){}：{}",
                    p.display_name, p.user_id, alias_part, p.summary
                ));
            }
        }
    }
    if !core_notes.is_empty() {
        lines.push(if is_private {
            "[核心长期备忘]".to_string()
        } else {
            "[核心常驻群梗]".to_string()
        });
        for n in core_notes {
            lines.push(format!("- [{}] {}", n.topic_key, n.content));
        }
    }
    Some(lines.join("\n"))
}

pub(super) fn score_and_format_dynamic_notes(
    notes: &[super::MemoryNoteRecord],
    query_text: &str,
    now_ts: i64,
    max_dynamic_notes: usize,
    bot_aliases: &[String],
) -> Option<String> {
    let sanitized_query = strip_query_metadata(query_text);
    let query_lower = sanitized_query.to_lowercase();
    if query_lower.trim().is_empty() {
        return None;
    }
    let bot_aliases_lower = build_bot_aliases_lower(bot_aliases);
    let mut dyn_scored: Vec<(i64, &super::MemoryNoteRecord)> = Vec::new();
    for n in notes {
        let mut seen_kw: Vec<String> = Vec::new();
        let mut substantive_hits = 0i64;
        for kw in split_tokens(&n.keywords)
            .into_iter()
            .chain(split_tokens(&n.topic_key))
        {
            let kw_lower = kw.to_lowercase();
            if seen_kw.iter().any(|k| k == &kw_lower) {
                continue;
            }
            seen_kw.push(kw_lower.clone());
            if is_bot_alias_token(&kw_lower, &bot_aliases_lower) {
                continue;
            }
            if keyword_matches_query(&query_lower, &kw_lower) {
                substantive_hits += 1;
            }
        }
        if substantive_hits > 0 {
            let age_secs = now_ts.saturating_sub(n.updated_ts).max(0);
            let recency_bonus = if age_secs <= 7 * 86_400 {
                2
            } else if age_secs <= 30 * 86_400 {
                1
            } else {
                0
            };
            let score = substantive_hits * 6 + n.importance * 2 + recency_bonus;
            dyn_scored.push((score, n));
        }
    }
    dyn_scored.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| b.1.updated_ts.cmp(&a.1.updated_ts))
    });
    dyn_scored.truncate(max_dynamic_notes);
    if dyn_scored.is_empty() {
        return None;
    }
    let mut lines = Vec::with_capacity(dyn_scored.len() + 1);
    lines.push("【本轮话题相关补充记忆】".to_string());
    for (_, n) in dyn_scored {
        lines.push(format!("- [{}] {}", n.topic_key, n.content));
    }
    Some(lines.join("\n"))
}

impl super::Store {
    /// 在当前会话作用域的长期记忆笔记中检索与指定黑话/外号词相关的群内记录（严格要求 token 长度 >= 2 防单字误撞）
    pub fn search_scope_slang_notes(
        &self,
        scope: &str,
        term: &str,
        limit: usize,
    ) -> Result<Vec<super::MemoryNoteRecord>, super::StoreError> {
        let clean = term.trim().to_lowercase();
        if scope.trim().is_empty() || clean.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        let notes = self.list_memory_notes(scope)?;
        if notes.is_empty() {
            return Ok(Vec::new());
        }
        let mut scored: Vec<(i64, super::MemoryNoteRecord)> = Vec::new();
        for n in notes {
            let tk = n.topic_key.to_lowercase();
            let kw = n.keywords.to_lowercase();
            let ct = n.content.to_lowercase();
            let mut score = 0i64;
            if tk == clean
                || tk.ends_with(&format!(":{clean}"))
                || tk.ends_with(&format!("：{clean}"))
            {
                score += 20;
            } else if tk.contains(&clean) {
                score += 12;
            }
            if kw
                .split([',', '，', '、', '/', '|', ' ', ';', '；'])
                .map(str::trim)
                .any(|tok| {
                    tok.chars().count() >= 2
                        && (tok == clean
                            || (clean.chars().count() >= 2
                                && (tok.contains(&clean) || clean.contains(tok))))
                })
            {
                score += 10;
            }
            if ct.contains(&clean) {
                score += 6;
            }
            if score > 0 {
                scored.push((score + n.importance, n));
            }
        }
        scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.updated_ts.cmp(&a.1.updated_ts)));
        scored.truncate(limit);
        Ok(scored.into_iter().map(|(_, n)| n).collect())
    }
}
