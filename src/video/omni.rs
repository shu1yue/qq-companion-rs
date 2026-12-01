use super::registry::{BiliVideoMeta, VideoInspectOutput};
use super::{build_cached_output, lookup_video_cache, reserve_quota_fail_closed, VideoRelayClient};
use crate::models::VcpUsage;
use crate::net::{read_text_strict_limited, SafeHttpClient};
use crate::store::Store;
use crate::util::truncate_chars;
use serde::Deserialize;
use serde_json::{json, Value};
use std::time::{Duration, Instant};
use tracing::info;
use uuid::Uuid;

#[derive(Debug, Deserialize)]
struct DashScopePolicyEnvelope {
    data: DashScopePolicyData,
}

#[derive(Debug, Deserialize)]
struct DashScopePolicyData {
    upload_host: String,
    upload_dir: String,
    oss_access_key_id: String,
    signature: String,
    policy: String,
    x_oss_object_acl: String,
    x_oss_forbid_overwrite: String,
}

#[derive(Debug, Deserialize)]
struct OmniChatResponse {
    #[serde(default)]
    choices: Vec<OmniChoice>,
    #[serde(default)]
    usage: Option<OmniUsage>,
}

#[derive(Debug, Deserialize)]
struct OmniChoice {
    message: OmniMessage,
}

#[derive(Debug, Deserialize)]
struct OmniMessage {
    #[serde(default)]
    content: Option<String>,
}

#[derive(Debug, Deserialize)]
struct OmniUsage {
    #[serde(default)]
    prompt_tokens: u64,
    #[serde(default)]
    completion_tokens: u64,
    #[serde(default)]
    prompt_cache_hit_tokens: Option<u64>,
    #[serde(default)]
    prompt_tokens_details: Option<OmniPromptDetails>,
}

#[derive(Debug, Deserialize, Default)]
struct OmniPromptDetails {
    #[serde(default)]
    cached_tokens: Option<u64>,
}

#[derive(Clone)]
pub(super) struct OmniClient {
    pub(super) http: SafeHttpClient,
    pub(super) base_url: String,
    pub(super) api_key: String,
    pub(super) uploads_endpoint: String,
    pub(super) model: String,
}

