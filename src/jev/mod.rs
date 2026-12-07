mod prompts;

use crate::config::BridgeConfig;
use crate::media::ResolvedImage;
use crate::net::{read_text_strict_limited, NetError, SafeHttpClient};
use crate::util::{lock_unpoisoned, truncate_chars};
use prompts::{build_group_air_questions, build_intent_route_questions, build_photo_gate_questions};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use thiserror::Error;
use tracing::{info, warn};

const MAX_JEV_RESPONSE_BYTES: usize = 512 * 1024;
const GOOGLE_INPUT_BLOCKED_COOLDOWN: Duration = Duration::from_secs(120);

#[derive(Debug, Error)]
pub enum JevError {
    #[error("请求 Jev/SystemOne 网络超时或连接失败: {0}")]
    Transport(#[from] reqwest::Error),
    #[error("Jev 网络层错误: {0}")]
    Net(#[from] NetError),
    #[error("Jev/SystemOne 返回错误状态码 {status}: {summary}")]
    HttpStatus { status: u16, summary: String },
    #[error("Jev/SystemOne 响应缺少有效分类结果")]
    MalformedResponse,
    #[error("未配置任何可用的 Jev 决策后端")]
    NotConfigured,
}

#[derive(Debug, Clone)]
pub struct JevVerdict {
    pub prob_to_bot: f64,
    pub prob_peer_veto: f64,
    pub prob_closing: f64,
    pub prob_open_hook: f64,
    pub prob_value_risk: f64,
    pub prob_hidden_meme: f64,
    pub latency_ms: f64,
    pub input_tokens: u64,
    pub provider: &'static str,
}

#[derive(Debug, Clone)]
pub struct JevRouteVerdict {
    pub prob_fact_check: f64,
    pub prob_flagship_max: f64,
    pub prob_wants_voice: f64,
    pub prob_value_risk: f64,
    pub prob_hidden_meme: f64,
    pub prob_recent_image: f64,
    pub latency_ms: f64,
    pub provider: &'static str,
}

#[derive(Debug, Clone)]
pub struct JevPhotoVerdict {
    pub prob_sticker: f64,
    pub prob_worth_comment: f64,
    pub prob_fact_check: f64,
    pub prob_value_risk: f64,
    pub prob_hidden_meme: f64,
    pub latency_ms: f64,
    pub provider: &'static str,
}

#[derive(Debug, Serialize)]
struct BailianSystemOneRequest<'a> {
    model: &'a str,
    state: String,
    questions: Value,
}

#[derive(Debug, Serialize)]
struct GoogleDecisionsRequest<'a> {
    model: &'a str,
    input: Value,
    questions: Value,
}

#[derive(Debug, Deserialize)]
struct DecisionResponse {
    answers: HashMap<String, ChoiceAnswer>,
    #[serde(default)]
    usage: Option<DecisionUsage>,
    #[serde(default)]
    latency_ms: f64,
}

#[derive(Debug, Deserialize)]
struct ChoiceAnswer {
    #[serde(default)]
    probabilities: HashMap<String, f64>,
    #[serde(default)]
    noul: Option<f64>,
}

#[derive(Debug, Deserialize)]
struct DecisionUsage {
    #[serde(default)]
    input_tokens: u64,
    #[serde(default)]
    total_input_tokens: u64,
}

#[derive(Clone)]
struct GoogleBackend {
    http: SafeHttpClient,
    endpoint: String,
    proxy_secret: String,
    api_key: String,
    model: String,
}

#[derive(Clone)]
struct BailianBackend {
    http: SafeHttpClient,
    endpoint: String,
    api_key: String,
    model: String,
}

#[derive(Clone)]
pub struct JevClient {
    google: Option<GoogleBackend>,
    bailian: Option<BailianBackend>,
    bot_name: String,
    bot_aliases_desc: String,
    google_blocked_until: Arc<Mutex<Option<Instant>>>,
}

