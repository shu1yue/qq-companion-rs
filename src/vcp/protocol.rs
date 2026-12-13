use crate::models::VcpUsage;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Serialize)]
pub(super) struct CacheControl {
    #[serde(rename = "type")]
    pub(super) kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) ttl: Option<&'static str>,
}

impl CacheControl {
    pub(super) const fn ephemeral() -> Self {
        Self {
            kind: "ephemeral",
            ttl: None,
        }
    }

    pub(super) const fn ephemeral_5m() -> Self {
        Self {
            kind: "ephemeral",
            ttl: Some("5m"),
        }
    }

    pub(super) const fn ephemeral_1h() -> Self {
        Self {
            kind: "ephemeral",
            ttl: Some("1h"),
        }
    }
}

#[derive(Debug, Serialize)]
pub(super) struct DashScopeSearchOptions {
    pub(super) search_strategy: &'static str,
    pub(super) forced_search: bool,
}

#[derive(Debug, Serialize)]
pub(super) struct ResponseFormat {
    #[serde(rename = "type")]
    pub(super) kind: &'static str,
}

impl ResponseFormat {
    pub(super) const fn json_object() -> Self {
        Self {
            kind: "json_object",
        }
    }
}

#[derive(Debug, Serialize)]
pub(super) struct ChatCompletionRequest<'a> {
    pub(super) model: &'a str,
    pub(super) messages: &'a [ChatMessage],
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) tools: Option<&'a [Value]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) tool_choice: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) response_format: Option<ResponseFormat>,
    pub(super) stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) enable_thinking: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) thinking_budget: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) enable_search: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) search_options: Option<DashScopeSearchOptions>,
    pub(super) user: &'a str,
}

#[derive(Debug, Clone, Serialize)]
pub(super) struct ChatMessage {
    pub(super) role: String,
    pub(super) content: MessageContent,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) tool_calls: Option<Vec<AssistantToolCall>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) tool_call_id: Option<String>,
}

impl ChatMessage {
    pub(super) fn text(role: impl Into<String>, text: impl Into<String>) -> Self {
        Self {
            role: role.into(),
            content: MessageContent::Text(text.into()),
            tool_calls: None,
            tool_call_id: None,
        }
    }

    pub(super) fn with_content(role: impl Into<String>, content: MessageContent) -> Self {
        Self {
            role: role.into(),
            content,
            tool_calls: None,
            tool_call_id: None,
        }
    }

    pub(super) fn assistant_tool_calls(
        content: String,
        tool_calls: Vec<AssistantToolCall>,
    ) -> Self {
        Self {
            role: "assistant".to_string(),
            content: MessageContent::Text(content),
            tool_calls: Some(tool_calls),
            tool_call_id: None,
        }
    }

    pub(super) fn tool_result(tool_call_id: String, content: String) -> Self {
        Self {
            role: "tool".to_string(),
            content: MessageContent::Text(content),
            tool_calls: None,
            tool_call_id: Some(tool_call_id),
        }
    }

