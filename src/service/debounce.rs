use super::heuristics::{build_media_label, debounce_batch_key};
use super::{BridgeService, DispatchedBatch};
use crate::models::{MediaAttachment, NormalizedMessage, Scene, TriggerKind};
use crate::util::lock_unpoisoned;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::Notify;

const MAX_COALESCED_LINES: usize = 12;
const MAX_VOICE_MSG_IDS: usize = 4;
const MAX_MERGED_IMAGES: usize = 8;

struct DebounceSlot<T> {
    generation: u64,
    started_at: Instant,
    deadline: Instant,
    payload: T,
}

struct DebounceQueueInner<T> {
    next_gen: u64,
    slots: HashMap<String, DebounceSlot<T>>,
}

pub(super) enum EnqueueOutcome<R> {
    SpawnNew(u64),
    Merged(R),
}

pub(super) enum TimerStep<T> {
    Ready(Box<T>),
    Wait(Duration),
    Gone,
}

/// 原子合并防抖队列：
/// - 同一 `(session_key, user_id)` 绝不覆盖丢消息；
/// - 配合 `Notify` 唤醒，当截止时间缩短或槽位提前取消时立刻响应，不再傻睡过期的旧定时时长。
pub(super) struct DebounceQueue<T> {
    inner: Arc<Mutex<DebounceQueueInner<T>>>,
    wakeup: Arc<Notify>,
}

impl<T> Clone for DebounceQueue<T> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
            wakeup: self.wakeup.clone(),
        }
    }
}

impl<T> DebounceQueue<T> {
    pub(super) fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(DebounceQueueInner {
                next_gen: 0,
                slots: HashMap::new(),
            })),
            wakeup: Arc::new(Notify::new()),
        }
    }

    pub(super) fn try_merge<F, R>(&self, key: &str, extend_ms: u64, merge_fn: F) -> Option<R>
    where
        F: FnOnce(&mut T) -> R,
    {
        let mut guard = lock_unpoisoned(&self.inner);
        let slot = guard.slots.get_mut(key)?;
        let now = Instant::now();
        let max_cap = slot.started_at + Duration::from_millis((extend_ms * 2).max(2000));
        let extended = now + Duration::from_millis(extend_ms);
        let new_deadline = extended.min(max_cap);
        let shortened = new_deadline < slot.deadline;
        slot.deadline = new_deadline;
        let out = merge_fn(&mut slot.payload);
        drop(guard);
        if shortened {
            self.wakeup.notify_waiters();
        }
        Some(out)
    }

    pub(super) fn enqueue_or_merge<F, R>(
        &self,
        key: String,
        initial_ms: u64,
        payload: T,
        merge_fn: F,
    ) -> EnqueueOutcome<R>
    where
        F: FnOnce(&mut T, T) -> R,
    {
        let now = Instant::now();
        let deadline = now + Duration::from_millis(initial_ms);
        let mut guard = lock_unpoisoned(&self.inner);
        if let Some(slot) = guard.slots.get_mut(&key) {
            let max_cap = slot.started_at + Duration::from_millis((initial_ms * 2).max(2000));
            let new_deadline = deadline.min(max_cap);
            let shortened = new_deadline < slot.deadline;
            slot.deadline = new_deadline;
            let merged_meta = merge_fn(&mut slot.payload, payload);
            drop(guard);
            if shortened {
                self.wakeup.notify_waiters();
            }
            return EnqueueOutcome::Merged(merged_meta);
        }
        guard.next_gen = guard.next_gen.wrapping_add(1).max(1);
        let gen = guard.next_gen;
        guard.slots.insert(
            key,
            DebounceSlot {
                generation: gen,
                started_at: now,
                deadline,
                payload,
            },
        );
        EnqueueOutcome::SpawnNew(gen)
    }

    pub(super) fn remove(&self, key: &str) -> Option<T> {
        let removed = lock_unpoisoned(&self.inner)
            .slots
            .remove(key)
            .map(|slot| slot.payload);
        if removed.is_some() {
            self.wakeup.notify_waiters();
        }
        removed
    }

    pub(super) fn remove_if<F>(&self, key: &str, pred: F) -> Option<T>
    where
        F: FnOnce(&T) -> bool,
    {
        let removed = {
            let mut guard = lock_unpoisoned(&self.inner);
            if guard.slots.get(key).is_some_and(|s| pred(&s.payload)) {
                guard.slots.remove(key).map(|s| s.payload)
            } else {
                None
            }
        };
        if removed.is_some() {
            self.wakeup.notify_waiters();
        }
        removed
    }

    pub(super) fn has_session(&self, session_key: &str) -> bool {
        let prefix = format!("{session_key}:");
        let guard = lock_unpoisoned(&self.inner);
        guard
            .slots
            .keys()
            .any(|k| k == session_key || k.starts_with(&prefix))
    }

    pub(super) fn poll_step(&self, key: &str, expected_gen: u64) -> TimerStep<T> {
        let mut guard = lock_unpoisoned(&self.inner);
        match guard.slots.get(key) {
            None => TimerStep::Gone,
            Some(slot) if slot.generation != expected_gen => TimerStep::Gone,
            Some(slot) => {
                let now = Instant::now();
                if now >= slot.deadline {
                    let finished = guard.slots.remove(key).expect("checked Some").payload;
                    TimerStep::Ready(Box::new(finished))
                } else {
                    TimerStep::Wait(slot.deadline.saturating_duration_since(now))
                }
            }
        }
    }

    pub(super) fn clear_all(&self) {
        let had_items = {
            let mut guard = lock_unpoisoned(&self.inner);
            let non_empty = !guard.slots.is_empty();
            guard.slots.clear();
            non_empty
        };
        if had_items {
            self.wakeup.notify_waiters();
        }
    }

    pub(super) async fn wait_next_ready(&self, key: &str, expected_gen: u64) -> Option<Box<T>> {
        loop {
            // 先注册并 enable Notified 再进锁检查状态，彻底消除 poll_step 与 notified 间的唤醒丢失竞态
            let notified = self.wakeup.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            match self.poll_step(key, expected_gen) {
                TimerStep::Ready(finished) => return Some(finished),
                TimerStep::Gone => return None,
                TimerStep::Wait(dur) => {
                    let _ = tokio::time::timeout(dur, notified).await;
                }
            }
        }
    }
}

