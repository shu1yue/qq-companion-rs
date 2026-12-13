mod air_gate;
mod context_stage;
mod debounce;
mod deep_distill;
mod dispatch;
mod episode_worker;
mod heuristics;
mod ingress;
mod ingress_media;
mod ingress_route;
mod media_stage;
mod memory_guard;
mod memory_plan;
mod memory_worker;
mod owner_cmd;
mod pipeline;
mod reply_stage;
pub mod sleep_cmd;

use crate::buffer::{BufferedGroupEntry, GroupContextBuffer};
use crate::config::{BridgeConfig, CacheMode};
use crate::jev::JevClient;
use crate::models::{MediaAttachment, NormalizedMessage, TriggerKind};
use crate::net::{NetError, SafeHttpClient};
use crate::normalizer::{parse_onebot_frame, InboundFrame};
use crate::prompts::PromptLoader;
use crate::store::Store;
use crate::util::lock_unpoisoned;
use crate::vcp::VcpClient;
use crate::ws::WsHub;
use chrono::Utc;
use debounce::{DebounceQueue, PendingJevEntry};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{watch, Mutex as AsyncMutex, Notify, Semaphore};
use tracing::{info, warn};

const MAX_INBOUND_WS_TASKS: usize = 64;
const PRIVATE_CONCURRENCY_PERMITS: usize = 2;

pub type ClockFn = Arc<dyn Fn() -> i64 + Send + Sync>;
pub type SampleRollFn = Arc<dyn Fn(&NormalizedMessage) -> Option<f64> + Send + Sync>;
type LastPrivateImagesSlot = Arc<Mutex<Option<(i64, Vec<MediaAttachment>)>>>;

/// Layer 1 冻结记忆快照（合并常驻档案 + 核心群梗 ASC + 近 2~3 天阶段记忆胶囊 ASC + 热窗外机器人自述 ASC）：
/// 热窗内回复绝不触发重建，仅在冷启动、热窗分块满裁（合并失效）或用户显式“记住”时刷新，
/// 且通过单调 `version` 彻底消灭双锁间并发标脏丢失竞态！
#[derive(Debug, Clone, Default)]
struct FrozenLayer1Memory {
    /// Layer 1a: 稳定群友档案 + 核心群梗（仅提炼改动时才变，挂 1h 显式缓存不被热窗裁切打碎）
    stable_block: String,
    /// Layer 1b: 近期阶段记忆胶囊（及可选热窗外自言自语），随热窗裁切递增
    episodes_block: String,
    oldest_active_episode_id: i64,
    core_note_keys: HashSet<String>,
    stable_loaded_at: i64,
    last_chat_ts: i64,
    stable_dirty: bool,
    stable_force_refresh: bool,
    episodes_dirty: bool,
    episodes_force_refresh: bool,
    version: u64,
    initialized: bool,
}

#[derive(Debug, Clone)]
struct DispatchedBatch {
    latest_msg: NormalizedMessage,
    trigger: TriggerKind,
    jev_approved: bool,
    jev_prob_to_bot: Option<f64>,
    jev_value_risk: bool,
    jev_hidden_meme: bool,
    followup_is_bystander: bool,
    is_reply_to_bot: bool,
    is_peer_bot: bool,
    followup_was_active: bool,
    quoted_summary: Option<String>,
    quoted_images: Vec<MediaAttachment>,
    merged_images: Vec<MediaAttachment>,
    has_voice_record: bool,
    voice_msg_ids: Vec<String>,
    coalesced_lines: Vec<String>,
    coalesced_msg_ids: Vec<String>,
}

pub(super) struct InflightTaskGuard {
    counter: Arc<AtomicUsize>,
    notify: Arc<Notify>,
}

impl Drop for InflightTaskGuard {
    fn drop(&mut self) {
        if self.counter.fetch_sub(1, Ordering::SeqCst) == 1 {
            self.notify.notify_waiters();
        }
    }
}

