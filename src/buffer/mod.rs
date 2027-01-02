mod context;
mod followup;

use crate::models::MediaAttachment;
use crate::util::lock_unpoisoned;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

const MAX_TRACKED_BOT_MSG_IDS: usize = 64;
const MAX_TRACKED_RANDOM_IMG_HASHES: usize = 64;

#[derive(Debug, Clone)]
pub struct BufferedGroupEntry {
    pub db_id: i64,
    pub message_id: String,
    pub sender_id: String,
    pub sender_name: String,
    pub timestamp: i64,
    pub content: String,
    pub images: Vec<MediaAttachment>,
    pub images_consumed: bool,
    pub is_bot_self: bool,
}

/// 当群聊分块热窗达到 `window_max` 触发整块裁切回到 `window_min` 时返回，
/// 供上层原子持久化 `window_start_id`、触发溢出段胶囊折叠并合并刷新 Layer 1 记忆快照。
#[derive(Debug, Clone)]
pub struct WindowTrimEvent {
    pub new_window_start_id: i64,
    pub oldest_kept_ts: i64,
    pub trimmed_upper_id: i64,
    pub trimmed_count: usize,
}

#[derive(Debug, Clone, Default)]
pub(super) struct GroupFollowUpState {
    pub(super) active_until_ts: i64,
    pub(super) burst_cooldown_until_ts: i64,
    pub(super) last_random_chime_ts: i64,
    pub(super) last_bot_reply_ts: i64,
    pub(super) last_photo_scan_ts: i64,
    pub(super) peer_bot_active_until_ts: i64,
    pub(super) last_peer_bot_chime_ts: i64,
    pub(super) last_human_msg_ts: i64,
    pub(super) human_spoke_since_bot_reply: bool,
    pub(super) window_opened_by_mention: bool,
    pub(super) turns_used: usize,
    pub(super) max_turns: usize,
    pub(super) followup_generation: u64,
    pub(super) last_partner_id: String,
    pub(super) bot_message_ids: VecDeque<String>,
    pub(super) recent_random_img_hashes: HashMap<String, i64>,
    pub(super) sender_at_other_ts: HashMap<String, i64>,
    pub(super) sender_ambient_mute_until: HashMap<String, i64>,
}

#[derive(Clone)]
pub struct GroupContextBuffer {
    window_min: usize,
    window_max: usize,
    tz_offset_hours: i32,
    bot_name: String,
    inner: Arc<Mutex<HashMap<String, VecDeque<BufferedGroupEntry>>>>,
    followup: Arc<Mutex<HashMap<String, GroupFollowUpState>>>,
}

impl GroupContextBuffer {
    pub fn new(
        window_min: usize,
        window_max: usize,
        tz_offset_hours: i32,
        bot_name: impl Into<String>,
    ) -> Self {
        let min_cap = window_min.max(1);
        let max_cap = window_max.max(min_cap);
        let name = bot_name.into();
        let bot_name = if name.trim().is_empty() {
            "小星".to_string()
        } else {
            name.trim().to_string()
        };
        Self {
            window_min: min_cap,
            window_max: max_cap,
            tz_offset_hours,
            bot_name,
            inner: Arc::new(Mutex::new(HashMap::new())),
            followup: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn window_max(&self) -> usize {
        self.window_max
    }

    /// 启动原位恢复热窗：保留重启前 `window_start_id` 前缀位点，并同步恢复机器人自身消息 ID（避免重启后引用机器人被当成路人消息）。
    pub fn hydrate(&self, group_id: &str, entries: Vec<BufferedGroupEntry>) {
        let mut bot_ids: Vec<String> = Vec::new();
        {
            let mut guard = lock_unpoisoned(&self.inner);
            let queue = guard
                .entry(group_id.to_string())
                .or_insert_with(|| VecDeque::with_capacity(self.window_max + 2));
            queue.clear();
            let skip = entries.len().saturating_sub(self.window_max);
            for item in entries.into_iter().skip(skip) {
                if item.is_bot_self && !item.message_id.is_empty() {
                    bot_ids.push(item.message_id.clone());
                }
                queue.push_back(item);
            }
        }
        if !bot_ids.is_empty() {
            let mut fg = lock_unpoisoned(&self.followup);
            let st = fg.entry(group_id.to_string()).or_default();
            for mid in bot_ids {
                if !st.bot_message_ids.iter().any(|x| x == &mid) {
                    st.bot_message_ids.push_back(mid);
                    while st.bot_message_ids.len() > MAX_TRACKED_BOT_MSG_IDS {
                        st.bot_message_ids.pop_front();
                    }
                }
            }
        }
    }

    /// Append-only 分块热窗入队：
    /// 仅当队列长度严格超过 `window_max`（如 100）时，才一次性整块弹出最老的 `window_max - window_min`（如 40）条，
    /// 保证热窗在 `60 -> 100` 之间永远只追加不头部移位，最大化 DashScope KV 前缀缓存命中！
    pub fn push(&self, group_id: &str, entry: BufferedGroupEntry) -> Option<WindowTrimEvent> {
        let mut guard = lock_unpoisoned(&self.inner);
        let queue = guard
            .entry(group_id.to_string())
            .or_insert_with(|| VecDeque::with_capacity(self.window_max + 2));
        queue.push_back(entry);

        if queue.len() <= self.window_max {
            return None;
        }
        let mut trimmed_upper_id = 0i64;
        let mut trimmed_count = 0usize;
        while queue.len() > self.window_min {
            if let Some(old) = queue.pop_front() {
                if old.db_id > trimmed_upper_id {
                    trimmed_upper_id = old.db_id;
                }
                trimmed_count += 1;
            }
        }
        let (new_window_start_id, oldest_kept_ts) = queue
            .front()
            .map(|f| (f.db_id, f.timestamp))
            .unwrap_or((0, 0));
        Some(WindowTrimEvent {
            new_window_start_id,
            oldest_kept_ts,
            trimmed_upper_id,
            trimmed_count,
        })
    }

    /// 异步元数据补全（如 B 站视频标题/UP主补全）完成后原地回填对应条目内容，不打乱入队先后顺序。
    pub fn update_entry_content(&self, group_id: &str, message_id: &str, new_content: String) {
        if message_id.is_empty() {
            return;
        }
        let mut guard = lock_unpoisoned(&self.inner);
        if let Some(queue) = guard.get_mut(group_id) {
            if let Some(item) = queue.iter_mut().rev().find(|e| e.message_id == message_id) {
                item.content = new_content;
            }
        }
    }

    pub fn oldest_entry_boundary(&self, group_id: &str) -> Option<(i64, i64)> {
        let guard = lock_unpoisoned(&self.inner);
        guard
            .get(group_id)?
            .front()
            .map(|e| (e.db_id, e.timestamp))
    }

    pub fn mark_images_consumed(&self, group_id: &str, message_ids: &[String]) {
        if message_ids.is_empty() {
            return;
        }
        let mut guard = lock_unpoisoned(&self.inner);
        if let Some(queue) = guard.get_mut(group_id) {
            for item in queue.iter_mut() {
                if !item.message_id.is_empty()
                    && message_ids.iter().any(|id| id == &item.message_id)
                {
                    item.images_consumed = true;
                }
            }
        }
    }
}