pub(super) struct PendingJevEntry {
    pub(super) latest_msg: NormalizedMessage,
    pub(super) is_reply_to_bot: bool,
    pub(super) is_peer_bot: bool,
    pub(super) quoted_summary: Option<String>,
    pub(super) quoted_images: Vec<MediaAttachment>,
    pub(super) resolved_at_others: Vec<String>,
    pub(super) merged_images: Vec<MediaAttachment>,
    pub(super) has_voice_record: bool,
    pub(super) voice_msg_ids: Vec<String>,
    pub(super) coalesced_lines: Vec<String>,
    pub(super) coalesced_msg_ids: Vec<String>,
    pub(super) eligible_for_random: bool,
    pub(super) eligible_for_followup: bool,
}

pub(super) fn merge_normalized_msg(
    existing: &mut NormalizedMessage,
    incoming: NormalizedMessage,
) -> String {
    let old_dedup_key = existing.dedup_key.clone();
    let prev_mention_bot = existing.mention_bot;
    let prev_name_matched = existing.name_matched;
    let prev_reply_to_message = existing.reply_to_message;
    let prev_reply_to_msg_id = existing.reply_to_message_id.clone();
    let mut merged_targets = existing.mentioned_targets.clone();
    for t in &incoming.mentioned_targets {
        if !merged_targets.contains(t) {
            merged_targets.push(t.clone());
        }
    }
    let mut merged_qqs = existing.mentioned_qqs.clone();
    for q in &incoming.mentioned_qqs {
        if !merged_qqs.contains(q) {
            merged_qqs.push(q.clone());
        }
    }
    let mut merged_media = existing.media.clone();
    for m in &incoming.media {
        if merged_media.len() < MAX_MERGED_IMAGES * 2 {
            merged_media.push(m.clone());
        }
    }
    let prev_non_text = existing.has_non_text_segment;
    let both_pure_forward = existing.is_pure_forward && incoming.is_pure_forward;

    *existing = incoming;
    existing.mention_bot |= prev_mention_bot;
    existing.name_matched |= prev_name_matched;
    existing.reply_to_message |= prev_reply_to_message;
    if existing.reply_to_message_id.is_none() {
        existing.reply_to_message_id = prev_reply_to_msg_id;
    }
    existing.mentioned_targets = merged_targets;
    existing.mentioned_qqs = merged_qqs;
    existing.is_pure_forward = both_pure_forward;
    existing.media = merged_media;
    existing.has_non_text_segment |= prev_non_text;
    old_dedup_key
}

