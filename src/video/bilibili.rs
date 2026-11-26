use super::registry::{extract_bili_ref, BiliRef, BiliVideoMeta};
use crate::media::{base64_encode, sniff_image_mime};
use crate::net::{read_bytes_limited, read_text_strict_limited, SafeHttpClient};
use crate::util::{lock_unpoisoned, truncate_chars};
use reqwest::header::{HeaderMap, HeaderValue, ACCEPT_LANGUAGE, COOKIE, REFERER};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::{Arc, Mutex as StdMutex};
use tokio::sync::Mutex as AsyncMutex;

const BILI_COOKIE_TTL_SECS: i64 = 6 * 3600;
const BILI_API_JSON_MAX_BYTES: usize = 2 * 1024 * 1024;

#[derive(Clone)]
pub(super) struct BiliClient {
    pub(super) api_http: SafeHttpClient,
    pub(super) media_http: SafeHttpClient,
    pub(super) home_url: String,
    pub(super) api_base: String,
    cookie_state: Arc<AsyncMutex<Option<(String, i64)>>>,
    meta_cache: Arc<StdMutex<HashMap<String, (BiliVideoMeta, i64)>>>,
}

impl BiliClient {
    pub(super) fn new(
        api_http: SafeHttpClient,
        media_http: SafeHttpClient,
        home_url: String,
        api_base: String,
    ) -> Self {
        Self {
            api_http,
            media_http,
            home_url,
            api_base,
            cookie_state: Arc::new(AsyncMutex::new(None)),
            meta_cache: Arc::new(StdMutex::new(HashMap::new())),
        }
    }

    pub(super) async fn resolve_meta(&self, bref: &BiliRef, now_ts: i64) -> Option<BiliVideoMeta> {
        let (bvid, page) = match bref {
            BiliRef::Bvid { bvid, page } => (bvid.clone(), *page),
            BiliRef::ShortUrl(short_url) => self.resolve_b23_short_url(short_url).await?,
        };
        let cache_key = format!("{}:{}", bvid, page.unwrap_or(1));
        {
            let guard = lock_unpoisoned(&self.meta_cache);
            if let Some((meta, ts)) = guard.get(&cache_key) {
                if now_ts.saturating_sub(*ts) <= 3600 {
                    return Some(meta.clone());
                }
            }
        }

        let meta = self.fetch_view_meta(&bvid, page, now_ts).await.ok()?;
        {
            let mut guard = lock_unpoisoned(&self.meta_cache);
            if guard.len() > 256 {
                // 淘汰最老一半而非全量 clear()，避免缓存雪崩
                let mut entries: Vec<(String, i64)> =
                    guard.iter().map(|(k, (_, ts))| (k.clone(), *ts)).collect();
                entries.sort_by_key(|(_, ts)| *ts);
                let drop_count = entries.len() / 2;
                for (k, _) in entries.into_iter().take(drop_count) {
                    guard.remove(&k);
                }
            }
            guard.insert(cache_key, (meta.clone(), now_ts));
        }
        Some(meta)
    }

