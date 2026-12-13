mod bilibili;
mod omni;
mod qq;
mod registry;

pub use registry::{
    extract_bili_ref, extract_media_id_token, format_video_duration, max_media_seq_in_text,
    BiliRef, BiliVideoMeta, MediaRegistry, MediaTarget, RegisteredMedia, VideoInspectOutput,
};

use crate::config::BridgeConfig;
use crate::models::VcpUsage;
use crate::net::{NetError, SafeHttpClient};
use crate::store::Store;
use bilibili::BiliClient;
use omni::{build_omni_audio_prompt, build_omni_video_prompt, OmniClient};
use qq::download_qq_video_bytes;
use registry::qq_video_cache_key;
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;
use tracing::{info, warn};

const VIDEO_CACHE_TTL_SECS: i64 = 7 * 86_400;
const SHORT_VIDEO_FULL_AV_MAX_SECS: u64 = 180;
const MID_VIDEO_SPARSE_AV_MAX_SECS: u64 = 480;
const BROWSER_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

/// RAII 视频日配额守卫：若未显式 `commit()`（如中途报错或任务被取消），自动退还预占额度。
struct VideoQuotaGuard<'a> {
    store: Option<&'a Store>,
    reserve_ts: i64,
    active: bool,
}

impl<'a> VideoQuotaGuard<'a> {
    fn new(store: Option<&'a Store>, reserve_ts: i64, active: bool) -> Self {
        Self {
            store,
            reserve_ts,
            active,
        }
    }

    fn commit(&mut self) {
        self.active = false;
    }
}

impl Drop for VideoQuotaGuard<'_> {
    fn drop(&mut self) {
        if self.active {
            if let Some(st) = self.store {
                let _ = st.refund_video_slot(self.reserve_ts);
            }
        }
    }
}

/// 统一多模态媒体（视频/音频）桥接客户端：
/// - 全程收口 `SafeHttpClient`（防 SSRF + 有界下载）；
/// - 拿 `download_sem` 后二次复查 SQLite 缓存杜绝并发双扣配额；
/// - 上传完成立即释放 `download_sem`，不让 70s Omni 推理阻塞其他会话拉流；
/// - `focus_hint` 缓存防串味：仅通用无 focus 摘要读写 7 天全局缓存，带特定 focus 独立调用 Omni。
#[derive(Clone)]
pub struct VideoRelayClient {
    bili: BiliClient,
    omni: OmniClient,
    media_http: SafeHttpClient,
    max_bytes: usize,
    max_duration_secs: u64,
    daily_limit: u64,
    registry: MediaRegistry,
    download_sem: Arc<Semaphore>,
}

impl VideoRelayClient {
    pub fn from_config(cfg: &BridgeConfig) -> Result<Option<Self>, NetError> {
        if !cfg.enable_video {
            return Ok(None);
        }
        let omni_model = cfg.vcp_omni_agent.trim().to_string();
        if omni_model.is_empty() || cfg.vcp_group_api_key.trim().is_empty() {
            return Ok(None);
        }
        let api_http = SafeHttpClient::new_endpoint(
            Duration::from_secs(75),
            Duration::from_secs(5),
            Some(BROWSER_UA),
        )?;
        let media_http = SafeHttpClient::new_with_local_policy(
            Duration::from_secs(45),
            Duration::from_secs(5),
            cfg.allow_local_fetch_for_tests,
            Some(BROWSER_UA),
        )?;

        let bili = BiliClient::new(
            api_http.clone(),
            media_http.clone(),
            "https://www.bilibili.com/".to_string(),
            "https://api.bilibili.com".to_string(),
        );
        let omni = OmniClient {
            http: api_http,
            base_url: cfg.vcp_group_base_url.trim().trim_end_matches('/').to_string(),
            api_key: cfg.vcp_group_api_key.trim().to_string(),
            uploads_endpoint: cfg.dashscope_uploads_endpoint.trim().to_string(),
            model: omni_model,
        };

        Ok(Some(Self {
            bili,
            omni,
            media_http,
            max_bytes: cfg.video_max_bytes.max(1_048_576),
            max_duration_secs: cfg.video_max_duration_secs.max(60),
            daily_limit: cfg.video_daily_limit,
            registry: MediaRegistry::new(),
            download_sem: Arc::new(Semaphore::new(1)),
        }))
    }

