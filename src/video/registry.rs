use crate::models::VcpUsage;
use crate::util::{lock_unpoisoned, truncate_chars};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

const MAX_MEDIA_ITEMS_PER_SCOPE: usize = 32;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BiliRef {
    Bvid { bvid: String, page: Option<u32> },
    ShortUrl(String),
}

#[derive(Debug, Clone)]
pub struct BiliVideoMeta {
    pub bvid: String,
    pub cid: u64,
    pub page: u32,
    pub title: String,
    pub owner_name: String,
    pub tname: String,
    pub duration_secs: u64,
    pub desc: String,
}

impl BiliVideoMeta {
    pub fn format_inline_badge(&self, media_id: &str) -> String {
        let dur_str = format_video_duration(self.duration_secs);
        let page_str = if self.page > 1 {
            format!(" P{}", self.page)
        } else {
            String::new()
        };
        let mut out = format!(
            "[媒体#{media_id} | B站视频 {}{page_str} | 标题: {} | UP: {} | 时长: {dur_str}]",
            self.bvid,
            truncate_chars(&self.title, 70),
            truncate_chars(&self.owner_name, 28)
        );
        if !self.desc.trim().is_empty() && self.desc.trim() != "-" {
            out.push_str(&format!(" (简介: {})", truncate_chars(self.desc.trim(), 120)));
        }
        out
    }

    pub fn format_metadata_block(&self) -> String {
        let dur_str = format_video_duration(self.duration_secs);
        let mut lines = vec![
            format!("标题：{}", self.title),
            format!("UP主：{} | 分区：{} | 时长：{dur_str}", self.owner_name, self.tname),
        ];
        if self.page > 1 {
            lines.push(format!("分P：P{}", self.page));
        }
        if !self.desc.trim().is_empty() && self.desc.trim() != "-" {
            lines.push(format!("简介：{}", truncate_chars(self.desc.trim(), 240)));
        }
        lines.join("\n")
    }
}

#[derive(Debug, Clone)]
pub enum MediaTarget {
    Bilibili {
        bvid: String,
        page: Option<u32>,
        meta: Option<BiliVideoMeta>,
    },
    QqVideo {
        url: Option<String>,
        file: Option<String>,
    },
    QqVoice {
        message_id: String,
        file: Option<String>,
    },
}

#[derive(Debug, Clone)]
pub struct RegisteredMedia {
    pub media_id: String,
    pub target: MediaTarget,
    pub registered_ts: i64,
}

#[derive(Debug, Clone)]
pub struct VideoInspectOutput {
    pub media_id: String,
    pub mode: &'static str,
    pub from_cache: bool,
    pub formatted_text: String,
    pub usage: VcpUsage,
    pub latency_ms: f64,
}

/// 统一媒体小牌牌内存注册表（按会话作用域物理隔离，容量封顶 32 条防内存膨胀）：
/// - BV 号严格区分大小写（Base58）；
/// - `page` 归一化 `None == Some(1)`；
/// - `latest_within` 杜绝 `saturating_sub` 误捞未来视频；
/// - QQ 视频优先按去 `rkey` 的稳定路径比对，避免通用文件名 `video.mp4` 互相覆盖。
type ScopeMediaMap = HashMap<String, (u64, VecDeque<RegisteredMedia>)>;

#[derive(Clone, Default)]
pub struct MediaRegistry {
    by_scope: Arc<Mutex<ScopeMediaMap>>,
}