impl OmniClient {
    /// 通过百炼临时存储上传媒体字节流拿到 48 小时有效的 `oss://...` URI
    pub(super) async fn upload_temp_oss(
        &self,
        filename: &str,
        content_type: &str,
        bytes: Vec<u8>,
    ) -> Result<String, String> {
        let policy_url = format!("{}?action=getPolicy&model={}", self.uploads_endpoint, self.model);
        let pol_resp = self
            .http
            .raw()
            .get(&policy_url)
            .bearer_auth(&self.api_key)
            .timeout(Duration::from_secs(10))
            .send()
            .await
            .map_err(|e| format!("获取百炼临时上传凭证失败: {e}"))?;
        let pol_status = pol_resp.status();
        let pol_raw = read_text_strict_limited(pol_resp, 256 * 1024)
            .await
            .map_err(|e| format!("读取百炼上传凭证失败: {e}"))?;
        if !pol_status.is_success() {
            return Err(format!(
                "百炼上传凭证返回 HTTP {}: {}",
                pol_status.as_u16(),
                truncate_chars(&pol_raw, 200)
            ));
        }
        let env: DashScopePolicyEnvelope =
            serde_json::from_str(&pol_raw).map_err(|e| format!("解析百炼上传凭证 JSON 失败: {e}"))?;
        let d = env.data;

        let safe_name: String = filename
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
            .collect();
        let final_name = if safe_name.is_empty() {
            "media.mp4".to_string()
        } else {
            safe_name
        };
        let obj_key = format!(
            "{}/{}_{}",
            d.upload_dir.trim_end_matches('/'),
            &Uuid::new_v4().simple().to_string()[..8],
            final_name
        );

        let boundary = format!("----BridgeOssBoundary{}", &Uuid::new_v4().simple().to_string()[..16]);
        let mut body: Vec<u8> = Vec::with_capacity(bytes.len() + 2048);
        for (k, v) in [
            ("OSSAccessKeyId", d.oss_access_key_id.as_str()),
            ("Signature", d.signature.as_str()),
            ("policy", d.policy.as_str()),
            ("x-oss-object-acl", d.x_oss_object_acl.as_str()),
            ("x-oss-forbid-overwrite", d.x_oss_forbid_overwrite.as_str()),
            ("key", obj_key.as_str()),
            ("success_action_status", "200"),
        ] {
            body.extend_from_slice(
                format!(
                    "--{boundary}\r\nContent-Disposition: form-data; name=\"{k}\"\r\n\r\n{v}\r\n"
                )
                .as_bytes(),
            );
        }
        body.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{final_name}\"\r\nContent-Type: {content_type}\r\n\r\n"
            )
            .as_bytes(),
        );
        body.extend_from_slice(&bytes);
        drop(bytes);
        body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());

        let up_resp = self
            .http
            .raw()
            .post(&d.upload_host)
            .header(
                reqwest::header::CONTENT_TYPE,
                format!("multipart/form-data; boundary={boundary}"),
            )
            .body(body)
            .timeout(Duration::from_secs(40))
            .send()
            .await
            .map_err(|e| format!("上传百炼临时 OSS 失败: {e}"))?;
        let up_status = up_resp.status();
        if !up_status.is_success() {
            let txt = read_text_strict_limited(up_resp, 64 * 1024)
                .await
                .unwrap_or_default();
            return Err(format!(
                "百炼临时 OSS 返回 HTTP {}: {}",
                up_status.as_u16(),
                truncate_chars(&txt, 200)
            ));
        }

        Ok(format!("oss://{obj_key}"))
    }

    pub(super) async fn call_omni(&self, content_parts: Value) -> Result<(String, VcpUsage), String> {
        let endpoint = format!("{}/chat/completions", self.base_url);
        let payload = json!({
            "model": self.model,
            "stream": false,
            "enable_thinking": false,
            "messages": [{ "role": "user", "content": content_parts }]
        });
        let resp = self
            .http
            .raw()
            .post(&endpoint)
            .bearer_auth(&self.api_key)
            .header("X-DashScope-OssResourceResolve", "enable")
            .json(&payload)
            .timeout(Duration::from_secs(70))
            .send()
            .await
            .map_err(|e| format!("调用 Omni 音画模型失败: {e}"))?;
        let status = resp.status();
        let raw = read_text_strict_limited(resp, 2 * 1024 * 1024)
            .await
            .map_err(|e| format!("读取 Omni 响应失败: {e}"))?;
        if !status.is_success() {
            return Err(format!(
                "Omni 模型返回 HTTP {}: {}",
                status.as_u16(),
                truncate_chars(&raw, 240)
            ));
        }
        let parsed: OmniChatResponse =
            serde_json::from_str(&raw).map_err(|e| format!("解析 Omni 响应 JSON 失败: {e}"))?;
        let text = parsed
            .choices
            .into_iter()
            .next()
            .and_then(|c| c.message.content)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .ok_or("Omni 模型返回空内容")?;

        let usage = if let Some(u) = parsed.usage {
            let hit = u
                .prompt_cache_hit_tokens
                .or_else(|| u.prompt_tokens_details.as_ref().and_then(|d| d.cached_tokens))
                .unwrap_or(0);
            VcpUsage {
                input_tokens: u.prompt_tokens,
                output_tokens: u.completion_tokens,
                cache_hit_tokens: hit,
                cache_miss_tokens: u.prompt_tokens.saturating_sub(hit),
                cache_write_tokens: 0,
                cache_write_1h_tokens: 0,
                relay_input_tokens: u.prompt_tokens,
                relay_output_tokens: u.completion_tokens,
                relay_cache_hit_tokens: hit,
            }
        } else {
            VcpUsage::default()
        };
        Ok((text, usage))
    }
}

