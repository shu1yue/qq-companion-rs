mod chat;
mod distill;
mod prompt_builder;
mod protocol;
mod routing;
mod tools;

pub use distill::{
    parse_deep_redistill_json, parse_distilled_memory_json, parse_folded_episode_json,
    DeepRedistillBatch, DistilledMemoryBatch, DistilledNote, DistilledProfile, DistilledRelation,
    FoldedEpisode, FoldedEpisodeBatch,
};
pub use routing::select_dashscope_group_model;

use crate::config::BridgeConfig;
use crate::models::VcpUsage;
use crate::net::{read_text_strict_limited, NetError, SafeHttpClient};
use crate::prompts::PromptLoader;
use crate::store::Store;
use crate::util::{lock_unpoisoned, truncate_chars};
use crate::video::VideoRelayClient;
use crate::web_search::WebSearchClient;
use crate::ws::WsHub;
use protocol::{ChatCompletionRequest, ChatCompletionResponse};
use std::collections::hash_map::DefaultHasher;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use thiserror::Error;

const MAX_CHAT_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
/// 1h 显式缓存温热续命窗口（48 分钟内可叠加 5m BP3；满 48 分钟发一次纯 1h 续命防过期掉写）
const EXPLICIT_1H_WARM_WINDOW_SECS: i64 = 2880;

#[derive(Debug, Error)]
pub enum VcpError {
    #[error("请求 VCP 网络或超时错误: {0}")]
    Transport(#[from] reqwest::Error),
    #[error("网络底座校验或读取失败: {0}")]
    Net(#[from] NetError),
    #[error("VCP 返回非成功状态码 {status}: {body_summary}")]
    HttpStatus { status: u16, body_summary: String },
    #[error("VCP 响应缺少有效 choices 内容")]
    EmptyChoices,
    #[error("{context} JSON 解析失败: {preview}")]
    ParseFailed {
        context: &'static str,
        preview: String,
    },
    #[error("多轮工具调用超过总体时限 ({elapsed_secs}s)")]
    DeadlineExceeded { elapsed_secs: u64 },
}

impl VcpError {
    /// 判断是否为网络超时/连接瞬断等适合给明确 `@` 群友回一句软性兜底提示的瞬态错误
    /// （内容风控/参数 400 等业务拒答返回 false，避免误发安抚语）。
    pub fn is_timeout_or_transient(&self) -> bool {
        match self {
            Self::Transport(_) | Self::DeadlineExceeded { .. } => true,
            Self::Net(NetError::Http(_)) => true,
            Self::HttpStatus { status, .. } => *status == 408 || *status == 429 || *status >= 500,
            _ => false,
        }
    }
}

#[derive(Debug)]
pub struct VcpCallError {
    pub error: VcpError,
    pub partial_usage: VcpUsage,
}

impl std::fmt::Display for VcpCallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.error)
    }
}

impl std::error::Error for VcpCallError {}

#[derive(Debug, Clone, Default)]
pub struct SemanticRouteHint {
    pub use_flagship_max: Option<bool>,
    pub enable_thinking: Option<bool>,
    pub force_web_search: Option<bool>,
    pub skip_vision_relay_gate: bool,
    pub jev_prob_to_bot: Option<f64>,
    pub followup_is_bystander: bool,
    pub value_risk_neutral_mode: bool,
    pub replying_to_peer_bot: bool,
    pub suspected_hidden_meme: bool,
}

/// 判断目标端点/模型是否属于阿里云百炼 DashScope（Qwen 原生多模态 + 原生 `enable_thinking` / `enable_search` 协议）
pub fn is_dashscope_backend(base_url: &str, model: &str) -> bool {
    let lower_url = base_url.to_ascii_lowercase();
    let lower_model = model.to_ascii_lowercase();
    lower_url.contains("dashscope.aliyuncs.com") || lower_model.starts_with("qwen")
}

#[derive(Clone)]
pub struct VcpClient {
    http: SafeHttpClient,
    audio_http: SafeHttpClient,
    cfg: BridgeConfig,
    prompts: PromptLoader,
    web_search: Option<WebSearchClient>,
    video_relay: Option<VideoRelayClient>,
    store: Option<Store>,
    ws_hub: Option<WsHub>,
    explicit_1h_pins: Arc<Mutex<HashMap<String, (u64, i64)>>>,
}