fn push_unique_bounded(dst: &mut Vec<String>, src: &[String], cap: usize) {
    for item in src {
        if dst.len() >= cap {
            break;
        }
        if !item.is_empty() && !dst.iter().any(|x| x == item) {
            dst.push(item.clone());
        }
    }
}

fn push_bounded_lines(dst: &mut Vec<String>, src: &[String]) {
    for line in src {
        if dst.len() >= MAX_COALESCED_LINES {
            break;
        }
        if !line.is_empty() {
            dst.push(line.clone());
        }
    }
}

fn push_bounded_images(dst: &mut Vec<MediaAttachment>, src: &[MediaAttachment], max_images: usize) {
    let cap = max_images.clamp(1, MAX_MERGED_IMAGES);
    for img in src {
        if dst.len() < cap {
            dst.push(img.clone());
        }
    }
}

impl PendingJevEntry {
    fn merge_entry(&mut self, incoming: PendingJevEntry, max_images: usize) -> String {
        let old_dedup_key = merge_normalized_msg(&mut self.latest_msg, incoming.latest_msg);
        self.is_reply_to_bot |= incoming.is_reply_to_bot;
        self.is_peer_bot |= incoming.is_peer_bot;
        if let Some(q) = incoming.quoted_summary.filter(|s| !s.trim().is_empty()) {
            self.quoted_summary = Some(q);
        }
        push_bounded_images(&mut self.quoted_images, &incoming.quoted_images, max_images);
        push_unique_bounded(&mut self.resolved_at_others, &incoming.resolved_at_others, 8);
        push_bounded_images(&mut self.merged_images, &incoming.merged_images, max_images);
        self.has_voice_record |= incoming.has_voice_record;
        push_unique_bounded(&mut self.voice_msg_ids, &incoming.voice_msg_ids, MAX_VOICE_MSG_IDS);
        push_bounded_lines(&mut self.coalesced_lines, &incoming.coalesced_lines);
        push_unique_bounded(
            &mut self.coalesced_msg_ids,
            &incoming.coalesced_msg_ids,
            MAX_COALESCED_LINES,
        );
        self.eligible_for_random |= incoming.eligible_for_random;
        self.eligible_for_followup |= incoming.eligible_for_followup;
        old_dedup_key
    }
}

impl DispatchedBatch {
    fn merge_batch(&mut self, incoming: DispatchedBatch, max_images: usize) -> String {
        let old_dedup_key = merge_normalized_msg(&mut self.latest_msg, incoming.latest_msg);
        self.is_reply_to_bot |= incoming.is_reply_to_bot;
        self.is_peer_bot |= incoming.is_peer_bot;
        self.jev_value_risk |= incoming.jev_value_risk;
        self.jev_hidden_meme |= incoming.jev_hidden_meme;
        if self.latest_msg.scene == Scene::Group
            && (incoming.trigger == TriggerKind::GroupMention
                || self.latest_msg.mention_bot
                || self.latest_msg.name_matched
                || self.is_reply_to_bot)
        {
            self.trigger = TriggerKind::GroupMention;
        }
        if let Some(q) = incoming.quoted_summary.filter(|s| !s.trim().is_empty()) {
            self.quoted_summary = Some(q);
        }
        push_bounded_images(&mut self.quoted_images, &incoming.quoted_images, max_images);
        push_bounded_images(&mut self.merged_images, &incoming.merged_images, max_images);
        self.has_voice_record |= incoming.has_voice_record;
        push_unique_bounded(&mut self.voice_msg_ids, &incoming.voice_msg_ids, MAX_VOICE_MSG_IDS);
        push_bounded_lines(&mut self.coalesced_lines, &incoming.coalesced_lines);
        push_unique_bounded(
            &mut self.coalesced_msg_ids,
            &incoming.coalesced_msg_ids,
            MAX_COALESCED_LINES,
        );
        old_dedup_key
    }
}