impl JevClient {
    pub fn from_config(cfg: &BridgeConfig) -> Result<Option<Self>, NetError> {
        let google_ep = cfg.jev_google_endpoint.trim();
        let google = if !google_ep.is_empty() {
            let http = SafeHttpClient::new_endpoint(
                Duration::from_secs(7),
                Duration::from_secs(3),
                None,
            )?;
            Some(GoogleBackend {
                http,
                endpoint: google_ep.to_string(),
                proxy_secret: cfg.jev_google_proxy_secret.trim().to_string(),
                api_key: cfg.jev_google_api_key.trim().to_string(),
                model: if cfg.jev_google_model.trim().is_empty() {
                    "gemini-decision-1".to_string()
                } else {
                    cfg.jev_google_model.trim().to_string()
                },
            })
        } else {
            None
        };

        let bailian_key = cfg.jev_api_key.trim();
        let bailian_ep = cfg.jev_endpoint.trim();
        let bailian = if !bailian_key.is_empty() && !bailian_ep.is_empty() {
            let http = SafeHttpClient::new_endpoint(
                Duration::from_millis(3500),
                Duration::from_millis(1500),
                None,
            )?;
            Some(BailianBackend {
                http,
                endpoint: bailian_ep.to_string(),
                api_key: bailian_key.to_string(),
                model: cfg.jev_model.trim().to_string(),
            })
        } else {
            None
        };

        if google.is_none() && bailian.is_none() {
            return Ok(None);
        }

        let bot_name = cfg.bot_primary_name().to_string();
        let bot_aliases_desc = if cfg.bot_aliases.is_empty() {
            bot_name.clone()
        } else {
            cfg.bot_aliases.join(" / ")
        };

        Ok(Some(Self {
            google,
            bailian,
            bot_name,
            bot_aliases_desc,
            google_blocked_until: Arc::new(Mutex::new(None)),
        }))
    }

    pub fn supports_multimodal(&self) -> bool {
        self.google.is_some()
    }

    async fn call_google(
        &self,
        backend: &GoogleBackend,
        input: Value,
        questions: Value,
    ) -> Result<(DecisionResponse, f64), JevError> {
        let t0 = Instant::now();
        let payload = GoogleDecisionsRequest {
            model: &backend.model,
            input,
            questions,
        };
        let mut req = backend.http.post(&backend.endpoint).json(&payload);
        if !backend.proxy_secret.is_empty() {
            req = req.header("x-proxy-secret", &backend.proxy_secret);
        }
        if !backend.api_key.is_empty() {
            req = req.header("x-goog-api-key", &backend.api_key);
        }
        let resp = req.send().await?;
        let status = resp.status();
        let body = read_text_strict_limited(resp, MAX_JEV_RESPONSE_BYTES).await?;
        if !status.is_success() {
            return Err(JevError::HttpStatus {
                status: status.as_u16(),
                summary: truncate_chars(&body, 240),
            });
        }
        let parsed: DecisionResponse = serde_json::from_str(&body).map_err(|err| {
            warn!(
                error = %err,
                body_preview = %truncate_chars(&body, 260),
                "Google Decisions 响应 JSON 解析异常"
            );
            JevError::MalformedResponse
        })?;
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        Ok((parsed, elapsed_ms))
    }

    async fn call_bailian(
        &self,
        backend: &BailianBackend,
        state: String,
        questions: Value,
    ) -> Result<(DecisionResponse, f64), JevError> {
        let t0 = Instant::now();
        let payload = BailianSystemOneRequest {
            model: &backend.model,
            state,
            questions,
        };
        let resp = backend
            .http
            .post(&backend.endpoint)
            .bearer_auth(&backend.api_key)
            .json(&payload)
            .send()
            .await?;
        let status = resp.status();
        let body = read_text_strict_limited(resp, MAX_JEV_RESPONSE_BYTES).await?;
        if !status.is_success() {
            return Err(JevError::HttpStatus {
                status: status.as_u16(),
                summary: truncate_chars(&body, 240),
            });
        }
        let parsed: DecisionResponse = serde_json::from_str(&body).map_err(|err| {
            warn!(
                error = %err,
                body_preview = %truncate_chars(&body, 260),
                "百炼 SystemOne 响应 JSON 解析异常"
            );
            JevError::MalformedResponse
        })?;
        let elapsed_ms = if parsed.latency_ms > 0.0 {
            parsed.latency_ms
        } else {
            t0.elapsed().as_secs_f64() * 1000.0
        };
        Ok((parsed, elapsed_ms))
    }

