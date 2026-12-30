mod env_parse;
mod validate;

use env_parse::{
    load_banned_cliches, load_vcp_credentials, opt_env, parse_bool, parse_cache_mode, parse_csv,
    parse_float_csv, parse_num, req_env,
};
use std::collections::HashSet;
use std::path::PathBuf;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("缺少必填配置项或值为空: {0}")]
    MissingRequired(&'static str),
    #[error("安全校验失败: {0}")]
    InsecureValue(&'static str),
    #[error("配置项格式非法 ({key}): {reason}")]
    InvalidValue { key: &'static str, reason: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheMode {
    Implicit,
    Explicit,
    Explicit1h,
}

impl CacheMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Implicit => "implicit",
            Self::Explicit => "explicit",
            Self::Explicit1h => "explicit_1h",
        }
    }
}

#[derive(Debug, Clone)]
pub struct BridgeConfig {
    pub bind_addr: String,
    pub onebot_ws_path: String,
    pub onebot_token: String,

    pub bot_qq: String,
    pub bot_aliases: Vec<String>,
    pub owner_qq: String,
    pub allowed_group_ids: HashSet<String>,
    pub mention_only_group_ids: HashSet<String>,
    pub blocked_bot_qq: HashSet<String>,
    pub peer_bot_qq: HashSet<String>,

    pub vcp_private_base_url: String,
    pub vcp_private_api_key: String,
    pub vcp_private_agent: String,

    pub vcp_group_base_url: String,
    pub vcp_group_api_key: String,
    pub vcp_group_agent: String,
    pub vcp_group_casual_agent: String,
    pub vcp_vision_agent: String,

    pub enable_long_term_memory: bool,
    pub memory_distill_batch_size: usize,
    pub memory_distill_model: String,
    pub memory_distill_min_interval_secs: i64,
    pub memory_max_recall_notes: usize,
    pub group_window_min: usize,
    pub group_window_max: usize,
    pub bot_self_memory_min: usize,
    pub bot_self_memory_max: usize,
    pub private_window_min: usize,
    pub private_window_max: usize,
    pub episode_active_hours: i64,
    pub episode_min_keep: usize,
    pub cache_mode: CacheMode,

    pub jev_endpoint: String,
    pub jev_api_key: String,
    pub jev_model: String,
    pub jev_google_endpoint: String,
    pub jev_google_proxy_secret: String,
    pub jev_google_api_key: String,
    pub jev_google_model: String,

    pub private_persona_file: PathBuf,
    pub group_persona_file: PathBuf,
    pub group_rules_file: PathBuf,

    pub random_reply_rate: f64,
    pub min_random_text_chars: usize,
    pub random_reply_cooldown_seconds: i64,
    pub random_reply_daily_limit: u64,
    pub enable_dynamic_sleep: bool,
    pub stamina_max: u32,
    pub stamina_refill_secs: i64,
    pub overheat_window_secs: i64,
    pub overheat_chime_threshold: usize,
    pub light_sleep_min_secs: i64,
    pub light_sleep_max_secs: i64,

    pub private_daily_limit: u64,
    pub group_daily_limit: u64,
    pub group_random_soft_stop_calls: u64,
    pub model_call_daily_limit: u64,

    pub user_cooldown_seconds: i64,
    pub private_cooldown_seconds: i64,
    pub group_followup_window_seconds: i64,
    pub group_followup_max_turns: usize,
    pub group_followup_cooldown_seconds: i64,
    pub group_followup_probs: Vec<f64>,
    pub group_burst_cooldown_seconds: i64,
    pub group_debounce_ms: u64,
    pub private_debounce_ms: u64,
    pub group_context_messages: usize,
    pub model_context_messages: usize,
    pub message_ttl_seconds: i64,

    pub global_concurrency: usize,
    pub model_timeout_seconds: u64,
    pub casual_thinking_budget: u32,
    pub max_reply_segments: usize,
    pub max_segment_chars: usize,
    pub forward_fold_chars: usize,
    pub group_random_max_chars: usize,
    pub banned_cliches: Vec<String>,