pub(super) fn build_omni_video_prompt(meta: Option<&BiliVideoMeta>, focus_hint: Option<&str>) -> String {
    let mut s = String::from(
        "你是客观精准的视频音画速记员。请同时仔细看清画面细节与屏幕文字，并听清全部人声台词、旁白和背景音效/BGM，用简洁中文分三点如实记录（总计340字以内，严禁脑补未出现的内容）：\n\
        1) 画面与核心过程（人物/角色/场景变化、关键操作或屏幕字幕）；\n\
        2) 关键人声台词/旁白原话与主要观点；\n\
        3) 音乐音效、反转或最核心的笑点/槽点/亮点。",
    );
    if let Some(m) = meta {
        s.push_str(&format!(
            "\n\n【视频背景信息参考】\n标题：{}\nUP主：{} | 分区：{}",
            m.title, m.owner_name, m.tname
        ));
    }
    if let Some(focus) = focus_hint.map(str::trim).filter(|f| !f.is_empty()) {
        s.push_str(&format!("\n\n【群友特别关心的问题】：{}", truncate_chars(focus, 120)));
    }
    s
}

pub(super) fn build_omni_audio_prompt(
    meta: &BiliVideoMeta,
    focus_hint: Option<&str>,
    sprite_count: usize,
) -> String {
    let mut s = if sprite_count > 0 {
        format!(
            "你是客观精准的长视频听画速记员。已同步提供该视频完整音轨与 {sprite_count} 张官方时间轴关键帧雪碧图（按从左到右、从上到下的时间顺序排列）。请结合语音台词与雪碧图可见画面，用简洁中文分三点如实记录（总计360字以内；严禁编造雪碧图和音轨均未出现的细节）：\n\
            1) 结合画面与语音的核心主题、人物/游戏/场景与演示过程；\n\
            2) 关键人声观点、核心论据、具体数值或重要原话金句；\n\
            3) 转折、笑点、结论或最有讨论价值的槽点。"
        )
    } else {
        "你是客观精准的长视频纯音轨听记员（注意：本次仅提供纯音轨无画面，严禁编造没看到的纯视觉细节！）。请仔细听完整段人声讲解/对话与情绪，用简洁中文分三点如实记录（总计340字以内）：\n\
        1) 视频核心主题、主线脉络与分段结构；\n\
        2) 关键观点、核心论据、具体数值或重要原话金句；\n\
        3) 争议点、笑点、结论或最有讨论价值的槽点。"
            .to_string()
    };
    s.push_str(&format!(
        "\n\n【视频背景信息参考】\n标题：{}\nUP主：{} | 分区：{}",
        meta.title, meta.owner_name, meta.tname
    ));
    if let Some(focus) = focus_hint.map(str::trim).filter(|f| !f.is_empty()) {
        s.push_str(&format!("\n\n【群友特别关心的问题】：{}", truncate_chars(focus, 120)));
    }
    s
}

pub(super) fn build_omni_qq_voice_prompt(focus_hint: Option<&str>) -> String {
    let mut s = String::from(
        "你是客观精准的 QQ 语音原声听辨速记员。请仔细听完整段原始音频（可能是人声对话、唱歌、外放歌曲、外语、方言、乐器或环境音效），用简洁中文分三点如实记录（总计 280 字以内，严禁编造未听到的内容）：\n\
        1) 声音类型与特征（说话/歌声/乐器/环境音、语种、男女声与音色特点、语气情绪或口音）；\n\
        2) 逐字忠实听写核心台词或歌词原句（务必保留原语种，如日语假名与汉字、英语原词；外放翻录也尽量听清词句）；\n\
        3) 若为经典歌曲、流行曲或知名影视台词且能明确辨认，给出最可能的歌名、原唱或出处及依据；若拿不准切勿瞎猜，写清听到的歌词原句和旋律风格线索即可。",
    );
    if let Some(focus) = focus_hint.map(str::trim).filter(|f| !f.is_empty()) {
        s.push_str(&format!("\n\n【群友特别关心的问题】：{}", truncate_chars(focus, 120)));
    }
    s
}

