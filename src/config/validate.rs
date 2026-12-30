use super::{BridgeConfig, ConfigError};

impl BridgeConfig {
    pub fn validate(&self) -> Result<(), ConfigError> {
        self.validate_identity_and_auth()?;
        self.validate_endpoints()?;
        self.validate_limits_and_windows()?;
        Ok(())
    }

    fn validate_identity_and_auth(&self) -> Result<(), ConfigError> {
        let token = self.onebot_token.trim();
        if token.is_empty() {
            return Err(ConfigError::MissingRequired("ONEBOT_TOKEN"));
        }
        if token == "change-me-to-a-long-random-secret" || token.len() < 8 {
            return Err(ConfigError::InsecureValue(
                "ONEBOT_TOKEN 不能使用示例占位值，且长度至少为 8 位，拒绝无鉴权/弱鉴权启动",
            ));
        }
        if !self.onebot_ws_path.starts_with('/') {
            return Err(ConfigError::InvalidValue {
                key: "ONEBOT_WS_PATH",
                reason: "必须以 / 开头".to_string(),
            });
        }
        validate_qq("BOT_QQ", &self.bot_qq)?;
        validate_qq("OWNER_QQ", &self.owner_qq)?;
        if self.bot_qq == self.owner_qq {
            return Err(ConfigError::InvalidValue {
                key: "BOT_QQ",
                reason: "机器人小号不能与主号 OWNER_QQ 相同".to_string(),
            });
        }
        for gid in &self.allowed_group_ids {
            validate_qq("ALLOWED_GROUP_IDS", gid)?;
        }
        for qq in &self.blocked_bot_qq {
            validate_qq("BLOCKED_BOT_QQ", qq)?;
        }
        for qq in &self.peer_bot_qq {
            validate_qq("PEER_BOT_QQ", qq)?;
        }
        if self.vcp_private_api_key.trim().is_empty() {
            return Err(ConfigError::MissingRequired("VCP_PRIVATE_API_KEY"));
        }
        if self.vcp_group_api_key.trim().is_empty() {
            return Err(ConfigError::MissingRequired("VCP_GROUP_API_KEY"));
        }
        Ok(())
    }

    fn validate_endpoints(&self) -> Result<(), ConfigError> {
        validate_http_url("VCP_PRIVATE_BASE_URL", &self.vcp_private_base_url)?;
        validate_http_url("VCP_GROUP_BASE_URL", &self.vcp_group_base_url)?;
        validate_optional_http_url("JEV_ENDPOINT", &self.jev_endpoint)?;
        validate_optional_http_url("JEV_GOOGLE_ENDPOINT", &self.jev_google_endpoint)?;
        validate_optional_http_url("SERPER_ENDPOINT", &self.serper_endpoint)?;
        validate_optional_http_url("SERPAPI_ENDPOINT", &self.serpapi_endpoint)?;
        validate_optional_http_url("ANYSEARCH_ENDPOINT", &self.anysearch_endpoint)?;
        validate_optional_http_url("TAVILY_ENDPOINT", &self.tavily_endpoint)?;
        validate_optional_http_url("TAVILY_EXTRACT_ENDPOINT", &self.tavily_extract_endpoint)?;
        validate_optional_http_url("DASHSCOPE_UPLOADS_ENDPOINT", &self.dashscope_uploads_endpoint)?;
        validate_optional_http_url("IMAGE_GEN_ENDPOINT", &self.image_gen_endpoint)?;
        if self.enable_image_gen {
            validate_http_url("IMAGE_GEN_ENDPOINT", &self.image_gen_endpoint)?;
            if self.image_gen_model.trim().is_empty() {
                return Err(ConfigError::InvalidValue {
                    key: "IMAGE_GEN_MODEL",
                    reason: "开启 ENABLE_IMAGE_GEN 时必须填写有效的生图模型名".to_string(),
                });
            }
        }
        if self.enable_tts {
            validate_http_url("TTS_ENDPOINT", &self.tts_endpoint)?;
            let vid = self.tts_voice_id.trim();
            if self.tts_model.trim().is_empty()
                || vid.is_empty()
                || vid == "your-custom-voice-design-id"
            {
                return Err(ConfigError::InvalidValue {
                    key: "TTS_MODEL / TTS_VOICE_ID",
                    reason: "开启 ENABLE_TTS 时必须填写有效的语音模型和音色 ID（不能留空或示例占位符）"
                        .to_string(),
                });
            }
        }
        Ok(())
    }