    pub enable_image: bool,
    pub enable_video: bool,
    pub vcp_omni_agent: String,
    pub video_max_bytes: usize,
    pub video_max_duration_secs: u64,
    pub video_daily_limit: u64,
    pub dashscope_uploads_endpoint: String,
    pub enable_asr: bool,
    pub enable_tts: bool,
    pub tts_endpoint: String,
    pub tts_model: String,
    pub tts_voice_id: String,
    pub tts_max_chars: usize,
    pub tts_daily_limit: u64,
    pub tts_cooldown_seconds: i64,
    pub enable_image_gen: bool,
    pub image_gen_endpoint: String,
    pub image_gen_model: String,
    pub image_gen_default_size: String,
    pub image_gen_daily_limit: u64,
    pub image_gen_cooldown_seconds: i64,
    pub enable_web_search: bool,
    pub serper_api_key: String,
    pub serper_endpoint: String,
    pub serpapi_api_key: String,
    pub serpapi_endpoint: String,
    pub anysearch_enabled: bool,
    pub anysearch_endpoint: String,
    pub anysearch_api_key: String,
    pub anysearch_timeout_ms: u64,
    pub tavily_api_key: String,
    pub tavily_endpoint: String,
    pub tavily_extract_endpoint: String,
    pub enable_web_fetch: bool,
    pub web_fetch_max_chars: usize,
    pub image_max_bytes: usize,
    pub max_images_per_message: usize,
    pub media_concurrency: usize,
    pub allow_local_fetch_for_tests: bool,

    pub data_dir: PathBuf,
    pub timezone_offset_hours: i32,
}