impl BridgeService {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn try_coalesce_into_pending_jev(
        &self,
        msg: &NormalizedMessage,
        is_reply_to_bot: bool,
        quoted_summary: Option<String>,
        quoted_images: &[MediaAttachment],
        resolved_at_others: &[String],
        images: &[MediaAttachment],
        has_voice: bool,
        eligible_for_random: bool,
        eligible_for_followup: bool,
        pre_jev_ms: u64,
    ) -> Option<String> {
        let key = debounce_batch_key(msg);
        let max_images = self.cfg.max_images_per_message.clamp(1, MAX_MERGED_IMAGES);
        let line = build_media_label(&msg.text, images, has_voice);
        let msg_id = msg.platform_message_id.clone();
        let incoming = PendingJevEntry {
            latest_msg: msg.clone(),
            is_reply_to_bot,
            is_peer_bot: false,
            quoted_summary,
            quoted_images: quoted_images.to_vec(),
            resolved_at_others: resolved_at_others.to_vec(),
            merged_images: images.to_vec(),
            has_voice_record: has_voice,
            voice_msg_ids: if has_voice
                && !msg_id.is_empty()
                && !msg.text.starts_with("（语音消息）：")
            {
                vec![msg_id.clone()]
            } else {
                Vec::new()
            },
            coalesced_lines: if line.is_empty() {
                Vec::new()
            } else {
                vec![line]
            },
            coalesced_msg_ids: if msg_id.is_empty() {
                Vec::new()
            } else {
                vec![msg_id]
            },
            eligible_for_random,
            eligible_for_followup,
        };
        self.pending_jev
            .try_merge(&key, pre_jev_ms, |slot| slot.merge_entry(incoming, max_images))
    }

    pub(super) fn drain_pending_jev_for_sender(
        &self,
        msg: &NormalizedMessage,
    ) -> Option<PendingJevEntry> {
        let key = debounce_batch_key(msg);
        self.pending_jev.remove(&key)
    }

    pub(super) fn drain_pending_random_photo_batch_for_sender(
        &self,
        msg: &NormalizedMessage,
    ) -> Option<DispatchedBatch> {
        let key = debounce_batch_key(msg);
        self.pending_batches.remove_if(&key, |b| {
            b.trigger == TriggerKind::GroupRandom
                && !b.latest_msg.mention_bot
                && !b.is_reply_to_bot
                && b.latest_msg.text.trim().is_empty()
                && b.merged_images.iter().any(|m| !m.is_sticker)
        })
    }

    pub(super) fn drain_pending_random_photo_jev_for_sender(
        &self,
        msg: &NormalizedMessage,
    ) -> Option<PendingJevEntry> {
        let key = debounce_batch_key(msg);
        self.pending_jev.remove_if(&key, |e| {
            e.latest_msg.text.trim().is_empty() && e.merged_images.iter().any(|m| !m.is_sticker)
        })
    }

    pub(super) fn enqueue_or_merge_pending_jev(
        &self,
        entry: PendingJevEntry,
        pre_jev_ms: u64,
    ) -> Option<String> {
        if self.is_draining() {
            return None;
        }
        let key = debounce_batch_key(&entry.latest_msg);
        let max_images = self.cfg.max_images_per_message.clamp(1, MAX_MERGED_IMAGES);
        let gen = match self.pending_jev.enqueue_or_merge(
            key.clone(),
            pre_jev_ms,
            entry,
            |existing, incoming| existing.merge_entry(incoming, max_images),
        ) {
            EnqueueOutcome::SpawnNew(gen) => gen,
            EnqueueOutcome::Merged(old_dedup_key) => return Some(old_dedup_key),
        };

        let svc = self.clone();
        tokio::spawn(async move {
            if let Some(finished) = svc.pending_jev.wait_next_ready(&key, gen).await {
                if svc.is_draining() {
                    return;
                }
                let _inflight_guard = svc.track_inflight_task();
                svc.evaluate_jev_and_dispatch(*finished).await;
            }
        });
        None
    }