    pub(super) fn tool_result_cached_5m(tool_call_id: String, content: String) -> Self {
        Self {
            role: "tool".to_string(),
            content: MessageContent::Parts(vec![ContentPart::cached_text_5m(content)]),
            tool_calls: None,
            tool_call_id: Some(tool_call_id),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub(super) enum MessageContent {
    Text(String),
    Parts(Vec<ContentPart>),
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(super) enum ContentPart {
    Text {
        text: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },
    ImageUrl {
        image_url: ImageUrlDetail,
        #[serde(skip_serializing_if = "Option::is_none")]
        max_pixels: Option<u32>,
    },
}

impl ContentPart {
    pub(super) fn text(text: impl Into<String>) -> Self {
        Self::Text {
            text: text.into(),
            cache_control: None,
        }
    }

    pub(super) fn cached_text(text: impl Into<String>) -> Self {
        Self::Text {
            text: text.into(),
            cache_control: Some(CacheControl::ephemeral()),
        }
    }

    pub(super) fn cached_text_5m(text: impl Into<String>) -> Self {
        Self::Text {
            text: text.into(),
            cache_control: Some(CacheControl::ephemeral_5m()),
        }
    }

    pub(super) fn cached_text_1h(text: impl Into<String>) -> Self {
        Self::Text {
            text: text.into(),
            cache_control: Some(CacheControl::ephemeral_1h()),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub(super) struct ImageUrlDetail {
    pub(super) url: String,
}

#[derive(Debug, Deserialize)]
pub(super) struct ChatCompletionResponse {
    pub(super) choices: Vec<ChoiceItem>,
    #[serde(default)]
    pub(super) usage: Option<ApiUsage>,
}

#[derive(Debug, Deserialize)]
pub(super) struct ChoiceItem {
    pub(super) message: ChoiceMessage,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub(super) struct AssistantToolCall {
    pub(super) id: String,
    #[serde(rename = "type", default = "default_tool_call_type")]
    pub(super) call_type: String,
    pub(super) function: AssistantFunctionCall,
}

fn default_tool_call_type() -> String {
    "function".to_string()
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub(super) struct AssistantFunctionCall {
    pub(super) name: String,
    #[serde(default)]
    pub(super) arguments: String,
}

#[derive(Debug, Deserialize)]
pub(super) struct ChoiceMessage {
    #[serde(default)]
    pub(super) content: Option<String>,
    #[serde(default)]
    pub(super) tool_calls: Option<Vec<AssistantToolCall>>,
}

#[derive(Debug, Deserialize, Default)]
pub(super) struct CacheCreationDetails {
    #[serde(default)]
    pub(super) ephemeral_5m_input_tokens: Option<u64>,
    #[serde(default)]
    pub(super) ephemeral_1h_input_tokens: Option<u64>,
}

#[derive(Debug, Deserialize, Default)]
pub(super) struct PromptTokensDetails {
    #[serde(default)]
    pub(super) cached_tokens: Option<u64>,
    #[serde(default)]
    pub(super) cache_creation_input_tokens: Option<u64>,
    #[serde(default)]
    pub(super) cache_creation: Option<CacheCreationDetails>,
}

#[derive(Debug, Deserialize)]
pub(super) struct ApiUsage {
    #[serde(default)]
    pub(super) prompt_tokens: u64,
    #[serde(default)]
    pub(super) completion_tokens: u64,
    #[serde(default)]
    pub(super) prompt_cache_hit_tokens: Option<u64>,
    #[serde(default)]
    pub(super) prompt_cache_miss_tokens: Option<u64>,
    #[serde(default)]
    pub(super) cache_creation_input_tokens: Option<u64>,
    #[serde(default)]
    pub(super) prompt_tokens_details: Option<PromptTokensDetails>,
}

pub(super) fn extract_api_usage(api_usage: Option<ApiUsage>) -> VcpUsage {
    let Some(u) = api_usage else {
        return VcpUsage::default();
    };
    let hit = u
        .prompt_cache_hit_tokens
        .or_else(|| u.prompt_tokens_details.as_ref().and_then(|d| d.cached_tokens))
        .unwrap_or(0);
    let write_1h = u
        .prompt_tokens_details
        .as_ref()
        .and_then(|d| d.cache_creation.as_ref())
        .and_then(|c| c.ephemeral_1h_input_tokens)
        .unwrap_or(0);
    let write = u
        .cache_creation_input_tokens
        .filter(|&v| v > 0)
        .or_else(|| {
            u.prompt_tokens_details
                .as_ref()
                .and_then(|d| d.cache_creation_input_tokens)
                .filter(|&v| v > 0)
        })
        .or_else(|| {
            u.prompt_tokens_details.as_ref().and_then(|d| {
                d.cache_creation.as_ref().map(|c| {
                    c.ephemeral_5m_input_tokens.unwrap_or(0)
                        + c.ephemeral_1h_input_tokens.unwrap_or(0)
                })
            })
        })
        .unwrap_or(0)
        .max(write_1h);
    let miss = u
        .prompt_cache_miss_tokens
        .unwrap_or_else(|| u.prompt_tokens.saturating_sub(hit));
    VcpUsage {
        input_tokens: u.prompt_tokens,
        output_tokens: u.completion_tokens,
        cache_hit_tokens: hit,
        cache_miss_tokens: miss,
        cache_write_tokens: write,
        cache_write_1h_tokens: write_1h,
        relay_input_tokens: 0,
        relay_output_tokens: 0,
        relay_cache_hit_tokens: 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_nested_dashscope_cache_creation_tokens() {
        let raw = serde_json::json!({
            "prompt_tokens": 5000,
            "completion_tokens": 120,
            "prompt_tokens_details": {
                "cached_tokens": 1000,
                "cache_creation": {
                    "ephemeral_5m_input_tokens": 2400,
                    "ephemeral_1h_input_tokens": 600
                }
            }
        });
        let parsed: ApiUsage = serde_json::from_value(raw).unwrap();
        let u = extract_api_usage(Some(parsed));
        assert_eq!(u.cache_hit_tokens, 1000);
        assert_eq!(u.cache_write_tokens, 3000);
        assert_eq!(u.cache_write_1h_tokens, 600);
        assert_eq!(u.cache_miss_tokens, 4000);
    }
}
