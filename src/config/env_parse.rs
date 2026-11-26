use super::{CacheMode, ConfigError};
use std::env;

pub(super) fn load_vcp_credentials() -> Result<(String, String, String, String), ConfigError> {
    let fallback_vcp_url = opt_env("VCP_BASE_URL");
    let fallback_vcp_key = opt_env("VCP_API_KEY");
    let priv_url = opt_env("VCP_PRIVATE_BASE_URL")
        .or_else(|| fallback_vcp_url.clone())
        .ok_or(ConfigError::MissingRequired("VCP_PRIVATE_BASE_URL"))?;
    let grp_url = opt_env("VCP_GROUP_BASE_URL")
        .or(fallback_vcp_url)
        .ok_or(ConfigError::MissingRequired("VCP_GROUP_BASE_URL"))?;
    let priv_key = opt_env("VCP_PRIVATE_API_KEY")
        .or_else(|| fallback_vcp_key.clone())
        .ok_or(ConfigError::MissingRequired("VCP_PRIVATE_API_KEY"))?;
    let grp_key = opt_env("VCP_GROUP_API_KEY")
        .or(fallback_vcp_key)
        .ok_or(ConfigError::MissingRequired("VCP_GROUP_API_KEY"))?;
    Ok((priv_url, grp_url, priv_key, grp_key))
}

pub(super) fn load_banned_cliches() -> Vec<String> {
    env::var("BANNED_CLICHES")
        .ok()
        .map(|raw| {
            raw.split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_else(|| {
            vec![
                "这个我认".to_string(),
                "这话我收下".to_string(),
                "这波我认".to_string(),
                "活我认".to_string(),
                "这波认栽".to_string(),
                "照样得跪".to_string(),
                "总而言之".to_string(),
                "综上所述".to_string(),
                "归根结底".to_string(),
            ]
        })
}

pub(super) fn parse_cache_mode(key: &'static str) -> Result<CacheMode, ConfigError> {
    match opt_env(key).as_deref() {
        None => Ok(CacheMode::Implicit),
        Some(v) => match v.to_ascii_lowercase().as_str() {
            "implicit" => Ok(CacheMode::Implicit),
            "explicit" => Ok(CacheMode::Explicit),
            "explicit_1h" | "explicit-1h" => Ok(CacheMode::Explicit1h),
            _ => Err(ConfigError::InvalidValue {
                key,
                reason: format!("仅支持 implicit、explicit 或 explicit_1h，收到: {v}"),
            }),
        },
    }
}

pub(super) fn opt_env(key: &str) -> Option<String> {
    env::var(key)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

pub(super) fn req_env(key: &'static str) -> Result<String, ConfigError> {
    opt_env(key).ok_or(ConfigError::MissingRequired(key))
}

pub(super) fn parse_csv(key: &str) -> Vec<String> {
    env::var(key)
        .ok()
        .map(|raw| {
            raw.split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

pub(super) fn parse_bool(key: &'static str, default: bool) -> Result<bool, ConfigError> {
    match opt_env(key) {
        None => Ok(default),
        Some(v) => match v.to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" | "on" => Ok(true),
            "false" | "0" | "no" | "off" => Ok(false),
            _ => Err(ConfigError::InvalidValue {
                key,
                reason: format!("期望布尔值 true/false，收到: {v}"),
            }),
        },
    }
}

pub(super) fn parse_num<T: std::str::FromStr>(
    key: &'static str,
    default: T,
) -> Result<T, ConfigError> {
    match opt_env(key) {
        None => Ok(default),
        Some(v) => v.parse::<T>().map_err(|_| ConfigError::InvalidValue {
            key,
            reason: format!("无法解析为数字: {v}"),
        }),
    }
}

pub(super) fn parse_float_csv(key: &'static str, default: &[f64]) -> Result<Vec<f64>, ConfigError> {
    let Some(raw) = opt_env(key) else {
        return Ok(default.to_vec());
    };
    let mut out = Vec::new();
    for part in raw.split(',') {
        let p = part.trim();
        if p.is_empty() {
            continue;
        }
        let val = p.parse::<f64>().map_err(|_| ConfigError::InvalidValue {
            key,
            reason: format!("无法解析概率列表中的数值: {p}"),
        })?;
        if !val.is_finite() || !(0.0..=1.0).contains(&val) {
            return Err(ConfigError::InvalidValue {
                key,
                reason: format!("概率必须在 0.0..=1.0 之间: {val}"),
            });
        }
        out.push(val);
    }
    if out.is_empty() {
        return Ok(default.to_vec());
    }
    Ok(out)
}