    pub fn with_test_bili_endpoints(
        mut self,
        bili_home_url: impl Into<String>,
        bili_api_base: impl Into<String>,
    ) -> Self {
        let local_media = SafeHttpClient::new_endpoint(
            Duration::from_secs(45),
            Duration::from_secs(5),
            Some(BROWSER_UA),
        )
        .unwrap_or_else(|_| self.media_http.clone());
        self.media_http = local_media.clone();
        self.bili = BiliClient::new(
            self.omni.http.clone(),
            local_media,
            bili_home_url.into(),
            bili_api_base.into().trim_end_matches('/').to_string(),
        );
        self
    }

    pub fn registry(&self) -> &MediaRegistry {
        &self.registry
    }

    pub async fn resolve_bili_meta(&self, bref: &BiliRef, now_ts: i64) -> Option<BiliVideoMeta> {
        self.bili.resolve_meta(bref, now_ts).await
    }

    pub async fn inspect_media(
        &self,
        scope: &str,
        media_ref: &str,
        focus_hint: Option<&str>,
        store: Option<&Store>,
        now_ts: i64,
    ) -> Result<VideoInspectOutput, String> {
        let t0 = Instant::now();
        let reg = match self.registry.find(scope, media_ref) {
            Some(found) => found,
            None => {
                if let Some(bref) = extract_bili_ref(media_ref) {
                    let meta = self.resolve_bili_meta(&bref, now_ts).await;
                    let (bvid, page) = match (&bref, &meta) {
                        (_, Some(m)) => (m.bvid.clone(), Some(m.page)),
                        (BiliRef::Bvid { bvid, page }, None) => (bvid.clone(), *page),
                        (BiliRef::ShortUrl(_), None) => {
                            return Err("无法解析该 B 站短链，请检查链接是否有效".to_string());
                        }
                    };
                    let mid = self.registry.register(
                        scope,
                        MediaTarget::Bilibili { bvid: bvid.clone(), page, meta: meta.clone() },
                        now_ts,
                    );
                    RegisteredMedia {
                        media_id: mid,
                        target: MediaTarget::Bilibili { bvid, page, meta },
                        registered_ts: now_ts,
                    }
                } else {
                    return Err(format!(
                        "未找到媒体编号 `{media_ref}`，请传入上下文里 `[媒体#M...]` 的准确编号或完整 B 站 BV 号"
                    ));
                }
            }
        };

        let clean_focus = focus_hint.map(str::trim).filter(|s| !s.is_empty());
        match reg.target {
            MediaTarget::Bilibili { bvid, page, meta } => {
                self.inspect_bilibili(&reg.media_id, &bvid, page, meta, clean_focus, store, now_ts, t0)
                    .await
            }
            MediaTarget::QqVideo { url, file } => {
                self.inspect_qq_video(&reg.media_id, url.as_deref(), file.as_deref(), clean_focus, store, now_ts, t0)
                    .await
            }
            MediaTarget::QqVoice { .. } => {
                Err("该条目为 QQ 语音原声，请通过工具层拉取音频后听辨".to_string())
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn inspect_bilibili(
        &self,
        media_id: &str,
        bvid: &str,
        page: Option<u32>,
        cached_meta: Option<BiliVideoMeta>,
        focus_hint: Option<&str>,
        store: Option<&Store>,
        now_ts: i64,
        t0: Instant,
    ) -> Result<VideoInspectOutput, String> {
        let meta = match cached_meta {
            Some(m) => m,
            None => self.bili.fetch_view_meta(bvid, page, now_ts).await?,
        };
        let cache_key = format!("bili:{}:{}", meta.bvid, meta.cid);
        let allow_global_cache = focus_hint.is_none();

        if allow_global_cache {
            if let Some(hit) = lookup_video_cache(store, &cache_key, now_ts) {
                return Ok(build_cached_output(media_id, hit.summary, t0));
            }
        }

        if meta.duration_secs > self.max_duration_secs {
            let fallback = format!(
                "【视频元数据说明（超长录播，超出 {} 分钟自动听看上限）】\n{}\n（提示：该视频时长过长，当前仅提供官方标题、UP主与简介供参考，切勿编造具体画面或逐字台词。）",
                self.max_duration_secs / 60,
                meta.format_metadata_block()
            );
            return Ok(VideoInspectOutput {
                media_id: media_id.to_string(),
                mode: "bili_metadata_only",
                from_cache: false,
                formatted_text: fallback,
                usage: VcpUsage::default(),
                latency_ms: t0.elapsed().as_secs_f64() * 1000.0,
            });
        }

        // 先获取下载互斥信号量，再二次复查缓存（杜绝同视频并发穿透双扣配额！）
        let dl_permit = self
            .download_sem
            .acquire()
            .await
            .map_err(|_| "视频并发信号量异常关闭".to_string())?;
        if allow_global_cache {
            if let Some(hit) = lookup_video_cache(store, &cache_key, now_ts) {
                drop(dl_permit);
                return Ok(build_cached_output(media_id, hit.summary, t0));
            }
        }

        let mut quota_guard = reserve_quota_fail_closed(store, self.daily_limit, now_ts)?;
        if quota_guard.is_none() {
            drop(dl_permit);
            let fallback = format!(
                "【今日视频音画分析次数已达上限，以下为 B 站官方元数据】\n{}\n（提示：请仅基于上方元数据回答，切勿脑补未看过的画面与台词。）",
                meta.format_metadata_block()
            );
            return Ok(VideoInspectOutput {
                media_id: media_id.to_string(),
                mode: "bili_quota_fallback",
                from_cache: false,
                formatted_text: fallback,
                usage: VcpUsage::default(),
                latency_ms: t0.elapsed().as_secs_f64() * 1000.0,
            });
        }

        // 在持 dl_permit 期间完成下载与 OSS 上传，随即立刻释放 dl_permit 再做 70s Omni 推理！
        let prepared = self.download_and_upload_bili(&meta, focus_hint, now_ts).await;
        drop(dl_permit);

        let (mode, content_parts) = match prepared {
            Ok(p) => p,
            Err(err) => {
                warn!(bvid = %meta.bvid, error = %err, "B 站音画拉取/上传失败，自动降级为官方元数据");
                let fallback = format!(
                    "【B 站视频流拉取受限，已降级为官方元数据参考】\n{}\n（原因：{}；请仅基于元数据回复，切勿编造画面与台词。）",
                    meta.format_metadata_block(),
                    err
                );
                return Ok(VideoInspectOutput {
                    media_id: media_id.to_string(),
                    mode: "bili_metadata_fallback",
                    from_cache: false,
                    formatted_text: fallback,
                    usage: VcpUsage::default(),
                    latency_ms: t0.elapsed().as_secs_f64() * 1000.0,
                });
            }
        };

        let (raw_notes, usage) = match self.omni.call_omni(content_parts).await {
            Ok(res) => res,
            Err(err) => {
                warn!(bvid = %meta.bvid, error = %err, "Omni 音画分析失败，已退还配额并降级元数据");
                let fallback = format!(
                    "【B 站视频音画分析暂不可用，以下为官方元数据参考】\n{}\n（原因：{}；请仅基于元数据回复，切勿编造画面与台词。）",
                    meta.format_metadata_block(),
                    err
                );
                return Ok(VideoInspectOutput {
                    media_id: media_id.to_string(),
                    mode: "bili_metadata_fallback",
                    from_cache: false,
                    formatted_text: fallback,
                    usage: VcpUsage::default(),
                    latency_ms: t0.elapsed().as_secs_f64() * 1000.0,
                });
            }
        };

        if let Some(ref mut g) = quota_guard {
            g.commit();
        }
        let mode_label = match mode {
            "bili_video_fps1" => "完整音画速记（含画面+人声+字幕）",
            "bili_video_fps05" => "中片音画速记（含关键画面+完整人声）",
            "bili_audio_videoshot" => "长视频听画速记（完整音轨+官方关键帧雪碧图）",
            _ => "长视频纯音轨听记（完整语音内容，无画面细节）",
        };
        let cache_body = format!(
            "【B站视频 {} · {mode_label}】\n标题：{}（UP：{}，时长：{}）\n{}",
            meta.bvid,
            meta.title,
            meta.owner_name,
            format_video_duration(meta.duration_secs),
            raw_notes.trim()
        );
        let formatted = rebind_cached_media_id(media_id, &cache_body);
        if allow_global_cache {
            if let Some(st) = store {
                let _ = st.upsert_cached_video_note(&cache_key, &meta.title, &cache_body, now_ts);
            }
        }
        let latency_ms = t0.elapsed().as_secs_f64() * 1000.0;
        info!(
            media_id = media_id,
            bvid = %meta.bvid,
            mode = mode,
            focus = focus_hint.is_some(),
            in_tokens = usage.input_tokens,
            out_tokens = usage.output_tokens,
            elapsed_ms = format!("{:.0}", latency_ms),
            "B 站视频 Omni 音画分析完成"
        );
        Ok(VideoInspectOutput {
            media_id: media_id.to_string(),
            mode,
            from_cache: false,
            formatted_text: formatted,
            usage,
            latency_ms,
        })
    }

    async fn download_and_upload_bili(
        &self,
        meta: &BiliVideoMeta,
        focus_hint: Option<&str>,
        now_ts: i64,
    ) -> Result<(&'static str, Value), String> {
        if meta.duration_secs <= MID_VIDEO_SPARSE_AV_MAX_SECS {
            let (mode, fps, cap_bytes) = if meta.duration_secs <= SHORT_VIDEO_FULL_AV_MAX_SECS {
                ("bili_video_fps1", 1.0_f64, self.max_bytes.min(25 * 1024 * 1024))
            } else {
                ("bili_video_fps05", 0.5_f64, self.max_bytes.min(35 * 1024 * 1024))
            };
            match self.bili.fetch_mp4_bytes(&meta.bvid, meta.cid, cap_bytes, now_ts).await {
                Ok(mp4_bytes) => {
                    let oss_uri = self
                        .omni
                        .upload_temp_oss(&format!("{}.mp4", meta.bvid), "video/mp4", mp4_bytes)
                        .await?;
                    let prompt = build_omni_video_prompt(Some(meta), focus_hint);
                    let parts = json!([
                        { "type": "video_url", "video_url": { "url": oss_uri }, "fps": fps },
                        { "type": "text", "text": prompt }
                    ]);
                    return Ok((mode, parts));
                }
                Err(mp4_err) => {
                    warn!(bvid = %meta.bvid, error = %mp4_err, "MP4 拉取受限，自动降级为 DASH 纯音轨 + 雪碧图");
                }
            }
        }

        let (audio_res, sprites) = tokio::join!(
            self.bili.fetch_dash_audio_bytes(&meta.bvid, meta.cid, self.max_bytes, now_ts),
            self.bili.fetch_videoshot_sprites(&meta.bvid, meta.cid, now_ts)
        );
        let audio_bytes = audio_res?;
        let oss_uri = self
            .omni
            .upload_temp_oss(&format!("{}.m4a", meta.bvid), "audio/mp4", audio_bytes)
            .await?;
        let prompt = build_omni_audio_prompt(meta, focus_hint, sprites.len());
        let mode = if sprites.is_empty() {
            "bili_audio_only"
        } else {
            "bili_audio_videoshot"
        };
        let mut parts_vec = vec![json!({
            "type": "input_audio",
            "input_audio": { "data": oss_uri, "format": "m4a" }
        })];
        for sprite_uri in sprites {
            parts_vec.push(json!({
                "type": "image_url",
                "image_url": { "url": sprite_uri }
            }));
        }
        parts_vec.push(json!({ "type": "text", "text": prompt }));
        Ok((mode, Value::Array(parts_vec)))
    }

    #[allow(clippy::too_many_arguments)]
    async fn inspect_qq_video(
        &self,
        media_id: &str,
        url: Option<&str>,
        file: Option<&str>,
        focus_hint: Option<&str>,
        store: Option<&Store>,
        now_ts: i64,
        t0: Instant,
    ) -> Result<VideoInspectOutput, String> {
        let Some(raw_url) = url.filter(|s| s.starts_with("http://") || s.starts_with("https://")) else {
            return Err("该 QQ 视频未附带可下载链接，暂时无法读取画面与声音".to_string());
        };
        let cache_key = qq_video_cache_key(Some(raw_url), file);
        let allow_global_cache = focus_hint.is_none() && cache_key.is_some();

        if allow_global_cache {
            if let Some(ck) = cache_key.as_deref() {
                if let Some(hit) = lookup_video_cache(store, ck, now_ts) {
                    return Ok(build_cached_output(media_id, hit.summary, t0));
                }
            }
        }

        let dl_permit = self
            .download_sem
            .acquire()
            .await
            .map_err(|_| "视频并发信号量异常关闭".to_string())?;
        if allow_global_cache {
            if let Some(ck) = cache_key.as_deref() {
                if let Some(hit) = lookup_video_cache(store, ck, now_ts) {
                    drop(dl_permit);
                    return Ok(build_cached_output(media_id, hit.summary, t0));
                }
            }
        }

        let mut quota_guard = reserve_quota_fail_closed(store, self.daily_limit, now_ts)?;
        if quota_guard.is_none() {
            drop(dl_permit);
            return Err("今日视频音画分析额度已用完，暂时无法查看新的 QQ 视频".to_string());
        }

        let video_bytes = download_qq_video_bytes(&self.media_http, raw_url, self.max_bytes).await?;
        let oss_uri = self
            .omni
            .upload_temp_oss("qq_video.mp4", "video/mp4", video_bytes)
            .await?;
        drop(dl_permit);

        let prompt = build_omni_video_prompt(None, focus_hint);
        let parts = json!([
            { "type": "video_url", "video_url": { "url": oss_uri }, "fps": 1.0 },
            { "type": "text", "text": prompt }
        ]);
        let (raw_notes, usage) = self.omni.call_omni(parts).await?;
        if let Some(ref mut g) = quota_guard {
            g.commit();
        }
        let cache_body = format!("【QQ视频 · 完整音画速记】\n{}", raw_notes.trim());
        let formatted = rebind_cached_media_id(media_id, &cache_body);
        if allow_global_cache {
            if let Some(ck) = cache_key.as_deref() {
                if let Some(st) = store {
                    let _ = st.upsert_cached_video_note(ck, "QQ视频", &cache_body, now_ts);
                }
            }
        }
        let latency_ms = t0.elapsed().as_secs_f64() * 1000.0;
        info!(
            media_id = media_id,
            in_tokens = usage.input_tokens,
            out_tokens = usage.output_tokens,
            elapsed_ms = format!("{:.0}", latency_ms),
            "QQ 视频 Omni 音画分析完成"
        );
        Ok(VideoInspectOutput {
            media_id: media_id.to_string(),
            mode: "qq_video_fps1",
            from_cache: false,
            formatted_text: formatted,
            usage,
            latency_ms,
        })
    }
}

fn lookup_video_cache(
    store: Option<&Store>,
    cache_key: &str,
    now_ts: i64,
) -> Option<crate::store::CachedVideoNote> {
    store.and_then(|st| st.get_cached_video_note(cache_key, now_ts, VIDEO_CACHE_TTL_SECS).ok().flatten())
}

fn build_cached_output(media_id: &str, summary: String, t0: Instant) -> VideoInspectOutput {
    VideoInspectOutput {
        media_id: media_id.to_string(),
        mode: "cache",
        from_cache: true,
        formatted_text: rebind_cached_media_id(media_id, &summary),
        usage: VcpUsage::default(),
        latency_ms: t0.elapsed().as_secs_f64() * 1000.0,
    }
}

/// 将全局跨群视频缓存正文按本次会话真实的 `media_id` 重新绑定标题头（兼容新旧缓存格式，防止旧会话 `M1` 串号）。
fn rebind_cached_media_id(media_id: &str, summary: &str) -> String {
    let mut lines = summary.splitn(2, '\n');
    let first = lines.next().unwrap_or("");
    let rest = lines.next();
    let mut head = first.to_string();
    if let Some(p_start) = head.find("（M") {
        if let Some(rel_end) = head[p_start + "（M".len()..].find('）') {
            let digits = &head[p_start + "（M".len()..p_start + "（M".len() + rel_end];
            if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
                let end = p_start + "（M".len() + rel_end + '）'.len_utf8();
                head.replace_range(p_start..end, &format!("（{media_id}）"));
            }
        }
    } else if let Some(dot_pos) = head.find(" · ") {
        head.replace_range(dot_pos..dot_pos + " · ".len(), &format!("（{media_id}）· "));
    }
    match rest {
        Some(tail) => format!("{head}\n{tail}"),
        None => head,
    }
}

/// 严格 fail-closed 预占视频日配额（SQLite 异常直接报错绝不 fail-open）。
fn reserve_quota_fail_closed<'a>(
    store: Option<&'a Store>,
    daily_limit: u64,
    now_ts: i64,
) -> Result<Option<VideoQuotaGuard<'a>>, String> {
    let Some(st) = store else {
        return Ok(Some(VideoQuotaGuard::new(None, now_ts, false)));
    };
    let ok = st
        .try_reserve_video_slot(daily_limit, now_ts)
        .map_err(|e| format!("检查每日视频分析配额失败: {e}"))?;
    if ok {
        Ok(Some(VideoQuotaGuard::new(Some(st), now_ts, true)))
    } else {
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::rebind_cached_media_id;

    #[test]
    fn rebind_cached_media_id_updates_new_and_legacy_headers() {
        let new_fmt = "【B站视频 BV1xx · 完整音画速记】\n正文内容";
        assert_eq!(
            rebind_cached_media_id("M5", new_fmt),
            "【B站视频 BV1xx（M5）· 完整音画速记】\n正文内容"
        );
        let legacy_fmt = "【QQ视频（M1）· 完整音画速记】\n正文内容";
        assert_eq!(
            rebind_cached_media_id("M7", legacy_fmt),
            "【QQ视频（M7）· 完整音画速记】\n正文内容"
        );
    }
}