    /// 异步锁保护下的访客 Cookie 获取：杜绝并发惊群，并在 412 强制刷新失败时清空坏 Cookie。
    async fn ensure_cookie(&self, now_ts: i64, force_refresh: bool) -> String {
        let mut guard = self.cookie_state.lock().await;
        if !force_refresh {
            if let Some((ck, ts)) = guard.as_ref() {
                if !ck.is_empty() && now_ts.saturating_sub(*ts) < BILI_COOKIE_TTL_SECS {
                    return ck.clone();
                }
            }
        }

        let mut pairs: Vec<String> = Vec::new();
        let spi_url = format!("{}/x/frontend/finger/spi", self.api_base);
        let mut spi_headers = HeaderMap::new();
        spi_headers.insert(REFERER, HeaderValue::from_static("https://www.bilibili.com/"));
        spi_headers.insert(ACCEPT_LANGUAGE, HeaderValue::from_static("zh-CN,zh;q=0.9"));

        if let Ok((resp, _)) = self
            .api_http
            .get_with_safe_redirects(&spi_url, 2, Some(&spi_headers))
            .await
        {
            if resp.status().is_success() {
                if let Ok(raw) = read_text_strict_limited(resp, 256 * 1024).await {
                    if let Ok(val) = serde_json::from_str::<Value>(&raw) {
                        if let Some(d) = val.get("data") {
                            if let Some(b3) = d.get("b_3").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
                                pairs.push(format!("buvid3={b3}"));
                            }
                            if let Some(b4) = d.get("b_4").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
                                pairs.push(format!("buvid4={b4}"));
                            }
                        }
                    }
                }
            }
        }

        if pairs.is_empty() {
            if let Ok((resp, _)) = self
                .api_http
                .get_with_safe_redirects(&self.home_url, 2, Some(&spi_headers))
                .await
            {
                for val in resp.headers().get_all(reqwest::header::SET_COOKIE) {
                    if let Ok(s) = val.to_str() {
                        if let Some(nv) = s.split(';').next() {
                            let clean = nv.trim();
                            if !clean.is_empty() && clean.contains('=') {
                                pairs.push(clean.to_string());
                            }
                        }
                    }
                }
            }
        }

        let cookie_str = pairs.join("; ");
        if !cookie_str.is_empty() {
            *guard = Some((cookie_str.clone(), now_ts));
        } else if force_refresh {
            *guard = None;
        }
        cookie_str
    }

    async fn get_json(&self, url: &str, referer: &str, now_ts: i64) -> Result<Value, String> {
        for attempt in 0..2 {
            let cookie = self.ensure_cookie(now_ts, attempt == 1).await;
            let mut headers = HeaderMap::new();
            if let Ok(rv) = HeaderValue::from_str(referer) {
                headers.insert(REFERER, rv);
            }
            headers.insert(ACCEPT_LANGUAGE, HeaderValue::from_static("zh-CN,zh;q=0.9"));
            if !cookie.is_empty() {
                if let Ok(cv) = HeaderValue::from_str(&cookie) {
                    headers.insert(COOKIE, cv);
                }
            }
            let (resp, _) = self
                .api_http
                .get_with_safe_redirects(url, 2, Some(&headers))
                .await
                .map_err(|e| format!("请求 B 站接口失败: {e}"))?;
            if resp.status().as_u16() == 412 && attempt == 0 {
                continue;
            }
            if !resp.status().is_success() {
                return Err(format!("B 站接口返回 HTTP {}", resp.status().as_u16()));
            }
            let raw = read_text_strict_limited(resp, BILI_API_JSON_MAX_BYTES)
                .await
                .map_err(|e| format!("读取 B 站响应失败: {e}"))?;
            return serde_json::from_str::<Value>(&raw)
                .map_err(|e| format!("解析 B 站 JSON 失败: {e}"));
        }
        Err("B 站接口连续返回 412".to_string())
    }

    /// 最多支持 3 跳 `b23.tv` 链式重定向解析，且全程经由 `SafeHttpClient` 防 SSRF
    async fn resolve_b23_short_url(&self, short_url: &str) -> Option<(String, Option<u32>)> {
        let mut current = short_url.to_string();
        for _ in 0..3 {
            let parsed = crate::net::parse_and_validate_http_url(&current, self.media_http.allow_local()).ok()?;
            let resp = self.media_http.raw().get(parsed.clone()).send().await.ok()?;
            let loc = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())?;
            let next_url = parsed.join(loc).ok()?;
            match extract_bili_ref(next_url.as_str()) {
                Some(BiliRef::Bvid { bvid, page }) => return Some((bvid, page)),
                Some(BiliRef::ShortUrl(next_short)) => {
                    current = next_short;
                }
                None => return None,
            }
        }
        None
    }

    pub(super) async fn fetch_view_meta(
        &self,
        bvid: &str,
        page: Option<u32>,
        now_ts: i64,
    ) -> Result<BiliVideoMeta, String> {
        let url = format!("{}/x/web-interface/view?bvid={bvid}", self.api_base);
        let val = self.get_json(&url, "https://www.bilibili.com/", now_ts).await?;
        let code = val.get("code").and_then(|v| v.as_i64()).unwrap_or(-1);
        if code != 0 {
            let msg = val.get("message").and_then(|v| v.as_str()).unwrap_or("unknown");
            return Err(format!("B 站 view 接口错误 code={code}: {msg}"));
        }
        let data = val.get("data").ok_or("B 站 view 缺少 data 字段")?;
        let req_page = page.unwrap_or(1).max(1);
        let mut cid = data.get("cid").and_then(|v| v.as_u64()).unwrap_or(0);
        let mut dur = data.get("duration").and_then(|v| v.as_u64()).unwrap_or(0);
        if let Some(pages) = data.get("pages").and_then(|v| v.as_array()) {
            if let Some(p_obj) = pages
                .iter()
                .find(|p| p.get("page").and_then(|v| v.as_u64()) == Some(req_page as u64))
            {
                if let Some(p_cid) = p_obj.get("cid").and_then(|v| v.as_u64()) {
                    cid = p_cid;
                }
                if let Some(p_dur) = p_obj.get("duration").and_then(|v| v.as_u64()) {
                    if p_dur > 0 {
                        dur = p_dur;
                    }
                }
            }
        }
        if cid == 0 {
            return Err("B 站视频缺少有效 cid".to_string());
        }
        Ok(BiliVideoMeta {
            bvid: bvid.to_string(),
            cid,
            page: req_page,
            title: data.get("title").and_then(|v| v.as_str()).unwrap_or("").trim().to_string(),
            owner_name: data
                .pointer("/owner/name")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string(),
            tname: data.get("tname").and_then(|v| v.as_str()).unwrap_or("").trim().to_string(),
            duration_secs: dur,
            desc: truncate_chars(
                data.get("desc").and_then(|v| v.as_str()).unwrap_or("").replace('\n', " ").trim(),
                260,
            ),
        })
    }

    pub(super) async fn fetch_mp4_bytes(
        &self,
        bvid: &str,
        cid: u64,
        max_bytes: usize,
        now_ts: i64,
    ) -> Result<Vec<u8>, String> {
        let url = format!(
            "{}/x/player/playurl?bvid={bvid}&cid={cid}&qn=16&fnval=1&platform=html5",
            self.api_base
        );
        let referer = format!("https://www.bilibili.com/video/{bvid}");
        let val = self.get_json(&url, &referer, now_ts).await?;
        check_bili_code(&val, "playurl(MP4)")?;
        let d0 = val
            .pointer("/data/durl/0")
            .ok_or("B 站 playurl 未返回可用 MP4 流")?;
        let size = d0.get("size").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
        if size > max_bytes {
            return Err(format!(
                "MP4 体积 {:.1}MB 超过当前档位上限 {:.1}MB",
                size as f64 / 1_048_576.0,
                max_bytes as f64 / 1_048_576.0
            ));
        }
        let stream_url = d0
            .get("url")
            .and_then(|v| v.as_str())
            .filter(|s| s.starts_with("http://") || s.starts_with("https://"))
            .ok_or("B 站 playurl 缺少有效流地址")?;
        download_media_binary(&self.media_http, stream_url, Some("https://www.bilibili.com/"), max_bytes)
            .await
    }

    pub(super) async fn fetch_dash_audio_bytes(
        &self,
        bvid: &str,
        cid: u64,
        max_bytes: usize,
        now_ts: i64,
    ) -> Result<Vec<u8>, String> {
        let url = format!(
            "{}/x/player/playurl?bvid={bvid}&cid={cid}&fnval=16&fourk=0",
            self.api_base
        );
        let referer = format!("https://www.bilibili.com/video/{bvid}");
        let val = self.get_json(&url, &referer, now_ts).await?;
        check_bili_code(&val, "playurl(DASH)")?;
        let audios = val
            .pointer("/data/dash/audio")
            .and_then(|a| a.as_array())
            .ok_or("B 站 DASH 未返回纯音轨列表")?;
        let best = audios
            .iter()
            .min_by_key(|a| a.get("bandwidth").and_then(|v| v.as_u64()).unwrap_or(u64::MAX))
            .ok_or("B 站 DASH 纯音轨为空")?;
        let stream_url = best
            .get("baseUrl")
            .or_else(|| best.get("base_url"))
            .and_then(|v| v.as_str())
            .filter(|s| s.starts_with("http://") || s.starts_with("https://"))
            .ok_or("B 站 DASH 纯音轨缺少下载地址")?;
        download_media_binary(&self.media_http, stream_url, Some("https://www.bilibili.com/"), max_bytes)
            .await
    }

    pub(super) async fn fetch_videoshot_sprites(
        &self,
        bvid: &str,
        cid: u64,
        now_ts: i64,
    ) -> Vec<String> {
        let url = format!("{}/x/player/videoshot?bvid={bvid}&cid={cid}&index=1", self.api_base);
        let referer = format!("https://www.bilibili.com/video/{bvid}");
        let Ok(val) = self.get_json(&url, &referer, now_ts).await else {
            return Vec::new();
        };
        if check_bili_code(&val, "videoshot").is_err() {
            return Vec::new();
        }
        let Some(images) = val.pointer("/data/image").and_then(|a| a.as_array()) else {
            return Vec::new();
        };
        let urls: Vec<String> = images
            .iter()
            .filter_map(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| if s.starts_with("//") { format!("https:{s}") } else { s.to_string() })
            .filter(|u| u.starts_with("http://") || u.starts_with("https://"))
            .collect();
        if urls.is_empty() {
            return Vec::new();
        }

        let picked_indices: Vec<usize> = match urls.len() {
            1 => vec![0],
            2 => vec![0, 1],
            n => vec![0, (n * 2 / 3).min(n - 1)],
        };

        let mut out = Vec::with_capacity(picked_indices.len());
        for idx in picked_indices {
            if let Ok(bytes) = download_media_binary(
                &self.media_http,
                &urls[idx],
                Some("https://www.bilibili.com/"),
                2 * 1024 * 1024,
            )
            .await
            {
                if let Some(mime) = sniff_image_mime(&bytes) {
                    out.push(format!("data:{mime};base64,{}", base64_encode(&bytes)));
                }
            }
        }
        out
    }
}

