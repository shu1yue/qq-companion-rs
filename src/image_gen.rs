use crate::config::BridgeConfig;
use crate::media::ResolvedImage;
use crate::net::{read_bytes_limited, read_text_strict_limited, SafeHttpClient};
use crate::util::truncate_chars;
use crate::vcp::VcpError;
use serde_json::{json, Value};
use std::time::{Duration, Instant};
use tracing::{info, warn};

const IMAGE_GEN_JSON_MAX_BYTES: usize = 4 * 1024 * 1024;
const IMAGE_GEN_DOWNLOAD_MAX_BYTES: usize = 10 * 1024 * 1024;
const IMAGE_GEN_TIMEOUT_SECS: u64 = 95;
const MAX_REFERENCE_IMAGES: usize = 3;

#[derive(Debug, Clone)]
pub struct GeneratedImageOutput {
    pub image_url: String,
    pub width: u32,
    pub height: u32,
    pub input_images: usize,
    pub elapsed_ms: u64,
}

/// 将模型传入的画幅比例或尺寸安全归一化为 1K 档 `WIDTH*HEIGHT` 字符串（控制在 ~1MP 以锁定百炼 1K 单价）。
pub fn resolve_image_gen_size(aspect_ratio: Option<&str>, default_size: &str) -> String {
    match aspect_ratio.map(str::trim).unwrap_or("") {
        "1:1" => "1024*1024".to_string(),
        "16:9" => "1280*720".to_string(),
        "9:16" => "720*1280".to_string(),
        "4:3" => "1152*864".to_string(),
        "3:4" => "864*1152".to_string(),
        _ => {
            let trimmed = default_size.trim();
            if is_valid_dashscope_size(trimmed) {
                trimmed.to_string()
            } else {
                "1024*1024".to_string()
            }
        }
    }
}

fn is_valid_dashscope_size(size: &str) -> bool {
    let Some((w, h)) = size.split_once('*') else {
        return false;
    };
    let (Ok(wn), Ok(hn)) = (w.parse::<u32>(), h.parse::<u32>()) else {
        return false;
    };
    (512..=2048).contains(&wn) && (512..=2048).contains(&hn)
}

fn parse_size_dims(size: &str) -> (u32, u32) {
    size.split_once('*')
        .and_then(|(w, h)| Some((w.parse::<u32>().ok()?, h.parse::<u32>().ok()?)))
        .unwrap_or((1024, 1024))
}

fn sanitize_url_for_log(raw: &str) -> String {
    let without_query = raw.split('?').next().unwrap_or(raw);
    truncate_chars(without_query, 72)
}

/// 调用阿里云百炼 `qwen-image-3.5`（原生 multimodal-generation 协议）：
/// - 支持纯文生图与最多 3 张参考图融合/改图（参考图通过 data URI 传入）；
/// - 返回临时签名 OSS URL（供 NapCat 直接拉取发图，避免大 PNG 经桥接进程内存二次膨胀）。
pub async fn generate_image_url(
    api_http: &SafeHttpClient,
    cfg: &BridgeConfig,
    prompt: &str,
    aspect_ratio: Option<&str>,
    reference_images: &[&ResolvedImage],
) -> Result<GeneratedImageOutput, String> {
    let clean_prompt = truncate_chars(prompt.trim(), 800);
    if clean_prompt.is_empty() {
        return Err("生图提示词不能为空".to_string());
    }
    let endpoint = cfg.image_gen_endpoint.trim();
    if endpoint.is_empty() {
        return Err("未配置 IMAGE_GEN_ENDPOINT".to_string());
    }
    let api_key = if !cfg.vcp_group_api_key.trim().is_empty() {
        cfg.vcp_group_api_key.trim()
    } else {
        cfg.vcp_private_api_key.trim()
    };
    if api_key.is_empty() {
        return Err("未配置百炼 API Key，无法调用生图模型".to_string());
    }
    let model = cfg.image_gen_model.trim();
    let size = resolve_image_gen_size(aspect_ratio, &cfg.image_gen_default_size);
    let (default_w, default_h) = parse_size_dims(&size);

    let mut content_parts: Vec<Value> = Vec::with_capacity(reference_images.len().min(MAX_REFERENCE_IMAGES) + 1);
    for img in reference_images.iter().take(MAX_REFERENCE_IMAGES) {
        if !img.data_uri.trim().is_empty() {
            content_parts.push(json!({ "image": img.data_uri }));
        }
    }
    let input_images = content_parts.len();
    content_parts.push(json!({ "text": clean_prompt }));

    let payload = json!({
        "model": model,
        "input": {
            "messages": [
                {
                    "role": "user",
                    "content": content_parts
                }
            ]
        },
        "parameters": {
            "size": size,
            "n": 1,
            "prompt_extend": false,
            "watermark": false
        }
    });

    let started = Instant::now();
    let resp = api_http
        .raw()
        .post(endpoint)
        .bearer_auth(api_key)
        .timeout(Duration::from_secs(IMAGE_GEN_TIMEOUT_SECS))
        .json(&payload)
        .send()
        .await
        .map_err(|e| format!("生图请求网络异常或超时: {e}"))?;

    let status = resp.status();
    let raw = read_text_strict_limited(resp, IMAGE_GEN_JSON_MAX_BYTES)
        .await
        .map_err(|e| format!("读取生图响应失败: {e}"))?;
    if !status.is_success() {
        warn!(
            model = model,
            status = status.as_u16(),
            body = %truncate_chars(&raw, 180),
            "百炼生图接口返回非 200 状态码"
        );
        return Err(format!(
            "生图接口返回 HTTP {}: {}",
            status.as_u16(),
            truncate_chars(&raw, 180)
        ));
    }

    let val: Value =
        serde_json::from_str(&raw).map_err(|e| format!("解析生图响应 JSON 失败: {e}"))?;
    let image_url = extract_generated_image_url(&val).ok_or_else(|| {
        warn!(
            model = model,
            preview = %truncate_chars(&raw, 200),
            "百炼生图响应中未提取到有效图片 URL"
        );
        "生图接口未返回有效图片链接".to_string()
    })?;

    let width = val
        .pointer("/usage/output_width")
        .and_then(Value::as_u64)
        .map(|n| n as u32)
        .unwrap_or(default_w);
    let height = val
        .pointer("/usage/output_height")
        .and_then(Value::as_u64)
        .map(|n| n as u32)
        .unwrap_or(default_h);
    let elapsed_ms = started.elapsed().as_millis() as u64;

    info!(
        model = model,
        size = %size,
        width = width,
        height = height,
        input_images = input_images,
        img_host = %sanitize_url_for_log(&image_url),
        elapsed_ms = elapsed_ms,
        "百炼图像生成完成"
    );

    Ok(GeneratedImageOutput {
        image_url,
        width,
        height,
        input_images,
        elapsed_ms,
    })
}