    pub(super) fn has_pending_batch_for_session(&self, session_key: &str) -> bool {
        self.pending_batches.has_session(session_key)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn try_coalesce_into_pending(
        &self,
        msg: &NormalizedMessage,
        is_reply_to_bot: bool,
        quoted_summary: Option<String>,
        quoted_images: &[MediaAttachment],
        images: &[MediaAttachment],
        has_voice: bool,
        debounce_ms: u64,
    ) -> Option<String> {
        let key = debounce_batch_key(msg);
        let max_images = self.cfg.max_images_per_message.clamp(1, MAX_MERGED_IMAGES);
        let effective_ms = if msg.scene == Scene::Group && (msg.mention_bot || is_reply_to_bot) {
            debounce_ms.min(2000)
        } else {
            debounce_ms
        };
        let line = build_media_label(&msg.text, images, has_voice);
        let msg_id = msg.platform_message_id.clone();

        self.pending_batches.try_merge(&key, effective_ms, |batch| {
            let old_dedup_key = merge_normalized_msg(&mut batch.latest_msg, msg.clone());
            batch.is_reply_to_bot |= is_reply_to_bot;
            if batch.latest_msg.scene == Scene::Group
                && (batch.latest_msg.mention_bot
                    || batch.latest_msg.name_matched
                    || batch.is_reply_to_bot)
            {
                batch.trigger = TriggerKind::GroupMention;
            }
            if let Some(q) = quoted_summary.filter(|s| !s.trim().is_empty()) {
                batch.quoted_summary = Some(q);
            }
            push_bounded_images(&mut batch.quoted_images, quoted_images, max_images);
            push_bounded_images(&mut batch.merged_images, images, max_images);
            if has_voice {
                batch.has_voice_record = true;
                if !msg_id.is_empty()
                    && !msg.text.starts_with("（语音消息）：")
                    && batch.voice_msg_ids.len() < MAX_VOICE_MSG_IDS
                    && !batch.voice_msg_ids.iter().any(|x| x == &msg_id)
                {
                    batch.voice_msg_ids.push(msg_id.clone());
                }
            }
            if !msg_id.is_empty()
                && batch.coalesced_msg_ids.len() < MAX_COALESCED_LINES
                && !batch.coalesced_msg_ids.iter().any(|x| x == &msg_id)
            {
                batch.coalesced_msg_ids.push(msg_id);
            }
            if !line.is_empty() && batch.coalesced_lines.len() < MAX_COALESCED_LINES {
                batch.coalesced_lines.push(line);
            }
            old_dedup_key
        })
    }

    pub(super) fn enqueue_or_merge_batch(
        &self,
        batch: DispatchedBatch,
        debounce_ms: u64,
    ) -> Option<String> {
        if self.is_draining() {
            return None;
        }
        let key = debounce_batch_key(&batch.latest_msg);
        let max_images = self.cfg.max_images_per_message.clamp(1, MAX_MERGED_IMAGES);
        let gen = match self.pending_batches.enqueue_or_merge(
            key.clone(),
            debounce_ms,
            batch,
            |existing, incoming| existing.merge_batch(incoming, max_images),
        ) {
            EnqueueOutcome::SpawnNew(gen) => gen,
            EnqueueOutcome::Merged(old_dedup_key) => return Some(old_dedup_key),
        };

        let svc = self.clone();
        tokio::spawn(async move {
            if let Some(finished) = svc.pending_batches.wait_next_ready(&key, gen).await {
                if svc.is_draining() {
                    return;
                }
                let _inflight_guard = svc.track_inflight_task();
                svc.execute_batch(*finished).await;
            }
        });
        None
    }
}