    async fn execute_with_fallback(
        &self,
        text_state: String,
        images: &[ResolvedImage],
        questions: Value,
        required_keys: &[&str],
    ) -> Result<(DecisionResponse, f64, &'static str), JevError> {
        let google_cooling = self.bailian.is_some()
            && images.is_empty()
            && lock_unpoisoned(&self.google_blocked_until)
                .is_some_and(|until| Instant::now() < until);
        if let Some(google) = self.google.as_ref().filter(|_| !google_cooling) {
            let (google_input, _) = build_google_multimodal_input(&text_state, images);
            match self
                .call_google(google, google_input, questions.clone())
                .await
                .and_then(|(parsed, ms)| {
                    if required_keys.iter().all(|k| extract_optional_yes_prob(&parsed, k).is_some()) {
                        Ok((parsed, ms))
                    } else {
                        Err(JevError::MalformedResponse)
                    }
                }) {
                Ok((parsed, ms)) => return Ok((parsed, ms, "google")),
                Err(err) => {
                    if self.bailian.is_some() {
                        if is_google_input_blocked_error(&err) {
                            *lock_unpoisoned(&self.google_blocked_until) =
                                Some(Instant::now() + GOOGLE_INPUT_BLOCKED_COOLDOWN);
                            warn!(error = %err, cooldown_secs = GOOGLE_INPUT_BLOCKED_COOLDOWN.as_secs(), "Google gemini-decision-1 命中敏感词 400，启动短熔断直走百炼 SystemOne");
                        } else {
                            warn!(error = %err, "Google gemini-decision-1 调用异常或缺字段，自动无感降级回百炼 SystemOne");
                        }
                    } else {
                        return Err(err);
                    }
                }
            }
        }
        if let Some(bailian) = self.bailian.as_ref() {
            let (parsed, ms) = self.call_bailian(bailian, text_state, questions).await?;
            return Ok((parsed, ms, "bailian"));
        }
        Err(JevError::NotConfigured)
    }

    fn normalize_bot_labels(&self, raw: &str) -> String {
        let self_tag = format!("{}(我):", self.bot_name);
        let ai_label = format!("{}(AI):", self.bot_name);
        raw.replace(&self_tag, &ai_label)
            .replace("你自己(机器人):", &ai_label)
    }

    fn format_bounded_ctx(&self, raw_ctx: &str, max_lines: usize) -> String {
        let lines: Vec<&str> = raw_ctx.lines().collect();
        let start = lines.len().saturating_sub(max_lines);
        lines[start..]
            .iter()
            .map(|l| truncate_chars(&self.normalize_bot_labels(l), 240))
            .collect::<Vec<_>>()
            .join("\n")
    }

    pub async fn evaluate_group_air(
        &self,
        recent_context: Option<&str>,
        recent_bot_memory: Option<&str>,
        peer_bot_names: &[String],
        sender_name: &str,
        latest_text: &str,
    ) -> Result<JevVerdict, JevError> {
        let ctx = recent_context
            .map(|c| self.format_bounded_ctx(c, 16))
            .unwrap_or_else(|| "（暂无前序记录）".to_string());
        let mem_prefix = recent_bot_memory
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|m| format!("{}\n\n", truncate_chars(m, 900)))
            .unwrap_or_default();
        let bounded_latest = truncate_chars(latest_text, 1200);
        let state = format!("{mem_prefix}{ctx}\nLatest -> {sender_name}: {bounded_latest}");
        let questions = build_group_air_questions(&self.bot_name, &self.bot_aliases_desc, peer_bot_names);

        let (parsed, latency_ms, provider) = self
            .execute_with_fallback(
                state,
                &[],
                questions,
                &["talking_to_bot", "private_peer_chat", "closing_ack", "open_hook"],
            )
            .await?;