    fn validate_limits_and_windows(&self) -> Result<(), ConfigError> {
        if !self.random_reply_rate.is_finite() || !(0.0..=1.0).contains(&self.random_reply_rate) {
            return Err(ConfigError::InvalidValue {
                key: "RANDOM_REPLY_RATE",
                reason: "必须在 0.0 到 1.0 之间".to_string(),
            });
        }
        if self.group_window_min == 0 || self.group_window_max < self.group_window_min {
            return Err(ConfigError::InvalidValue {
                key: "GROUP_WINDOW_MIN / GROUP_WINDOW_MAX",
                reason: "必须满足 1 <= GROUP_WINDOW_MIN <= GROUP_WINDOW_MAX".to_string(),
            });
        }
        if self.bot_self_memory_max > 0 && self.bot_self_memory_max < self.bot_self_memory_min {
            return Err(ConfigError::InvalidValue {
                key: "BOT_SELF_MEMORY_MIN / BOT_SELF_MEMORY_MAX",
                reason: "开启 BOT_SELF_MEMORY_MAX 时必须满足 BOT_SELF_MEMORY_MIN <= BOT_SELF_MEMORY_MAX".to_string(),
            });
        }
        if self.private_window_min == 0 || self.private_window_max < self.private_window_min {
            return Err(ConfigError::InvalidValue {
                key: "PRIVATE_WINDOW_MIN / PRIVATE_WINDOW_MAX",
                reason: "必须满足 1 <= PRIVATE_WINDOW_MIN <= PRIVATE_WINDOW_MAX".to_string(),
            });
        }
        if self.group_context_messages == 0 || self.model_context_messages == 0 {
            return Err(ConfigError::InvalidValue {
                key: "GROUP_CONTEXT_MESSAGES / MODEL_CONTEXT_MESSAGES",
                reason: "必须大于等于 1".to_string(),
            });
        }
        if self.global_concurrency == 0 || self.model_timeout_seconds == 0 {
            return Err(ConfigError::InvalidValue {
                key: "GLOBAL_CONCURRENCY / MODEL_TIMEOUT_SECONDS",
                reason: "并发上限与模型超时均必须大于等于 1".to_string(),
            });
        }
        if self.enable_image && self.image_max_bytes == 0 {
            return Err(ConfigError::InvalidValue {
                key: "IMAGE_MAX_BYTES",
                reason: "开启图片理解时 IMAGE_MAX_BYTES 必须大于 0".to_string(),
            });
        }
        if self.memory_distill_min_interval_secs < 0
            || self.user_cooldown_seconds < 0
            || self.private_cooldown_seconds < 0
            || self.random_reply_cooldown_seconds < 0
            || self.image_gen_cooldown_seconds < 0
            || self.message_ttl_seconds < 0
            || self.light_sleep_min_secs < 0
            || self.light_sleep_max_secs < self.light_sleep_min_secs
        {
            return Err(ConfigError::InvalidValue {
                key: "COOLDOWN / SLEEP / TTL",
                reason: "冷却时间、TTL 与休眠参数不能为负且下限不能超过上限".to_string(),
            });
        }
        if self.anysearch_timeout_ms < 500 || self.web_fetch_max_chars < 500 {
            return Err(ConfigError::InvalidValue {
                key: "ANYSEARCH_TIMEOUT_MS / WEB_FETCH_MAX_CHARS",
                reason: "超时或单页抓取上限不能小于 500".to_string(),
            });
        }
        if self.max_reply_segments == 0 || self.max_segment_chars < 20 {
            return Err(ConfigError::InvalidValue {
                key: "MAX_REPLY_SEGMENTS / MAX_SEGMENT_CHARS",
                reason: "分段配置过小".to_string(),
            });
        }
        if !(-12..=14).contains(&self.timezone_offset_hours) {
            return Err(ConfigError::InvalidValue {
                key: "TIMEZONE_OFFSET_HOURS",
                reason: "时区偏移必须在 -12 到 +14 之间".to_string(),
            });
        }
        Ok(())
    }
}

fn validate_qq(key: &'static str, qq: &str) -> Result<(), ConfigError> {
    let trimmed = qq.trim();
    if trimmed.len() < 5 || trimmed.len() > 15 || !trimmed.chars().all(|c| c.is_ascii_digit()) {
        return Err(ConfigError::InvalidValue {
            key,
            reason: format!("QQ 号或群号格式不合法: {trimmed}"),
        });
    }
    Ok(())
}

fn validate_http_url(key: &'static str, url: &str) -> Result<(), ConfigError> {
    let trimmed = url.trim();
    if !(trimmed.starts_with("http://") || trimmed.starts_with("https://")) {
        return Err(ConfigError::InvalidValue {
            key,
            reason: format!("必须以 http:// 或 https:// 开头: {trimmed}"),
        });
    }
    Ok(())
}

fn validate_optional_http_url(key: &'static str, url: &str) -> Result<(), ConfigError> {
    if url.trim().is_empty() {
        return Ok(());
    }
    validate_http_url(key, url)
}