#[derive(Clone)]
pub struct BridgeService {
    pub cfg: BridgeConfig,
    pub store: Store,
    pub buffer: GroupContextBuffer,
    pub vcp: VcpClient,
    pub jev: Option<JevClient>,
    pub ws_hub: WsHub,
    pub(super) media_http: SafeHttpClient,
    pub(super) private_sem: Arc<Semaphore>,
    pub(super) group_sem: Arc<Semaphore>,
    pub(super) media_sem: Arc<Semaphore>,
    inbound_sem: Arc<Semaphore>,
    pub(super) last_private_images: LastPrivateImagesSlot,
    pending_batches: DebounceQueue<DispatchedBatch>,
    pending_jev: DebounceQueue<PendingJevEntry>,
    session_locks: Arc<Mutex<HashMap<String, Arc<AsyncMutex<()>>>>>,
    frozen_layer1: Arc<Mutex<HashMap<String, FrozenLayer1Memory>>>,
    memory_distill_state: Arc<Mutex<HashMap<String, memory_plan::DistillScopeState>>>,
    pub(super) episode_fold_inflight: Arc<Mutex<HashSet<String>>>,
    inflight_tasks: Arc<AtomicUsize>,
    inflight_notify: Arc<Notify>,
    draining: Arc<AtomicBool>,
    clock: ClockFn,
    sample_roller: SampleRollFn,
    ws_ack_timeout: Duration,
    shutdown_tx: Arc<watch::Sender<bool>>,
}

impl BridgeService {
    pub fn new(cfg: BridgeConfig, store: Store) -> Result<Self, NetError> {
        let prompts = PromptLoader::new(
            cfg.private_persona_file.clone(),
            cfg.group_persona_file.clone(),
            cfg.group_rules_file.clone(),
        );
        let ws_hub = WsHub::new();
        let vcp = VcpClient::new(cfg.clone(), prompts)?
            .with_store(store.clone())
            .with_ws_hub(ws_hub.clone());
        let jev = JevClient::from_config(&cfg)?;
        let media_http = SafeHttpClient::new_with_local_policy(
            Duration::from_secs(20),
            Duration::from_secs(6),
            cfg.allow_local_fetch_for_tests,
            None,
        )?;
        let buffer = GroupContextBuffer::new(
            cfg.group_window_min,
            cfg.group_window_max,
            cfg.timezone_offset_hours,
            cfg.bot_primary_name(),
        );

        // 启动原位恢复各群持久化热窗（严格从 window_start_id 起步，冷升级自动锚定起点与胶囊游标防黑洞）
        let mut startup_overflow_catchup: Vec<(String, i64)> = Vec::new();
        if let Ok(group_ids) = store.list_persisted_group_ids() {
            let boot_ts = Utc::now().timestamp();
            let mut restored_total = 0usize;
            for gid in group_ids {
                if let Ok((rows, start_id)) = store.load_group_messages_from_window_start(
                    &gid,
                    cfg.group_window_min,
                    cfg.group_window_max,
                    boot_ts,
                ) {
                    if start_id > 1 {
                        let ep_cur = store
                            .get_context_state(&format!("group_{gid}"))
                            .map(|s| s.episode_cursor_id)
                            .unwrap_or(0);
                        let target_upper = start_id.saturating_sub(1);
                        if target_upper > ep_cur {
                            startup_overflow_catchup.push((gid.clone(), target_upper));
                        }
                    }
                    let max_media_seq = rows.iter().map(|r| crate::video::max_media_seq_in_text(&r.content)).max().unwrap_or(0);
                    if let Some(vr) = vcp.video_relay().filter(|_| max_media_seq > 0) {
                        vr.registry().seed_min_seq(&format!("group_{gid}"), max_media_seq);
                    }
                    let entries: Vec<BufferedGroupEntry> = rows
                        .into_iter()
                        .map(|row| BufferedGroupEntry {
                            db_id: row.id, message_id: row.message_id, sender_id: row.sender_id,
                            sender_name: row.sender_name, timestamp: row.timestamp,
                            content: row.content, images: Vec::new(), images_consumed: true,
                            is_bot_self: row.is_bot_self,
                        })
                        .collect();
                    restored_total += entries.len();
                    buffer.hydrate(&gid, entries);
                }
            }
            if restored_total > 0 {
                info!(
                    restored_messages = restored_total,
                    "已从 SQLite 按原位 window_start_id 恢复重启前的群聊分块热窗"
                );
            }
        }

        let private_sem = Arc::new(Semaphore::new(PRIVATE_CONCURRENCY_PERMITS));
        let group_sem = Arc::new(Semaphore::new(cfg.global_concurrency.max(1)));
        let media_sem = Arc::new(Semaphore::new(cfg.media_concurrency.max(1)));
        let inbound_sem = Arc::new(Semaphore::new(MAX_INBOUND_WS_TASKS));
        let (shutdown_tx, _) = watch::channel(false);

        let svc = Self {
            cfg,
            store,
            buffer,
            vcp,
            jev,
            ws_hub,
            media_http,
            private_sem,
            group_sem,
            media_sem,
            inbound_sem,
            last_private_images: Arc::new(Mutex::new(None)),
            pending_batches: DebounceQueue::new(),
            pending_jev: DebounceQueue::new(),
            session_locks: Arc::new(Mutex::new(HashMap::new())),
            frozen_layer1: Arc::new(Mutex::new(HashMap::new())),
            memory_distill_state: Arc::new(Mutex::new(HashMap::new())),
            episode_fold_inflight: Arc::new(Mutex::new(HashSet::new())),
            inflight_tasks: Arc::new(AtomicUsize::new(0)),
            inflight_notify: Arc::new(Notify::new()),
            draining: Arc::new(AtomicBool::new(false)),
            clock: Arc::new(|| Utc::now().timestamp()),
            sample_roller: Arc::new(|_| None),
            ws_ack_timeout: Duration::from_secs(10),
            shutdown_tx: Arc::new(shutdown_tx),
        };
        if svc.cfg.enable_long_term_memory
            && !startup_overflow_catchup.is_empty()
            && tokio::runtime::Handle::try_current().is_ok()
        {
            for (gid, target_upper) in startup_overflow_catchup {
                svc.spawn_overflow_episode_fold(format!("group_{gid}"), Some(gid), target_upper);
            }
        }
        Ok(svc)
    }