        Ok(JevVerdict {
            prob_to_bot: extract_yes_prob(&parsed, "talking_to_bot")?,
            prob_peer_veto: extract_yes_prob(&parsed, "private_peer_chat")?,
            prob_closing: extract_yes_prob(&parsed, "closing_ack")?,
            prob_open_hook: extract_yes_prob(&parsed, "open_hook")?,
            prob_value_risk: extract_optional_yes_prob(&parsed, "polarizing_value_risk")
                .unwrap_or(0.0),
            prob_hidden_meme: extract_optional_yes_prob(&parsed, "has_hidden_meme")
                .unwrap_or(0.0),
            latency_ms,
            input_tokens: parsed
                .usage
                .as_ref()
                .map(|u| u.total_input_tokens.max(u.input_tokens))
                .unwrap_or(0),
            provider,
        })
    }

    pub async fn evaluate_intent_route(
        &self,
        recent_context: Option<&str>,
        sender_name: &str,
        latest_text: &str,
        images: &[ResolvedImage],
        ask_recent_image: bool,
    ) -> Result<JevRouteVerdict, JevError> {
        let max_ctx_lines = if ask_recent_image { 12 } else { 6 };
        let ctx_snippet = recent_context
            .map(|c| self.format_bounded_ctx(c, max_ctx_lines))
            .unwrap_or_default();
        let bounded_latest = truncate_chars(latest_text, 1200);
        let state = if ctx_snippet.trim().is_empty() {
            format!("Latest -> {sender_name}: {bounded_latest}")
        } else {
            format!("{ctx_snippet}\nLatest -> {sender_name}: {bounded_latest}")
        };

        let (parsed, latency_ms, provider) = self
            .execute_with_fallback(
                state,
                images,
                build_intent_route_questions(ask_recent_image),
                &["needs_fact_check", "use_flagship_max", "wants_voice_reply"],
            )
            .await?;

        Ok(JevRouteVerdict {
            prob_fact_check: extract_yes_prob(&parsed, "needs_fact_check")?,
            prob_flagship_max: extract_yes_prob(&parsed, "use_flagship_max")?,
            prob_wants_voice: extract_yes_prob(&parsed, "wants_voice_reply")?,
            prob_value_risk: extract_optional_yes_prob(&parsed, "polarizing_value_risk")
                .unwrap_or(0.0),
            prob_hidden_meme: extract_optional_yes_prob(&parsed, "has_hidden_meme")
                .unwrap_or(0.0),
            prob_recent_image: if ask_recent_image {
                extract_optional_yes_prob(&parsed, "refers_to_recent_image").unwrap_or(0.0)
            } else {
                0.0
            },
            latency_ms,
            provider,
        })
    }

    pub async fn evaluate_group_photo_worth_comment(
        &self,
        recent_context: Option<&str>,
        recent_bot_memory: Option<&str>,
        sender_name: &str,
        caption: &str,
        images: &[ResolvedImage],
    ) -> Result<JevPhotoVerdict, JevError> {
        let Some(google) = self.google.as_ref() else {
            return Err(JevError::NotConfigured);
        };

        let ctx_snippet = recent_context
            .map(|c| self.format_bounded_ctx(c, 6))
            .unwrap_or_default();
        let mem_prefix = recent_bot_memory
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|m| format!("{}\n\n", truncate_chars(m, 900)))
            .unwrap_or_default();
        let bounded_caption = truncate_chars(caption.trim(), 400);
        let caption_desc = if bounded_caption.is_empty() {
            "无（纯发图）"
        } else {
            bounded_caption.as_str()
        };
        let text_state = if ctx_snippet.trim().is_empty() {
            format!("{mem_prefix}群友 {sender_name} 刚发了一张图片。附带文字：{caption_desc}")
        } else {
            format!(
                "{mem_prefix}{ctx_snippet}\n最新动态 -> 群友 {sender_name} 刚发了一张图片。附带文字：{caption_desc}"
            )
        };

        let (input, img_count) = build_google_multimodal_input(&text_state, images);
        if img_count == 0 {
            let has_oversized_static = images.iter().any(|i| {
                !i.is_sticker && i.byte_len > 2_400_000
                    && matches!(i.mime.to_ascii_lowercase().as_str(), "image/jpeg" | "image/jpg" | "image/png" | "image/webp")
            });
            if caption.trim().is_empty() && !has_oversized_static {
                info!(image_count = images.len(), "纯图无可用非表情包图（表情包/GIF/空图），跳过 Google 多模态晒图门禁");
            } else {
                info!(image_count = images.len(), oversized_static = has_oversized_static, "图片不走 Google 晒图门禁（超 2.4MB 原图将降级 Flash 或按正文评估）");
            }
            return Err(JevError::MalformedResponse);
        }
        let (parsed, latency_ms) = self
            .call_google(google, input, build_photo_gate_questions())
            .await?;

        Ok(JevPhotoVerdict {
            prob_sticker: extract_yes_prob(&parsed, "is_low_effort_sticker")?,
            prob_worth_comment: extract_yes_prob(&parsed, "worth_group_comment")?,
            prob_fact_check: extract_yes_prob(&parsed, "needs_fact_check")?,
            prob_value_risk: extract_optional_yes_prob(&parsed, "polarizing_value_risk")
                .unwrap_or(0.0),
            prob_hidden_meme: extract_optional_yes_prob(&parsed, "has_hidden_meme")
                .unwrap_or(0.0),
            latency_ms,
            provider: "google",
        })
    }
}