impl VideoRelayClient {
    pub fn lookup_cached_qq_voice(
        &self,
        media_id: &str,
        message_id: &str,
        focus_hint: Option<&str>,
        store: Option<&Store>,
        now_ts: i64,
    ) -> Option<VideoInspectOutput> {
        let clean_focus = focus_hint.map(str::trim).filter(|s| !s.is_empty());
        if clean_focus.is_some() || message_id.trim().is_empty() {
            return None;
        }
        let cache_key = format!("qq_voice:{}", message_id.trim());
        lookup_video_cache(store, &cache_key, now_ts)
            .map(|hit| build_cached_output(media_id, hit.summary, Instant::now()))
    }

    /// 调用原生多模态音频模型（Omni `input_audio`）听辨 QQ 语音条原声（MP3 base64）：
    /// 支持听歌识曲、外语歌词逐字听写、方言/口音与情绪语气识别；通用结果写 7 天 SQLite 缓存防重复计费。
    pub async fn inspect_qq_voice_mp3(
        &self,
        media_id: &str,
        message_id: &str,
        mp3_base64: &str,
        focus_hint: Option<&str>,
        store: Option<&Store>,
        now_ts: i64,
    ) -> Result<VideoInspectOutput, String> {
        let t0 = Instant::now();
        let clean_focus = focus_hint.map(str::trim).filter(|s| !s.is_empty());
        let cache_key = (!message_id.trim().is_empty())
            .then(|| format!("qq_voice:{}", message_id.trim()));
        let allow_global_cache = clean_focus.is_none() && cache_key.is_some();

        if allow_global_cache {
            if let Some(ck) = cache_key.as_deref() {
                if let Some(hit) = lookup_video_cache(store, ck, now_ts) {
                    return Ok(build_cached_output(media_id, hit.summary, t0));
                }
            }
        }

        let _permit = self
            .download_sem
            .acquire()
            .await
            .map_err(|_| "音画并发信号量已关闭".to_string())?;
        if allow_global_cache {
            if let Some(ck) = cache_key.as_deref() {
                if let Some(hit) = lookup_video_cache(store, ck, now_ts) {
                    return Ok(build_cached_output(media_id, hit.summary, t0));
                }
            }
        }

        let mut quota_guard = reserve_quota_fail_closed(store, self.daily_limit, now_ts)?;
        if quota_guard.is_none() {
            return Err("今日音画分析额度已用完，暂时无法听取新的语音原声".to_string());
        }

        let prompt = build_omni_qq_voice_prompt(clean_focus);
        let parts = json!([
            {
                "type": "input_audio",
                "input_audio": {
                    "data": format!("data:;base64,{}", mp3_base64.trim()),
                    "format": "mp3"
                }
            },
            { "type": "text", "text": prompt }
        ]);
        let (raw_notes, usage) = self.omni.call_omni(parts).await?;
        if let Some(ref mut g) = quota_guard {
            g.commit();
        }
        let formatted = format!(
            "【QQ语音（{media_id}）· 原声听辨速记】\n{}\n（提示：如辨识出了歌词原句或线索但仍拿不准歌名/原唱，可顺手调一次 web_search 核实后再答）",
            raw_notes.trim()
        );
        if allow_global_cache {
            if let Some(ck) = cache_key.as_deref() {
                if let Some(st) = store {
                    let _ = st.upsert_cached_video_note(ck, "QQ语音", &formatted, now_ts);
                }
            }
        }
        let latency_ms = t0.elapsed().as_secs_f64() * 1000.0;
        info!(
            media_id = media_id,
            msg_id = message_id,
            in_tokens = usage.input_tokens,
            out_tokens = usage.output_tokens,
            elapsed_ms = format!("{:.0}", latency_ms),
            "QQ 语音原声 Omni 听辨完成"
        );
        Ok(VideoInspectOutput {
            media_id: media_id.to_string(),
            mode: "qq_voice_omni",
            from_cache: false,
            formatted_text: formatted,
            usage,
            latency_ms,
        })
    }
}