impl MediaRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// 进程重启原位恢复历史热窗后，将作用域序号推进至已存在的最大 `[媒体#M<n>]` 以上，
    /// 彻底杜绝重启后新登记媒体重用旧 `M1` 导致引用旧视频时张冠李戴。
    pub fn seed_min_seq(&self, scope: &str, min_seq: u64) {
        if min_seq == 0 {
            return;
        }
        let mut guard = lock_unpoisoned(&self.by_scope);
        let (seq, _) = guard
            .entry(scope.to_string())
            .or_insert_with(|| (0, VecDeque::with_capacity(MAX_MEDIA_ITEMS_PER_SCOPE)));
        if *seq < min_seq {
            *seq = min_seq;
        }
    }

    pub fn register(&self, scope: &str, target: MediaTarget, now_ts: i64) -> String {
        let mut guard = lock_unpoisoned(&self.by_scope);
        let (seq, queue) = guard
            .entry(scope.to_string())
            .or_insert_with(|| (0, VecDeque::with_capacity(MAX_MEDIA_ITEMS_PER_SCOPE)));

        if let Some(existing) = queue.iter_mut().rev().find(|item| targets_match(&item.target, &target)) {
            if let (
                MediaTarget::Bilibili { meta: old_meta, .. },
                MediaTarget::Bilibili { meta: Some(new_meta), .. },
            ) = (&mut existing.target, &target)
            {
                *old_meta = Some(new_meta.clone());
            }
            existing.registered_ts = now_ts;
            return existing.media_id.clone();
        }

        *seq = seq.saturating_add(1);
        let media_id = format!("M{}", *seq);
        if queue.len() >= MAX_MEDIA_ITEMS_PER_SCOPE {
            queue.pop_front();
        }
        queue.push_back(RegisteredMedia {
            media_id: media_id.clone(),
            target,
            registered_ts: now_ts,
        });
        media_id
    }

    pub fn find(&self, scope: &str, raw_ref: &str) -> Option<RegisteredMedia> {
        let cleaned = raw_ref
            .trim()
            .trim_matches(|c| matches!(c, '[' | ']' | '【' | '】' | ' '))
            .trim_start_matches("媒体#")
            .trim_start_matches('#');
        if cleaned.is_empty() {
            return None;
        }
        let guard = lock_unpoisoned(&self.by_scope);
        let (_, queue) = guard.get(scope)?;
        if let Some(found) = queue.iter().rev().find(|e| e.media_id.eq_ignore_ascii_case(cleaned)) {
            return Some(found.clone());
        }
        if let Some(BiliRef::Bvid { bvid, page }) = extract_bili_ref(cleaned) {
            if let Some(req_p) = page {
                return queue
                    .iter()
                    .rev()
                    .find(|e| {
                        matches!(
                            &e.target,
                            MediaTarget::Bilibili { bvid: b, page: p, .. }
                                if b == &bvid && p.unwrap_or(1) == req_p
                        )
                    })
                    .cloned();
            }
            if let Some(found) = queue.iter().rev().find(|e| {
                matches!(&e.target, MediaTarget::Bilibili { bvid: b, .. } if b == &bvid)
            }) {
                return Some(found.clone());
            }
        }
        None
    }

    pub fn latest_within(
        &self,
        scope: &str,
        ref_ts: i64,
        within_secs: i64,
    ) -> Option<RegisteredMedia> {
        let guard = lock_unpoisoned(&self.by_scope);
        let (_, queue) = guard.get(scope)?;
        queue
            .iter()
            .rev()
            .find(|e| {
                e.registered_ts <= ref_ts
                    && (ref_ts - e.registered_ts) <= within_secs
            })
            .cloned()
    }
}

fn targets_match(a: &MediaTarget, b: &MediaTarget) -> bool {
    match (a, b) {
        (
            MediaTarget::Bilibili { bvid: b1, page: p1, .. },
            MediaTarget::Bilibili { bvid: b2, page: p2, .. },
        ) => b1 == b2 && p1.unwrap_or(1) == p2.unwrap_or(1),
        (
            MediaTarget::QqVideo { url: u1, file: f1 },
            MediaTarget::QqVideo { url: u2, file: f2 },
        ) => {
            let k1 = qq_video_identity_token(u1.as_deref(), f1.as_deref());
            let k2 = qq_video_identity_token(u2.as_deref(), f2.as_deref());
            !k1.is_empty() && k1 == k2
        }
        (
            MediaTarget::QqVoice { message_id: m1, file: f1 },
            MediaTarget::QqVoice { message_id: m2, file: f2 },
        ) => {
            (!m1.is_empty() && m1 == m2)
                || (f1.as_deref().is_some_and(|s| !s.is_empty()) && f1 == f2)
        }
        _ => false,
    }
}