fn extract_optional_yes_prob(parsed: &DecisionResponse, key: &str) -> Option<f64> {
    let ans = parsed.answers.get(key)?;
    if let Some(p) = ans.probabilities.get("yes") {
        return Some((*p).clamp(0.0, 1.0));
    }
    if let Some(no) = ans.probabilities.get("no") {
        return Some((1.0 - *no).clamp(0.0, 1.0));
    }
    ans.noul.map(|p| p.clamp(0.0, 1.0))
}

fn extract_yes_prob(parsed: &DecisionResponse, key: &str) -> Result<f64, JevError> {
    if let Some(p) = extract_optional_yes_prob(parsed, key) {
        return Ok(p);
    }
    warn!(
        missing_key = key,
        available_keys = ?parsed.answers.keys().collect::<Vec<_>>(),
        "Jev/SystemOne 响应缺少必要分类概率字段"
    );
    Err(JevError::MalformedResponse)
}

fn extract_google_image_part(img: &ResolvedImage) -> Option<Value> {
    if img.byte_len == 0 || img.byte_len > 2_400_000 {
        info!(byte_len = img.byte_len, mime = %img.mime, "图片超出 Google Decisions 2.4MB 单图限制或为空，已跳过");
        return None;
    }
    let mime_lower = img.mime.to_ascii_lowercase();
    let normalized_mime = match mime_lower.as_str() {
        "image/jpeg" | "image/jpg" => "image/jpeg",
        "image/png" => "image/png",
        "image/webp" => "image/webp",
        _ => {
            info!(mime = %img.mime, "图片格式不受 Google Decisions 支持（如 GIF），已跳过");
            return None;
        }
    };
    let b64 = img.data_uri.split_once(";base64,")?.1.trim();
    if b64.is_empty() {
        return None;
    }
    Some(json!({
        "type": "image",
        "mime_type": normalized_mime,
        "data": b64
    }))
}

fn build_google_multimodal_input(text_state: &str, images: &[ResolvedImage]) -> (Value, usize) {
    let mut img_parts: Vec<Value> = Vec::new();
    let mut total_bytes: usize = 0;
    for img in images.iter().filter(|i| !i.is_sticker) {
        if img_parts.len() >= 2 {
            break;
        }
        if total_bytes + img.byte_len > 2_600_000 {
            continue;
        }
        if let Some(part) = extract_google_image_part(img) {
            total_bytes += img.byte_len;
            img_parts.push(part);
        }
    }
    let count = img_parts.len();
    if count == 0 {
        (Value::String(text_state.to_string()), 0)
    } else {
        let mut parts = Vec::with_capacity(1 + count);
        parts.push(json!({ "type": "text", "text": text_state }));
        parts.append(&mut img_parts);
        (Value::Array(parts), count)
    }
}

fn is_google_input_blocked_error(err: &JevError) -> bool {
    match err {
        JevError::HttpStatus { status: 400, summary } => {
            let low = summary.to_ascii_lowercase();
            low.contains("input blocked") || low.contains("sensitive words") || low.contains("safety")
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_yes_prob_falls_back_to_one_minus_no() {
        let mut probs = HashMap::new();
        probs.insert("no".to_string(), 0.85);
        let mut answers = HashMap::new();
        answers.insert(
            "talking_to_bot".to_string(),
            ChoiceAnswer {
                probabilities: probs,
                noul: None,
            },
        );
        let resp = DecisionResponse {
            answers,
            usage: None,
            latency_ms: 0.0,
        };
        let p = extract_yes_prob(&resp, "talking_to_bot").unwrap();
        assert!((p - 0.15).abs() < 1e-6);
    }

    #[test]
    fn intent_route_questions_include_recent_image_only_when_requested() {
        let q_without = build_intent_route_questions(false);
        assert!(q_without.get("refers_to_recent_image").is_none());
        let q_with = build_intent_route_questions(true);
        assert!(q_with.get("refers_to_recent_image").is_some());
    }

    #[test]
    fn group_air_questions_embed_dynamic_peer_bot_names() {
        let peers = vec!["grok".to_string(), "BotB".to_string()];
        let q = build_group_air_questions("小星", "小星 / 星澜", &peers);
        let to_bot = q["talking_to_bot"]["instructions"].as_str().unwrap_or("");
        let hook = q["open_hook"]["instructions"].as_str().unwrap_or("");
        assert!(to_bot.contains("grok / BotB"));
        assert!(hook.contains("grok / BotB"));
    }
}
