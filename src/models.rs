use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Scene {
    Private,
    Group,
}

impl Scene {
    pub fn as_str(&self) -> &'static str {
        match self {
            Scene::Private => "private",
            Scene::Group => "group",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TriggerKind {
    PrivateChat,
    GroupMention,
    GroupFollowUp,
    GroupRandom,
}

impl TriggerKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            TriggerKind::PrivateChat => "private_chat",
            TriggerKind::GroupMention => "group_mention",
            TriggerKind::GroupFollowUp => "group_followup",
            TriggerKind::GroupRandom => "group_random",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaKind {
    Image,
    Record,
    File,
    Video,
    Forward,
    Other(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaAttachment {
    pub kind: MediaKind,
    pub url: Option<String>,
    pub file: Option<String>,
    #[serde(default)]
    pub is_sticker: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NormalizedMessage {
    pub event_id: String,
    pub platform_message_id: String,
    pub dedup_key: String,
    pub scene: Scene,
    pub group_id: Option<String>,
    pub sender_id: String,
    pub sender_name: String,
    pub timestamp: i64,
    pub text: String,
    pub mention_bot: bool,
    #[serde(default)]
    pub mentioned_targets: Vec<String>,
    #[serde(default)]
    pub mentioned_qqs: Vec<String>,
    #[serde(default)]
    pub is_pure_forward: bool,
    pub reply_to_message: bool,
    pub reply_to_message_id: Option<String>,
    pub name_matched: bool,
    pub media: Vec<MediaAttachment>,
    pub has_non_text_segment: bool,
    pub raw_event_hash: String,
}

impl NormalizedMessage {
    /// 会话映射键：`private_<OWNER_QQ>` 或 `group_<GROUP_ID>`
    pub fn session_key(&self) -> String {
        match self.scene {
            Scene::Private => format!("private_{}", self.sender_id),
            Scene::Group => format!(
                "group_{}",
                self.group_id.as_deref().unwrap_or("unknown_group")
            ),
        }
    }

    pub fn target_id(&self) -> &str {
        match self.scene {
            Scene::Private => &self.sender_id,
            Scene::Group => self.group_id.as_deref().unwrap_or(""),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct VcpUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    #[serde(default)]
    pub cache_hit_tokens: u64,
    #[serde(default)]
    pub cache_miss_tokens: u64,
    #[serde(default)]
    pub cache_write_tokens: u64,
    #[serde(default)]
    pub cache_write_1h_tokens: u64,
    #[serde(default)]
    pub relay_input_tokens: u64,
    #[serde(default)]
    pub relay_output_tokens: u64,
    #[serde(default)]
    pub relay_cache_hit_tokens: u64,
}

impl VcpUsage {
    pub fn add_assign(&mut self, other: &VcpUsage) {
        self.input_tokens = self.input_tokens.saturating_add(other.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(other.output_tokens);
        self.cache_hit_tokens = self.cache_hit_tokens.saturating_add(other.cache_hit_tokens);
        self.cache_miss_tokens = self.cache_miss_tokens.saturating_add(other.cache_miss_tokens);
        self.cache_write_tokens = self.cache_write_tokens.saturating_add(other.cache_write_tokens);
        self.cache_write_1h_tokens = self
            .cache_write_1h_tokens
            .saturating_add(other.cache_write_1h_tokens);
        self.relay_input_tokens = self.relay_input_tokens.saturating_add(other.relay_input_tokens);
        self.relay_output_tokens = self.relay_output_tokens.saturating_add(other.relay_output_tokens);
        self.relay_cache_hit_tokens = self
            .relay_cache_hit_tokens
            .saturating_add(other.relay_cache_hit_tokens);
    }

    pub fn is_empty(&self) -> bool {
        self.input_tokens == 0
            && self.output_tokens == 0
            && self.relay_input_tokens == 0
            && self.relay_output_tokens == 0
    }
}

#[derive(Debug, Clone)]
pub struct GeneratedImageAttachment {
    pub image_url: String,
    pub guard: crate::store::ImageGenReserveGuard,
}

#[derive(Debug, Clone)]
pub struct VcpResult {
    pub raw_text: String,
    pub usage: VcpUsage,
    pub model: String,
    pub generated_images: Vec<GeneratedImageAttachment>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FormattedReply {
    /// 正常发送（已剥离思考内容并按需拆分为最多 N 段）
    Reply(Vec<String>),
    /// 命中标准 `<NO_REPLY>` 静默协议，不发送到 QQ
    Silent,
    /// `<NO_REPLY>` 与其他文本混杂异常，丢弃并记录告警，绝不外发
    MixedMarkerAnomaly,
    /// 主动随机插话命中八股黑名单、列清单或超长小作文，由管家硬性捂嘴拦截
    ClicheOrEssayVetoed(&'static str),
    /// 清洗后为空内容，忽略不发
    EmptyAnomaly,
}