/// 为 QQ 视频构造稳定的去重/缓存身份标识：
/// - 优先基于去除易变 `rkey`/`term` 参数后的 URL 稳定路径（避免所有视频都叫 `video.mp4` 发生碰撞）；
/// - 仅当无 URL 时才退回非通用文件名 `file`。
pub(super) fn qq_video_identity_token(url: Option<&str>, file: Option<&str>) -> String {
    if let Some(raw_url) = url.map(str::trim).filter(|s| !s.is_empty()) {
        if let Ok(parsed) = reqwest::Url::parse(raw_url) {
            let host = parsed.host_str().unwrap_or("");
            let path = parsed.path();
            let stable_query: Vec<(String, String)> = parsed
                .query_pairs()
                .filter(|(k, _)| {
                    let kl = k.to_ascii_lowercase();
                    kl != "rkey" && kl != "term" && kl != "spec" && kl != "t"
                })
                .map(|(k, v)| (k.into_owned(), v.into_owned()))
                .collect();
            let q_part = if stable_query.is_empty() {
                String::new()
            } else {
                let pairs: Vec<String> = stable_query
                    .into_iter()
                    .map(|(k, v)| format!("{k}={v}"))
                    .collect();
                format!("?{}", pairs.join("&"))
            };
            return format!("url:{host}{path}{q_part}");
        }
        return format!("url:{raw_url}");
    }
    if let Some(f) = file.map(str::trim).filter(|s| !s.is_empty()) {
        let low = f.to_ascii_lowercase();
        if !matches!(low.as_str(), "video.mp4" | "movie.mp4" | "clip.mp4" | "media.mp4") {
            return format!("file:{f}");
        }
    }
    String::new()
}

pub(super) fn qq_video_cache_key(url: Option<&str>, file: Option<&str>) -> Option<String> {
    let token = qq_video_identity_token(url, file);
    if token.is_empty() {
        return None;
    }
    let mut hasher = Sha256::new();
    hasher.update(token.as_bytes());
    let digest = hex::encode(hasher.finalize());
    Some(format!("qq_video:{}", &digest[..20]))
}