impl VcpClient {
    pub fn new(cfg: BridgeConfig, prompts: PromptLoader) -> Result<Self, NetError> {
        let http = SafeHttpClient::new_endpoint(
            Duration::from_secs(cfg.model_timeout_seconds),
            Duration::from_secs(10),
            None,
        )?;
        let audio_http = SafeHttpClient::new_with_local_policy(
            Duration::from_secs(30),
            Duration::from_secs(8),
            cfg.allow_local_fetch_for_tests,
            None,
        )?;
        let web_search = WebSearchClient::from_config(&cfg)?;
        let video_relay = VideoRelayClient::from_config(&cfg)?;

        Ok(Self {
            http,
            audio_http,
            cfg,
            prompts,
            web_search,
            video_relay,
            store: None,
            ws_hub: None,
            explicit_1h_pins: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    pub(super) fn hash_text(s: &str) -> u64 {
        let mut h = DefaultHasher::new();
        s.hash(&mut h);
        h.finish()
    }

    fn pin_key(scope: &str, model: &str) -> String {
        format!("{scope}::{model}")
    }

    pub(super) fn is_1h_pin_warm(
        &self,
        scope: &str,
        model: &str,
        layer1a_hash: u64,
        now_ts: i64,
    ) -> bool {
        let key = Self::pin_key(scope, model);
        let map = lock_unpoisoned(&self.explicit_1h_pins);
        map.get(&key).is_some_and(|&(h, ts)| {
            h == layer1a_hash && now_ts.saturating_sub(ts) < EXPLICIT_1H_WARM_WINDOW_SECS
        })
    }

    pub(super) fn record_1h_pin(
        &self,
        scope: &str,
        model: &str,
        layer1a_hash: u64,
        now_ts: i64,
    ) {
        let key = Self::pin_key(scope, model);
        lock_unpoisoned(&self.explicit_1h_pins).insert(key, (layer1a_hash, now_ts));
    }

    pub(super) fn invalidate_1h_pin(&self, scope: &str, model: &str) {
        let key = Self::pin_key(scope, model);
        lock_unpoisoned(&self.explicit_1h_pins).remove(&key);
    }

    pub fn with_store(mut self, store: Store) -> Self {
        self.store = Some(store);
        self
    }

    pub fn with_ws_hub(mut self, ws_hub: WsHub) -> Self {
        self.ws_hub = Some(ws_hub);
        self
    }

    pub fn video_relay(&self) -> Option<&VideoRelayClient> {
        self.video_relay.as_ref()
    }

    /// 仅限自动化测试替换 B 站 mock 端点，生产默认直连官方 B 站域名
    pub fn with_test_bili_endpoints(
        mut self,
        bili_home_url: impl Into<String>,
        bili_api_base: impl Into<String>,
    ) -> Self {
        if let Some(vr) = self.video_relay.take() {
            self.video_relay = Some(vr.with_test_bili_endpoints(bili_home_url, bili_api_base));
        }
        self
    }

    /// 仅限自动化测试启用本地回环地址的 `read_webpage` 抓包（生产环境永远关闭，严防 SSRF）
    pub fn with_allow_loopback_web_fetch(mut self, allow: bool) -> Self {
        if let Some(ws) = self.web_search.take() {
            self.web_search = Some(ws.with_allow_loopback_fetch(allow));
        }
        self
    }

    /// 委托 `crate::tts` 调用阿里云百炼 Qwen-Audio SpeechSynthesizer，返回 `base64://...` 音频 URI
    pub async fn synthesize_speech_base64(
        &self,
        text: &str,
        instruction: Option<&str>,
    ) -> Result<String, VcpError> {
        crate::tts::synthesize_speech_base64(&self.http, &self.audio_http, &self.cfg, text, instruction)
            .await
    }

    /// 当 NapCat 直接拉取远端生成图片 URL 失败时，安全下载并转为 `base64://...` 兜底发送
    pub async fn download_generated_image_base64(&self, image_url: &str) -> Result<String, VcpError> {
        crate::image_gen::download_image_as_base64_uri(&self.audio_http, image_url).await
    }

    async fn post_chat_completion(
        &self,
        endpoint: &str,
        api_key: &str,
        payload: &ChatCompletionRequest<'_>,
        timeout: Option<Duration>,
        err_summary_chars: usize,
    ) -> Result<ChatCompletionResponse, VcpError> {
        let mut req = self.http.post(endpoint).bearer_auth(api_key);
        if let Some(dur) = timeout {
            req = req.timeout(dur);
        }
        let resp = req.json(payload).send().await?;
        let status = resp.status();
        let body = read_text_strict_limited(resp, MAX_CHAT_RESPONSE_BYTES).await?;
        if !status.is_success() {
            return Err(VcpError::HttpStatus {
                status: status.as_u16(),
                body_summary: truncate_chars(&body, err_summary_chars),
            });
        }
        serde_json::from_str::<ChatCompletionResponse>(&body).map_err(|_| VcpError::ParseFailed {
            context: "chat_completion_response",
            preview: truncate_chars(&body, 200),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::VcpClient;
    use std::collections::HashMap;

    #[test]
    fn explicit_1h_pins_are_isolated_per_model() {
        let mut pins: HashMap<String, (u64, i64)> = HashMap::new();
        let h = VcpClient::hash_text("layer1a_stable");
        let now = 1_796_100_000;
        let k_plus = VcpClient::pin_key("group_70001", "qwen3.7-plus");
        let k_max = VcpClient::pin_key("group_70001", "qwen4-max");
        assert_ne!(k_plus, k_max);
        pins.insert(k_plus.clone(), (h, now));
        pins.remove(&k_max);
        assert_eq!(
            pins.get(&k_plus),
            Some(&(h, now)),
            "qwen4-max 失效绝不能误抹 qwen3.7-plus 的 1h 温热标记"
        );
    }
}
