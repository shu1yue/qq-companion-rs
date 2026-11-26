use crate::util::lock_unpoisoned;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

const DEFAULT_PRIVATE_PERSONA: &str =
    "你是熟人的私人聊天伴侣，说话真诚自然、简洁有温度，不输出任何调试日志或思考标记。";
const DEFAULT_GROUP_PERSONA: &str =
    "你是群里的普通朋友，请根据昵称和QQ号区分发言者，轻松简短回应。";

#[derive(Clone)]
struct CachedFile {
    mtime: Option<SystemTime>,
    content: String,
}

/// 支持磁盘文件修改后自动热生效的中文提示词加载器（改文字无需重启或重编译）
#[derive(Clone)]
pub struct PromptLoader {
    private_persona_path: PathBuf,
    group_persona_path: PathBuf,
    group_rules_path: PathBuf,
    cache: Arc<Mutex<HashMap<PathBuf, CachedFile>>>,
}

impl PromptLoader {
    pub fn new(
        private_persona_path: PathBuf,
        group_persona_path: PathBuf,
        group_rules_path: PathBuf,
    ) -> Self {
        Self {
            private_persona_path,
            group_persona_path,
            group_rules_path,
            cache: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn private_system_prompt(&self) -> String {
        self.load_or_default(&self.private_persona_path, DEFAULT_PRIVATE_PERSONA)
    }

    pub fn group_system_prompt(&self) -> String {
        let persona = self.load_or_default(&self.group_persona_path, DEFAULT_GROUP_PERSONA);
        match self.load_optional(&self.group_rules_path) {
            Some(rules) if !rules.trim_start().starts_with("<!--") => {
                format!("{}\n\n---\n{}", persona.trim(), rules.trim())
            }
            _ => persona.trim().to_string(),
        }
    }

    fn load_optional(&self, path: &Path) -> Option<String> {
        let current_mtime = std::fs::metadata(path).and_then(|m| m.modified()).ok()?;
        let mut guard = lock_unpoisoned(&self.cache);
        if let Some(cached) = guard.get(path) {
            if cached.mtime == Some(current_mtime) {
                return Some(cached.content.clone());
            }
        }
        let raw = std::fs::read_to_string(path).ok()?;
        let cleaned = raw.trim().to_string();
        if cleaned.is_empty() {
            return None;
        }
        guard.insert(
            path.to_path_buf(),
            CachedFile {
                mtime: Some(current_mtime),
                content: cleaned.clone(),
            },
        );
        Some(cleaned)
    }

    fn load_or_default(&self, path: &Path, fallback: &str) -> String {
        self.load_optional(path)
            .unwrap_or_else(|| fallback.to_string())
    }
}