/// 从消息文本、分享卡片或引用摘要中提取 B 站 BV 号或 `b23.tv` 短链
pub fn extract_bili_ref(text: &str) -> Option<BiliRef> {
    if let Some(bvid) = extract_bvid_token(text) {
        let page = extract_bili_page_param(text);
        return Some(BiliRef::Bvid { bvid, page });
    }
    for prefix in ["https://b23.tv/", "http://b23.tv/"] {
        if let Some(pos) = text.find(prefix) {
            let after = &text[pos + prefix.len()..];
            let code_end = after
                .find(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-')
                .unwrap_or(after.len());
            let code = &after[..code_end];
            if (4..=24).contains(&code.len()) {
                return Some(BiliRef::ShortUrl(format!("https://b23.tv/{code}")));
            }
        }
    }
    None
}

/// 从文本中提取形如 `[媒体#M12 ...]` 或 `#M12` 的小牌牌编号
pub fn extract_media_id_token(text: &str) -> Option<String> {
    for pat in ["媒体#M", "媒体#m", "#M", "#m"] {
        if let Some(pos) = text.find(pat) {
            let digits_start = pos + pat.len();
            let rest = &text[digits_start..];
            let end = rest
                .find(|c: char| !c.is_ascii_digit())
                .unwrap_or(rest.len());
            if end > 0 && end <= 8 {
                return Some(format!("M{}", &rest[..end]));
            }
        }
    }
    None
}

fn extract_bvid_token(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i + 12 <= bytes.len() {
        if bytes[i] == b'B' && bytes[i + 1] == b'V' && bytes[i + 2] == b'1' {
            let left_ok = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
            let candidate = &bytes[i..i + 12];
            let body_ok = candidate.iter().all(|b| b.is_ascii_alphanumeric());
            let right_ok = i + 12 == bytes.len() || !bytes[i + 12].is_ascii_alphanumeric();
            if left_ok && body_ok && right_ok {
                if let Ok(s) = std::str::from_utf8(candidate) {
                    return Some(s.to_string());
                }
            }
        }
        i += 1;
    }
    None
}

fn extract_bili_page_param(text: &str) -> Option<u32> {
    for pat in ["?p=", "&p="] {
        if let Some(pos) = text.find(pat) {
            let rest = &text[pos + pat.len()..];
            let end = rest
                .find(|c: char| !c.is_ascii_digit())
                .unwrap_or(rest.len());
            if end > 0 {
                if let Ok(n) = rest[..end].parse::<u32>() {
                    if (1..=500).contains(&n) {
                        return Some(n);
                    }
                }
            }
        }
    }
    None
}

pub(super) fn looks_like_mp4_or_video(bytes: &[u8]) -> bool {
    if bytes.len() < 12 {
        return false;
    }
    &bytes[4..8] == b"ftyp"
        || bytes.starts_with(b"FLV")
        || bytes.starts_with(&[0x1A, 0x45, 0xDF, 0xA3])
        || (bytes.starts_with(b"RIFF") && &bytes[8..12] == b"AVI ")
}

pub fn max_media_seq_in_text(text: &str) -> u64 {
    let mut best = 0u64;
    let mut rest = text;
    while let Some(pos) = rest.find("[媒体#M") {
        let after = &rest[pos + "[媒体#M".len()..];
        let digits_len = after.bytes().take_while(|b| b.is_ascii_digit()).count();
        if digits_len > 0 {
            if let Ok(num) = after[..digits_len].parse::<u64>() {
                best = best.max(num);
            }
            rest = &after[digits_len..];
        } else {
            rest = after;
        }
    }
    best
}

pub fn format_video_duration(secs: u64) -> String {
    if secs >= 3600 {
        let h = secs / 3600;
        let m = (secs % 3600) / 60;
        let s = secs % 60;
        format!("{h}小时{m}分{s}秒")
    } else if secs >= 60 {
        let m = secs / 60;
        let s = secs % 60;
        format!("{m}分{s}秒")
    } else {
        format!("{secs}秒")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_respects_bvid_case_and_none_eq_page_1() {
        let reg = MediaRegistry::new();
        let m1 = reg.register(
            "g1",
            MediaTarget::Bilibili {
                bvid: "BV1AbCdEfGh1".to_string(),
                page: None,
                meta: None,
            },
            100,
        );
        let m1_dup = reg.register(
            "g1",
            MediaTarget::Bilibili {
                bvid: "BV1AbCdEfGh1".to_string(),
                page: Some(1),
                meta: None,
            },
            105,
        );
        let m2 = reg.register(
            "g1",
            MediaTarget::Bilibili {
                bvid: "BV1abcdefgh1".to_string(),
                page: Some(1),
                meta: None,
            },
            110,
        );
        assert_eq!(m1, m1_dup);
        assert_ne!(m1, m2);
        assert!(reg.find("g1", "[媒体#M1]").is_some());
        // ref_ts < registered_ts 不应误捞未来视频
        assert!(reg.latest_within("g1", 90, 60).is_none());
        // 显式按 ?p=2 查分 P 时绝不误返回 P1
        assert!(reg.find("g1", "BV1AbCdEfGh1?p=2").is_none());
        assert_eq!(reg.find("g1", "BV1AbCdEfGh1?p=1").unwrap().media_id, m1);
        let m3 = reg.register(
            "g1",
            MediaTarget::Bilibili {
                bvid: "BV1AbCdEfGh1".to_string(),
                page: Some(2),
                meta: None,
            },
            120,
        );
        assert_eq!(reg.find("g1", "BV1AbCdEfGh1?p=2").unwrap().media_id, m3);
    }

    #[test]
    fn seed_min_seq_and_max_media_seq_prevent_restart_collision() {
        assert_eq!(max_media_seq_in_text("普通文本无编号"), 0);
        assert_eq!(max_media_seq_in_text("看看 [媒体#M3] 再对比 [媒体#M12]"), 12);
        let reg = MediaRegistry::new();
        reg.seed_min_seq("group_1", 12);
        let next = reg.register(
            "group_1",
            MediaTarget::Bilibili {
                bvid: "BV1RestartNew1".to_string(),
                page: Some(1),
                meta: None,
            },
            200,
        );
        assert_eq!(next, "M13");
        assert!(reg.find("group_1", "M1").is_none());
    }
}