    /// 第一阶段优雅停机：停接新业务消息并清空未到期防抖队列，同时保持 WS 与回执通道畅通供在途回复发完落盘。
    pub(super) fn is_draining(&self) -> bool {
        self.draining.load(Ordering::SeqCst)
    }

    pub fn begin_drain(&self) {
        self.draining.store(true, Ordering::SeqCst);
        self.pending_batches.clear_all();
        self.pending_jev.clear_all();
    }

    pub fn trigger_shutdown(&self) {
        self.draining.store(true, Ordering::SeqCst);
        let _ = self.shutdown_tx.send(true);
    }

    pub fn subscribe_shutdown(&self) -> watch::Receiver<bool> {
        self.shutdown_tx.subscribe()
    }

    pub(super) fn track_inflight_task(&self) -> InflightTaskGuard {
        self.inflight_tasks.fetch_add(1, Ordering::SeqCst);
        InflightTaskGuard {
            counter: self.inflight_tasks.clone(),
            notify: self.inflight_notify.clone(),
        }
    }

    /// 停机优雅排空：最多等待 `timeout` 让在途 `execute_batch` 发完回复并落盘。
    pub async fn wait_inflight_drain(&self, timeout: Duration) {
        if self.inflight_tasks.load(Ordering::SeqCst) == 0 {
            return;
        }
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let notified = self.inflight_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.inflight_tasks.load(Ordering::SeqCst) == 0 {
                return;
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                warn!(
                    remaining = self.inflight_tasks.load(Ordering::SeqCst),
                    "在途回复排空达到等待上限，继续退出"
                );
                return;
            }
        }
    }

    pub fn with_test_hooks(
        mut self,
        clock: ClockFn,
        sample_roller: SampleRollFn,
        ws_ack_timeout: Duration,
    ) -> Self {
        self.clock = clock;
        self.sample_roller = sample_roller;
        self.ws_ack_timeout = ws_ack_timeout;
        self
    }

    pub fn with_allow_loopback_web_fetch(mut self, allow: bool) -> Self {
        self.vcp = self.vcp.with_allow_loopback_web_fetch(allow);
        self
    }

    pub fn with_test_bili_endpoints(
        mut self,
        bili_home_url: impl Into<String>,
        bili_api_base: impl Into<String>,
    ) -> Self {
        self.vcp = self
            .vcp
            .with_test_bili_endpoints(bili_home_url, bili_api_base);
        self
    }

    pub fn now_ts(&self) -> i64 {
        (self.clock)()
    }

    /// 标脏 Layer 1a 稳定记忆（后台提炼仅标脏不打断热窗 1h 缓存；显式“记住”强制立即刷新）。
    pub fn mark_static_memory_dirty(&self, scope: &str, force_refresh: bool) {
        if !self.cfg.enable_long_term_memory {
            return;
        }
        let mut cache = lock_unpoisoned(&self.frozen_layer1);
        if let Some(entry) = cache.get_mut(scope) {
            entry.stable_dirty = true;
            entry.version = entry.version.wrapping_add(1);
            if force_refresh {
                entry.stable_force_refresh = true;
                entry.episodes_dirty = true;
                entry.episodes_force_refresh = true;
            }
        } else {
            cache.insert(
                scope.to_string(),
                FrozenLayer1Memory {
                    stable_dirty: true,
                    stable_force_refresh: force_refresh,
                    episodes_dirty: force_refresh,
                    episodes_force_refresh: force_refresh,
                    version: 1,
                    ..Default::default()
                },
            );
        }
    }

    /// 仅标脏 Layer 1b 近期阶段胶囊（热窗溢出折叠时调用，绝不触碰 Layer 1a 1h 显式缓存）。
    pub fn mark_episodes_dirty(&self, scope: &str) {
        if !self.cfg.enable_long_term_memory {
            return;
        }
        let mut cache = lock_unpoisoned(&self.frozen_layer1);
        if let Some(entry) = cache.get_mut(scope) {
            entry.episodes_dirty = true;
            entry.episodes_force_refresh = true;
            entry.version = entry.version.wrapping_add(1);
        } else {
            cache.insert(
                scope.to_string(),
                FrozenLayer1Memory {
                    episodes_dirty: true,
                    episodes_force_refresh: true,
                    version: 1,
                    ..Default::default()
                },
            );
        }
    }

    /// 按需解耦刷新 Layer 1a（稳定档案+核心群梗）与 Layer 1b（分块 Append-only 阶段胶囊）：
    /// 胶囊采用 `ep_min -> ep_max` 分块递增不顶掉头部；后台提炼延后到缓存自然过期再合并刷 1a。
    pub(super) fn get_or_refresh_layer1_memory(
        &self,
        scope: &str,
        group_id: Option<&str>,
        now_ts: i64,
    ) -> (Option<String>, Option<String>, i64, HashSet<String>) {
        let (stable_idle_gate, stable_age_gate) = if self.cfg.cache_mode == CacheMode::Explicit1h {
            (3500, 14_400)
        } else {
            (1200, 14_400)
        };
        let (seen_version, refresh_stable, refresh_episodes, prev) = {
            let mut cache = lock_unpoisoned(&self.frozen_layer1);
            if let Some(entry) = cache.get_mut(scope) {
                let idle_secs = now_ts.saturating_sub(entry.last_chat_ts);
                let age_secs = now_ts.saturating_sub(entry.stable_loaded_at);
                let need_stable = !entry.initialized
                    || entry.stable_force_refresh
                    || (entry.stable_dirty && (idle_secs >= stable_idle_gate || age_secs >= stable_age_gate));
                let need_episodes = !entry.initialized
                    || entry.episodes_force_refresh
                    || (entry.episodes_dirty && idle_secs >= 1200);
                if !need_stable && !need_episodes {
                    entry.last_chat_ts = now_ts;
                    let stable = (!entry.stable_block.is_empty()).then(|| entry.stable_block.clone());
                    let eps = (!entry.episodes_block.is_empty()).then(|| entry.episodes_block.clone());
                    return (stable, eps, entry.oldest_active_episode_id, entry.core_note_keys.clone());
                }
                (Some(entry.version), need_stable, need_episodes, Some(entry.clone()))
            } else {
                (None, true, true, None)
            }
        };

        let (fresh_stable, core_note_keys, stable_loaded_at) = if refresh_stable {
            let (s, keys) = self.assemble_layer1a_stable(scope);
            (s, keys, now_ts)
        } else {
            let p = prev.as_ref().unwrap();
            (p.stable_block.clone(), p.core_note_keys.clone(), p.stable_loaded_at)
        };
        let prev_ep_anchor = prev.as_ref().map(|p| p.oldest_active_episode_id).unwrap_or(0);
        let (fresh_episodes, oldest_active_ep_id) = if refresh_episodes {
            self.assemble_layer1b_episodes(scope, group_id, now_ts, prev_ep_anchor)
        } else {
            let p = prev.as_ref().unwrap();
            (p.episodes_block.clone(), p.oldest_active_episode_id)
        };

        let mut cache = lock_unpoisoned(&self.frozen_layer1);
        let (s_dirty, s_force, e_dirty, e_force, next_ver) = match cache.get(scope) {
            Some(cur) if Some(cur.version) != seen_version => (
                cur.stable_dirty, cur.stable_force_refresh,
                cur.episodes_dirty, cur.episodes_force_refresh,
                cur.version,
            ),
            Some(cur) => (
                if refresh_stable { false } else { cur.stable_dirty },
                if refresh_stable { false } else { cur.stable_force_refresh },
                if refresh_episodes { false } else { cur.episodes_dirty },
                if refresh_episodes { false } else { cur.episodes_force_refresh },
                cur.version,
            ),
            None => (false, false, false, false, 1),
        };
        cache.insert(
            scope.to_string(),
            FrozenLayer1Memory {
                stable_block: fresh_stable.clone(),
                episodes_block: fresh_episodes.clone(),
                oldest_active_episode_id: oldest_active_ep_id,
                core_note_keys: core_note_keys.clone(),
                stable_loaded_at,
                last_chat_ts: now_ts,
                stable_dirty: s_dirty,
                stable_force_refresh: s_force,
                episodes_dirty: e_dirty,
                episodes_force_refresh: e_force,
                version: next_ver,
                initialized: true,
            },
        );
        let stable = (!fresh_stable.is_empty()).then_some(fresh_stable);
        let eps = (!fresh_episodes.is_empty()).then_some(fresh_episodes);
        (stable, eps, oldest_active_ep_id, core_note_keys)
    }

    fn assemble_layer1a_stable(&self, scope: &str) -> (String, HashSet<String>) {
        if let Ok((maybe_static, keys)) = self.store.build_static_memory_block_with_keys(scope, 12) {
            return (maybe_static.unwrap_or_default(), keys);
        }
        (String::new(), HashSet::new())
    }

    fn assemble_layer1b_episodes(&self, scope: &str, group_id: Option<&str>, now_ts: i64, prev_anchor_id: i64) -> (String, i64) {
        let mut episode_sections: Vec<String> = Vec::new();
        let mut oldest_active_ep_id = 0i64;
        let active_window_secs = self.cfg.episode_active_hours.max(1) * 3600;
        let ep_min = self.cfg.episode_min_keep.max(1);
        let ep_max = ep_min.saturating_mul(2).max(16);
        if let Ok(episodes) = self.store.list_active_episodes_asc(scope, now_ts, active_window_secs, ep_min, ep_max.saturating_mul(2)) {
            // 分块 Append-only 胶囊窗（ep_min -> ep_max）：未超上限时锁死 prev_anchor_id 头部不动，保隐式前缀缓存
            let anchored = (prev_anchor_id > 0).then(|| {
                episodes.iter().position(|e| e.id >= prev_anchor_id)
                    .map(|idx| &episodes[idx..])
                    .filter(|s| !s.is_empty() && s.len() <= ep_max)
            }).flatten();
            let selected = anchored.unwrap_or_else(|| {
                if episodes.len() > ep_max { &episodes[episodes.len().saturating_sub(ep_min)..] } else { &episodes[..] }
            });
            oldest_active_ep_id = selected.first().map(|e| e.id).unwrap_or(0);
            if let Some(ep_block) = self.store.format_episodes_block(selected, "【近期阶段记忆胶囊（按时间正序）】") {
                episode_sections.push(ep_block);
            }
        }
        if self.cfg.bot_self_memory_max > 0 {
            if let Some(gid) = group_id {
                let oldest_boundary = self.buffer.oldest_entry_boundary(gid);
                if let Ok(self_msgs) = self.store.list_bot_self_messages_asc(gid, oldest_boundary, self.cfg.bot_self_memory_max) {
                    if let Some(self_block) = self.store.format_bot_self_block(
                        &self_msgs, "【你此前在本群说过的话（当前热窗之前的发言，供保持观点一致与避免复读）】", 160,
                    ) {
                        episode_sections.push(self_block);
                    }
                }
            }
        }
        (episode_sections.join("\n\n"), oldest_active_ep_id)
    }

    /// 供 Jev 读空气 / 晒图门禁参考的极简记忆摘要（最近 3 条自身发言 + 最近 2 条阶段胶囊，防对刚聊完的话题反复插嘴）。
    pub(super) fn build_jev_recent_memory_snippet(
        &self,
        group_id: &str,
        now_ts: i64,
    ) -> Option<String> {
        let scope = format!("group_{group_id}");
        let mut parts: Vec<String> = Vec::new();
        if let Ok(self_msgs) = self.store.list_bot_self_messages_asc(group_id, None, 3) {
            if let Some(blk) = self
                .store
                .format_bot_self_block(&self_msgs, "AI近期自己说过的话：", 90)
            {
                parts.push(blk);
            }
        }
        if self.cfg.enable_long_term_memory {
            let active_window_secs = self.cfg.episode_active_hours.max(1) * 3600;
            if let Ok(eps) = self
                .store
                .list_active_episodes_asc(&scope, now_ts, active_window_secs, 2, 2)
            {
                if let Some(blk) = self.store.format_episodes_block(&eps, "本群近期阶段背景：") {
                    parts.push(blk);
                }
            }
        }
        if parts.is_empty() {
            None
        } else {
            Some(parts.join("\n"))
        }
    }

    pub(super) fn session_mutex(&self, session_key: &str) -> Arc<AsyncMutex<()>> {
        let mut guard = lock_unpoisoned(&self.session_locks);
        guard
            .entry(session_key.to_string())
            .or_insert_with(|| Arc::new(AsyncMutex::new(())))
            .clone()
    }

    /// 处理单帧 OneBot 11 文本消息（回执同步唤醒，业务消息受 `inbound_sem` 有界并发保护防 WS 洪泛打爆 2C2G）
    pub fn handle_raw_ws_frame(&self, raw_frame: String) {
        let now_ts = self.now_ts();
        self.ws_hub.touch_heartbeat(now_ts);

        match parse_onebot_frame(&raw_frame, &self.cfg) {
            Ok(InboundFrame::ApiResponse {
                echo,
                status,
                retcode,
                message_id,
                data,
            }) => {
                self.ws_hub
                    .resolve_echo(&echo, status, retcode, message_id, data);
            }
            Ok(InboundFrame::MetaHeartbeat) => {}
            Ok(InboundFrame::IgnoredEvent(_)) => {}
            Ok(InboundFrame::Message(msg)) => {
                if self.draining.load(Ordering::SeqCst) {
                    return;
                }
                let svc = self.clone();
                match self.inbound_sem.clone().try_acquire_owned() {
                    Ok(permit) => {
                        tokio::spawn(async move {
                            let _permit = permit;
                            svc.process_message(msg).await;
                        });
                    }
                    Err(_) => {
                        warn!(
                            msg_id = %msg.platform_message_id,
                            "入站 WS 并发处理队列已满，降级丢弃突发过载消息"
                        );
                    }
                }
            }
            Err(err) => {
                warn!(error = %err, "收到无法解析的 OneBot 数据帧，已忽略");
            }
        }
    }
}
