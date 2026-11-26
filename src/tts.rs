use crate::config::BridgeConfig;
use crate::formatter::strip_tts_non_qwen_tags;
use crate::net::{read_bytes_limited, read_text_strict_limited, SafeHttpClient};
use crate::util::truncate_chars;
use crate::vcp::VcpError;
use std::time::Duration;

const DEFAULT_QWEN_AUDIO_INSTRUCTION: &str =
    "语调自然抑扬顿挫、情感鲜活，带清冷御姐的轻快调侃与层次感";
const TTS_AUDIO_MAX_BYTES: usize = 12 * 1024 * 1024;
const TTS_JSON_MAX_BYTES: usize = 16 * 1024 * 1024;

/// 标准化百炼 SpeechSynthesizer 端点（若旧配置仍指向 multimodal-generation 则平滑纠偏）
pub fn resolve_tts_endpoint(configured_endpoint: &str, model: &str) -> String {
    let trimmed = configured_endpoint.trim();
    let lower = model.trim().to_ascii_lowercase();
    if (lower.starts_with("qwen-audio-") || lower.starts_with("cosyvoice-"))
        && trimmed.contains("/api/v1/services/aigc/multimodal-generation/generation")
    {
        return trimmed.replace(
            "/api/v1/services/aigc/multimodal-generation/generation",
            "/api/v1/services/audio/tts/SpeechSynthesizer",
        );
    }
    trimmed.to_string()
}

/// 纯百炼 Qwen-Audio SpeechSynthesizer 语音合成客户端：
/// - 彻底移除旧 MiniMax 分支；
/// - 使用 `SafeHttpClient` 进行有界音频下载（上限 12MB，校验非空）；
/// - 幂等音频 URL 下载遇瞬断自动轻重试 1 次（避免白白浪费已计费的合成请求）；
/// - 规范化 `base64://` 前缀避免重复拼接。
pub async fn synthesize_speech_base64(
    api_http: &SafeHttpClient,
    audio_http: &SafeHttpClient,
    cfg: &BridgeConfig,
    text: &str,
    instruction: Option<&str>,
) -> Result<String, VcpError> {
    let spoken = strip_tts_non_qwen_tags(text.trim());
    if spoken.is_empty() {
        return Err(VcpError::EmptyChoices);
    }
    let api_key = if !cfg.vcp_group_api_key.trim().is_empty() {
        cfg.vcp_group_api_key.trim()
    } else {
        cfg.vcp_private_api_key.trim()
    };
    let model = cfg.tts_model.trim();
    let voice = cfg.tts_voice_id.trim();
    let endpoint = resolve_tts_endpoint(&cfg.tts_endpoint, model);
    let effective_instruction = instruction
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| truncate_chars(s, 48))
        .unwrap_or_else(|| DEFAULT_QWEN_AUDIO_INSTRUCTION.to_string());

    let payload = serde_json::json!({
        "model": model,
        "input": {
            "text": spoken,
            "voice": voice,
            "instruction": effective_instruction,
            "format": "mp3",
            "sample_rate": 24000
        }
    });

    let resp = api_http
        .raw()
        .post(&endpoint)
        .bearer_auth(api_key)
        .timeout(Duration::from_secs(18))
        .json(&payload)
        .send()
        .await?;

    let status = resp.status();
    if !status.is_success() {
        let err_text = read_text_strict_limited(resp, 64 * 1024)
            .await
            .unwrap_or_default();
        return Err(VcpError::HttpStatus {
            status: status.as_u16(),
            body_summary: truncate_chars(&err_text, 240),
        });
    }

    let raw_json = read_text_strict_limited(resp, TTS_JSON_MAX_BYTES)
        .await
        .map_err(|e| VcpError::HttpStatus {
            status: 502,
            body_summary: format!("读取 TTS 响应失败: {e}"),
        })?;
    let val: serde_json::Value = serde_json::from_str(&raw_json).map_err(|e| VcpError::HttpStatus {
        status: 502,
        body_summary: format!("解析 TTS JSON 失败: {e}"),
    })?;

    if let Some(audio_url) = val
        .pointer("/output/audio/url")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let bytes = download_tts_audio_with_retry(audio_http, audio_url).await?;
        let b64 = crate::media::base64_encode(&bytes);
        return Ok(format!("base64://{b64}"));
    }

    if let Some(b64_raw) = val
        .pointer("/output/audio/data")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Ok(normalize_audio_base64_uri(b64_raw));
    }

    Err(VcpError::EmptyChoices)
}

async fn download_tts_audio_with_retry(
    audio_http: &SafeHttpClient,
    audio_url: &str,
) -> Result<Vec<u8>, VcpError> {
    let mut last_err = String::new();
    for attempt in 0..2 {
        match audio_http.get_with_safe_redirects(audio_url, 3, None).await {
            Ok((resp, _)) if resp.status().is_success() => {
                match read_bytes_limited(resp, TTS_AUDIO_MAX_BYTES).await {
                    Ok(bytes) if !bytes.is_empty() => return Ok(bytes),
                    Ok(_) => last_err = "TTS 音频文件为空".to_string(),
                    Err(e) => {
                        let policy = e.is_policy_rejection();
                        last_err = format!("读取 TTS 音频失败: {e}");
                        if policy {
                            break;
                        }
                    }
                }
            }
            Ok((resp, _)) => {
                last_err = format!("下载 TTS 音频返回状态码 {}", resp.status().as_u16());
            }
            Err(e) => {
                let policy = e.is_policy_rejection();
                last_err = format!("下载 TTS 音频网络失败: {e}");
                if policy {
                    break;
                }
            }
        }
        if attempt == 0 {
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }
    Err(VcpError::HttpStatus {
        status: 502,
        body_summary: truncate_chars(&last_err, 240),
    })
}

fn normalize_audio_base64_uri(raw: &str) -> String {
    if raw.starts_with("base64://") {
        return raw.to_string();
    }
    if let Some((_, payload)) = raw.split_once(";base64,") {
        return format!("base64://{}", payload.trim());
    }
    format!("base64://{raw}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_resolve_tts_endpoint_and_base64_norm() {
        assert_eq!(
            resolve_tts_endpoint(
                "https://dashscope.aliyuncs.com/api/v1/services/aigc/multimodal-generation/generation",
                "qwen-audio-3.1-tts-plus",
            ),
            "https://dashscope.aliyuncs.com/api/v1/services/audio/tts/SpeechSynthesizer"
        );
        assert_eq!(normalize_audio_base64_uri("base64://AAAA"), "base64://AAAA");
        assert_eq!(
            normalize_audio_base64_uri("data:audio/mp3;base64,BBBB"),
            "base64://BBBB"
        );
        assert_eq!(normalize_audio_base64_uri("CCCC"), "base64://CCCC");
    }
}