impl BridgeConfig {
    pub fn from_env() -> Result<Self, ConfigError> {
        let (vcp_private_base_url, vcp_group_base_url, vcp_private_api_key, vcp_group_api_key) =
            load_vcp_credentials()?;
        let cache_mode = parse_cache_mode("CACHE_MODE")?;
        let group_window_min = parse_num("GROUP_WINDOW_MIN", 30)?;
        let group_window_max = parse_num("GROUP_WINDOW_MAX", 120)?;
        let cfg = Self {
            bind_addr: opt_env("BRIDGE_BIND_ADDR").unwrap_or_else(|| "0.0.0.0:8080".into()),
            onebot_ws_path: opt_env("ONEBOT_WS_PATH").unwrap_or_else(|| "/onebot/v11/ws".into()),
            onebot_token: req_env("ONEBOT_TOKEN")?,
            bot_qq: req_env("BOT_QQ")?,
            bot_aliases: parse_csv("BOT_ALIASES"),
            owner_qq: req_env("OWNER_QQ")?,
            allowed_group_ids: parse_csv("ALLOWED_GROUP_IDS").into_iter().collect(),
            mention_only_group_ids: parse_csv("MENTION_ONLY_GROUP_IDS").into_iter().collect(),
            blocked_bot_qq: parse_csv("BLOCKED_BOT_QQ").into_iter().collect(),
            peer_bot_qq: parse_csv("PEER_BOT_QQ").into_iter().collect(),
            vcp_private_base_url,
            vcp_private_api_key,
            vcp_private_agent: opt_env("VCP_PRIVATE_AGENT").unwrap_or_else(|| "qwen4-max".into()),
            vcp_group_base_url,
            vcp_group_api_key,
            vcp_group_agent: opt_env("VCP_GROUP_AGENT").unwrap_or_else(|| "qwen4-max".into()),
            vcp_group_casual_agent: opt_env("VCP_GROUP_CASUAL_AGENT")
                .unwrap_or_else(|| "qwen4-max".into()),
            vcp_vision_agent: opt_env("VCP_VISION_AGENT").unwrap_or_else(|| "qwen3.7-flash".into()),
            enable_long_term_memory: parse_bool("ENABLE_LONG_TERM_MEMORY", true)?,
            memory_distill_batch_size: parse_num("MEMORY_DISTILL_BATCH_SIZE", 100)?,
            memory_distill_model: opt_env("MEMORY_DISTILL_MODEL").unwrap_or_default(),
            memory_distill_min_interval_secs: parse_num("MEMORY_DISTILL_MIN_INTERVAL_SECS", 1800)?,
            memory_max_recall_notes: parse_num("MEMORY_MAX_RECALL_NOTES", 4)?,
            group_window_min,
            group_window_max,
            bot_self_memory_min: parse_num("BOT_SELF_MEMORY_MIN", 0)?,
            bot_self_memory_max: parse_num("BOT_SELF_MEMORY_MAX", 0)?,
            private_window_min: parse_num("PRIVATE_WINDOW_MIN", 16)?,
            private_window_max: parse_num("PRIVATE_WINDOW_MAX", 28)?,
            episode_active_hours: parse_num("EPISODE_ACTIVE_HOURS", 24)?,
            episode_min_keep: parse_num("EPISODE_MIN_KEEP", 12)?,
            cache_mode,
            jev_endpoint: opt_env("JEV_ENDPOINT").unwrap_or_else(|| {
                "https://trial.cn-beijing.maas.aliyuncs.com/compatible-mode/v1/systemone".into()
            }),
            jev_api_key: opt_env("JEV_API_KEY").unwrap_or_default(),
            jev_model: opt_env("JEV_MODEL").unwrap_or_else(|| "decision-model".into()),
            jev_google_endpoint: opt_env("JEV_GOOGLE_ENDPOINT").unwrap_or_default(),
            jev_google_proxy_secret: opt_env("JEV_GOOGLE_PROXY_SECRET").unwrap_or_default(),
            jev_google_api_key: opt_env("JEV_GOOGLE_API_KEY").unwrap_or_default(),
            jev_google_model: opt_env("JEV_GOOGLE_MODEL")
                .unwrap_or_else(|| "gemini-decision-1".into()),
            private_persona_file: PathBuf::from(
                opt_env("PRIVATE_PERSONA_FILE").unwrap_or_else(|| "./prompts/private_persona.md".into()),
            ),
            group_persona_file: PathBuf::from(
                opt_env("GROUP_PERSONA_FILE").unwrap_or_else(|| "./prompts/group_persona.md".into()),
            ),
            group_rules_file: PathBuf::from(
                opt_env("GROUP_RULES_FILE").unwrap_or_else(|| "./prompts/group_speaking_rules.md".into()),
            ),
            random_reply_rate: parse_num("RANDOM_REPLY_RATE", 0.05)?,
            min_random_text_chars: parse_num("MIN_RANDOM_TEXT_CHARS", 2)?,
            random_reply_cooldown_seconds: parse_num("RANDOM_REPLY_COOLDOWN_SECONDS", 0)?,
            random_reply_daily_limit: parse_num("RANDOM_REPLY_DAILY_LIMIT", 100)?,
            enable_dynamic_sleep: parse_bool("ENABLE_DYNAMIC_SLEEP", true)?,
            stamina_max: parse_num("STAMINA_MAX", 10)?,
            stamina_refill_secs: parse_num("STAMINA_REFILL_SECS", 1440)?,
            overheat_window_secs: parse_num("OVERHEAT_WINDOW_SECS", 1800)?,
            overheat_chime_threshold: parse_num("OVERHEAT_CHIME_THRESHOLD", 5)?,
            light_sleep_min_secs: parse_num("LIGHT_SLEEP_MIN_SECS", 2700)?,
            light_sleep_max_secs: parse_num("LIGHT_SLEEP_MAX_SECS", 3300)?,
            private_daily_limit: parse_num("PRIVATE_DAILY_LIMIT", 40)?,
            group_daily_limit: parse_num("GROUP_DAILY_LIMIT", 90)?,
            group_random_soft_stop_calls: parse_num("GROUP_RANDOM_SOFT_STOP_CALLS", 76)?,
            model_call_daily_limit: parse_num("MODEL_CALL_DAILY_LIMIT", 120)?,
            user_cooldown_seconds: parse_num("USER_COOLDOWN_SECONDS", 20)?,
            private_cooldown_seconds: parse_num("PRIVATE_COOLDOWN_SECONDS", 0)?,
            group_followup_window_seconds: parse_num("GROUP_FOLLOWUP_WINDOW_SECONDS", 45)?,
            group_followup_max_turns: parse_num("GROUP_FOLLOWUP_MAX_TURNS", 3)?,
            group_followup_cooldown_seconds: parse_num("GROUP_FOLLOWUP_COOLDOWN_SECONDS", 5)?,
            group_followup_probs: parse_float_csv("GROUP_FOLLOWUP_PROBS", &[0.60, 0.30, 0.10])?,
            group_burst_cooldown_seconds: parse_num("GROUP_BURST_COOLDOWN_SECONDS", 45)?,
            group_debounce_ms: parse_num("GROUP_DEBOUNCE_MS", 6000)?,
            private_debounce_ms: parse_num("PRIVATE_DEBOUNCE_MS", 1500)?,
            group_context_messages: parse_num("GROUP_CONTEXT_MESSAGES", group_window_max)?
                .max(group_window_max),
            model_context_messages: parse_num("MODEL_CONTEXT_MESSAGES", group_window_min)?,
            message_ttl_seconds: parse_num("MESSAGE_TTL_SECONDS", 60)?,
            global_concurrency: parse_num("GLOBAL_CONCURRENCY", 2)?,
            model_timeout_seconds: parse_num("MODEL_TIMEOUT_SECONDS", 90)?,
            casual_thinking_budget: parse_num("CASUAL_THINKING_BUDGET", 512)?,
            max_reply_segments: parse_num("MAX_REPLY_SEGMENTS", 4)?,
            max_segment_chars: parse_num("MAX_SEGMENT_CHARS", 600)?,
            forward_fold_chars: parse_num("FORWARD_FOLD_CHARS", 260)?,
            group_random_max_chars: parse_num("GROUP_RANDOM_MAX_CHARS", 0)?,
            banned_cliches: load_banned_cliches(),
            enable_image: parse_bool("ENABLE_IMAGE", false)?,
            enable_video: parse_bool("ENABLE_VIDEO", false)?,
            vcp_omni_agent: opt_env("VCP_OMNI_AGENT").unwrap_or_else(|| "qwen3.8-omni-flash".into()),
            video_max_bytes: parse_num("VIDEO_MAX_BYTES", 36_700_160)?,
            video_max_duration_secs: parse_num("VIDEO_MAX_DURATION_SECS", 3600)?,
            video_daily_limit: parse_num("VIDEO_DAILY_LIMIT", 30)?,
            dashscope_uploads_endpoint: opt_env("DASHSCOPE_UPLOADS_ENDPOINT")
                .unwrap_or_else(|| "https://dashscope.aliyuncs.com/api/v1/uploads".into()),
            enable_asr: parse_bool("ENABLE_ASR", false)?,
            enable_tts: parse_bool("ENABLE_TTS", false)?,
            tts_endpoint: opt_env("TTS_ENDPOINT").unwrap_or_else(|| {
                "https://dashscope.aliyuncs.com/api/v1/services/audio/tts/SpeechSynthesizer".into()
            }),
            tts_model: opt_env("TTS_MODEL").unwrap_or_else(|| "qwen-audio-3.1-tts-plus".into()),
            tts_voice_id: opt_env("TTS_VOICE_ID").unwrap_or_default(),
            tts_max_chars: parse_num("TTS_MAX_CHARS", 90)?,
            tts_daily_limit: parse_num("TTS_DAILY_LIMIT", 25)?,
            tts_cooldown_seconds: parse_num("TTS_COOLDOWN_SECONDS", 120)?,
            enable_image_gen: parse_bool("ENABLE_IMAGE_GEN", false)?,
            image_gen_endpoint: opt_env("IMAGE_GEN_ENDPOINT").unwrap_or_else(|| {
                "https://dashscope.aliyuncs.com/api/v1/services/aigc/multimodal-generation/generation".into()
            }),
            image_gen_model: opt_env("IMAGE_GEN_MODEL").unwrap_or_else(|| "qwen-image-3.5".into()),
            image_gen_default_size: opt_env("IMAGE_GEN_DEFAULT_SIZE")
                .unwrap_or_else(|| "1024*1024".into()),
            image_gen_daily_limit: parse_num("IMAGE_GEN_DAILY_LIMIT", 10)?,
            image_gen_cooldown_seconds: parse_num("IMAGE_GEN_COOLDOWN_SECONDS", 180)?,
            enable_web_search: parse_bool("ENABLE_WEB_SEARCH", true)?,
            serper_api_key: opt_env("SERPER_API_KEY").unwrap_or_default(),
            serper_endpoint: opt_env("SERPER_ENDPOINT")
                .unwrap_or_else(|| "https://google.serper.dev/search".into()),
            serpapi_api_key: opt_env("SERPAPI_API_KEY").unwrap_or_default(),
            serpapi_endpoint: opt_env("SERPAPI_ENDPOINT")
                .unwrap_or_else(|| "https://serpapi.com/search.json".into()),
            anysearch_enabled: parse_bool("ANYSEARCH_ENABLED", false)?,
            anysearch_endpoint: opt_env("ANYSEARCH_ENDPOINT")
                .unwrap_or_else(|| "https://api.anysearch.com/v1/search".into()),
            anysearch_api_key: opt_env("ANYSEARCH_API_KEY").unwrap_or_default(),
            anysearch_timeout_ms: parse_num("ANYSEARCH_TIMEOUT_MS", 4500)?,
            tavily_api_key: opt_env("TAVILY_API_KEY").unwrap_or_default(),
            tavily_endpoint: opt_env("TAVILY_ENDPOINT")
                .unwrap_or_else(|| "https://api.tavily.com/search".into()),
            tavily_extract_endpoint: opt_env("TAVILY_EXTRACT_ENDPOINT")
                .unwrap_or_else(|| "https://api.tavily.com/extract".into()),
            enable_web_fetch: parse_bool("ENABLE_WEB_FETCH", true)?,
            web_fetch_max_chars: parse_num("WEB_FETCH_MAX_CHARS", 3000)?,
            image_max_bytes: parse_num("IMAGE_MAX_BYTES", 10_485_760)?,
            max_images_per_message: parse_num("MAX_IMAGES_PER_MESSAGE", 4)?,
            media_concurrency: parse_num("MEDIA_CONCURRENCY", 2)?,
            allow_local_fetch_for_tests: false,
            data_dir: PathBuf::from(opt_env("DATA_DIR").unwrap_or_else(|| "./data".into())),
            timezone_offset_hours: parse_num("TIMEZONE_OFFSET_HOURS", 8)?,
        };
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn bot_primary_name(&self) -> &str {
        self.bot_aliases
            .first()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .unwrap_or("小星")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::env;

    struct EnvGuard(Vec<(&'static str, Option<String>)>);

    impl EnvGuard {
        fn new(keys: &[&'static str]) -> Self {
            Self(keys.iter().map(|&k| (k, env::var(k).ok())).collect())
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            for (k, prev) in &self.0 {
                match prev {
                    Some(v) => env::set_var(k, v),
                    None => env::remove_var(k),
                }
            }
        }
    }

    #[test]
    fn from_env_defaults_use_formal_jev_model_and_auto_split_distill() {
        let _guard = EnvGuard::new(&[
            "ONEBOT_TOKEN",
            "BOT_QQ",
            "OWNER_QQ",
            "VCP_BASE_URL",
            "VCP_API_KEY",
            "VCP_PRIVATE_BASE_URL",
            "VCP_GROUP_BASE_URL",
            "VCP_PRIVATE_API_KEY",
            "VCP_GROUP_API_KEY",
            "JEV_ENDPOINT",
            "JEV_MODEL",
            "MEMORY_DISTILL_MODEL",
        ]);
        env::set_var("ONEBOT_TOKEN", "test-secret-token-123456");
        env::set_var("BOT_QQ", "10001");
        env::set_var("OWNER_QQ", "20002");
        env::set_var(
            "VCP_BASE_URL",
            "https://dashscope.aliyuncs.com/compatible-mode",
        );
        env::set_var("VCP_API_KEY", "test-vcp-key");
        for k in [
            "VCP_PRIVATE_BASE_URL",
            "VCP_GROUP_BASE_URL",
            "VCP_PRIVATE_API_KEY",
            "VCP_GROUP_API_KEY",
            "JEV_ENDPOINT",
            "JEV_MODEL",
            "MEMORY_DISTILL_MODEL",
        ] {
            env::remove_var(k);
        }

        let cfg = BridgeConfig::from_env().expect("minimal env should parse");
        assert!(
            cfg.memory_distill_model.is_empty(),
            "MEMORY_DISTILL_MODEL unset must default to empty so DashScope defaults to qwen3.7-plus"
        );
        assert_eq!(cfg.jev_model, "decision-model");
        assert_eq!(
            cfg.jev_endpoint,
            "https://trial.cn-beijing.maas.aliyuncs.com/compatible-mode/v1/systemone"
        );
    }
}