fn check_bili_code(val: &Value, label: &str) -> Result<(), String> {
    let code = val.get("code").and_then(|v| v.as_i64()).unwrap_or(0);
    if code != 0 {
        let msg = val.get("message").and_then(|v| v.as_str()).unwrap_or("unknown");
        return Err(format!("B 站 {label} 错误 code={code}: {msg}"));
    }
    Ok(())
}

pub(super) async fn download_media_binary(
    http: &SafeHttpClient,
    url: &str,
    referer: Option<&str>,
    max_bytes: usize,
) -> Result<Vec<u8>, String> {
    let mut headers = HeaderMap::new();
    if let Some(rf) = referer {
        if let Ok(val) = HeaderValue::from_str(rf) {
            headers.insert(REFERER, val);
        }
    }
    let (resp, _) = http
        .get_with_safe_redirects(url, 3, if headers.is_empty() { None } else { Some(&headers) })
        .await
        .map_err(|e| format!("拉取媒体流失败: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("媒体流返回 HTTP {}", resp.status().as_u16()));
    }
    let bytes = read_bytes_limited(resp, max_bytes)
        .await
        .map_err(|e| format!("读取媒体流失败: {e}"))?;
    if bytes.is_empty() {
        return Err("拉取到的媒体流为空".to_string());
    }
    Ok(bytes)
}