/// 当 NapCat 直接拉取远端签名 OSS URL 失败时，安全下载并转为 `base64://...` 作为兜底发图。
pub async fn download_image_as_base64_uri(
    download_http: &SafeHttpClient,
    image_url: &str,
) -> Result<String, VcpError> {
    let mut last_err = String::new();
    for attempt in 0..2 {
        match download_http.get_with_safe_redirects(image_url, 3, None).await {
            Ok((resp, _)) if resp.status().is_success() => {
                match read_bytes_limited(resp, IMAGE_GEN_DOWNLOAD_MAX_BYTES).await {
                    Ok(bytes) if !bytes.is_empty() => {
                        let b64 = crate::media::base64_encode(&bytes);
                        return Ok(format!("base64://{b64}"));
                    }
                    Ok(_) => last_err = "生图下载结果为空".to_string(),
                    Err(e) => {
                        let policy = e.is_policy_rejection();
                        last_err = format!("读取生成图片失败: {e}");
                        if policy {
                            break;
                        }
                    }
                }
            }
            Ok((resp, _)) => {
                last_err = format!("下载生成图片返回 HTTP {}", resp.status().as_u16());
            }
            Err(e) => {
                let policy = e.is_policy_rejection();
                last_err = format!("下载生成图片网络异常: {e}");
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
        body_summary: truncate_chars(&last_err, 220),
    })
}

fn extract_generated_image_url(val: &Value) -> Option<String> {
    if let Some(choices) = val.pointer("/output/choices").and_then(Value::as_array) {
        for choice in choices {
            if let Some(parts) = choice
                .pointer("/message/content")
                .and_then(Value::as_array)
            {
                for part in parts {
                    if let Some(u) = part
                        .get("image")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| s.starts_with("http://") || s.starts_with("https://"))
                    {
                        return Some(u.to_string());
                    }
                }
            }
        }
    }
    val.pointer("/output/results/0/url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| s.starts_with("http://") || s.starts_with("https://"))
        .map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_size_maps_ratios_and_falls_back_safely() {
        assert_eq!(resolve_image_gen_size(Some("1:1"), "1024*1024"), "1024*1024");
        assert_eq!(resolve_image_gen_size(Some("16:9"), "1024*1024"), "1280*720");
        assert_eq!(resolve_image_gen_size(Some("9:16"), "1024*1024"), "720*1280");
        assert_eq!(resolve_image_gen_size(Some("4:3"), "1024*1024"), "1152*864");
        assert_eq!(resolve_image_gen_size(Some("3:4"), "1024*1024"), "864*1152");
        assert_eq!(resolve_image_gen_size(None, "1024*1024"), "1024*1024");
        assert_eq!(resolve_image_gen_size(Some("invalid"), "bad"), "1024*1024");
    }

    #[test]
    fn extract_url_reads_qwen_image_35_multimodal_choices() {
        let resp = json!({
            "output": {
                "choices": [{
                    "message": {
                        "role": "assistant",
                        "content": [{ "type": "image", "image": "https://dashscope.oss.example.com/a.png?sig=1" }]
                    }
                }]
            }
        });
        assert_eq!(
            extract_generated_image_url(&resp).as_deref(),
            Some("https://dashscope.oss.example.com/a.png?sig=1")
        );
    }
}
