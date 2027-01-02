use super::{GroupContextBuffer, MAX_TRACKED_BOT_MSG_IDS, MAX_TRACKED_RANDOM_IMG_HASHES};
use crate::models::TriggerKind;
use crate::util::lock_unpoisoned;

impl GroupContextBuffer {
    pub fn is_bot_message_id(&self, group_id: &str, message_id: &str) -> bool {
        if message_id.is_empty() {
            return false;
        }
        let in_followup = {
            let guard = lock_unpoisoned(&self.followup);
            guard
                .get(group_id)
                .map(|st| st.bot_message_ids.iter().any(|id| id == message_id))
                .unwrap_or(false)
        };
        if in_followup {
            return true;
        }
        let guard = lock_unpoisoned(&self.inner);
        guard
            .get(group_id)
            .map(|q| {
                q.iter()
                    .rev()
                    .any(|e| e.is_bot_self && e.message_id == message_id)
            })
            .unwrap_or(false)
    }

    pub fn is_in_burst_cooldown(&self, group_id: &str, now_ts: i64) -> bool {
        let guard = lock_unpoisoned(&self.followup);
        guard
            .get(group_id)
            .map(|st| now_ts < st.burst_cooldown_until_ts)
            .unwrap_or(false)
    }

    pub fn is_in_photo_scan_cooldown(
        &self,
        group_id: &str,
        now_ts: i64,
        min_gap_secs: i64,
    ) -> bool {
        if min_gap_secs <= 0 {
            return false;
        }
        let guard = lock_unpoisoned(&self.followup);
        guard
            .get(group_id)
            .map(|st| {
                st.last_photo_scan_ts > 0
                    && now_ts.saturating_sub(st.last_photo_scan_ts) < min_gap_secs
            })
            .unwrap_or(false)
    }

    pub fn mark_photo_scan(&self, group_id: &str, now_ts: i64) {
        let mut guard = lock_unpoisoned(&self.followup);
        let st = guard.entry(group_id.to_string()).or_default();
        st.last_photo_scan_ts = now_ts;
    }

    pub fn is_random_image_in_cooldown(&self, group_id: &str, hashes: &[&str], now_ts: i64) -> bool {
        let non_empty: Vec<&str> = hashes.iter().copied().filter(|h| !h.is_empty()).collect();
        if non_empty.is_empty() {
            return false;
        }
        let guard = lock_unpoisoned(&self.followup);
        let Some(st) = guard.get(group_id) else {
            return false;
        };
        non_empty.iter().all(|h| {
            st.recent_random_img_hashes
                .get(*h)
                .is_some_and(|&until| now_ts < until)
        })
    }

    pub fn mark_random_images_cooldown(
        &self,
        group_id: &str,
        hashes: &[&str],
        ttl_secs: i64,
        now_ts: i64,
    ) {
        if ttl_secs <= 0 {
            return;
        }
        let mut guard = lock_unpoisoned(&self.followup);
        let st = guard.entry(group_id.to_string()).or_default();
        st.recent_random_img_hashes.retain(|_, &mut until| until > now_ts);
        let target_until = now_ts + ttl_secs;
        for &h in hashes {
            if h.is_empty() {
                continue;
            }
            let entry = st.recent_random_img_hashes.entry(h.to_string()).or_insert(0);
            if target_until > *entry {
                *entry = target_until;
            }
        }
        while st.recent_random_img_hashes.len() > MAX_TRACKED_RANDOM_IMG_HASHES {
            if let Some(oldest_key) = st
                .recent_random_img_hashes
                .iter()
                .min_by_key(|(_, &until)| until)
                .map(|(k, _)| k.clone())
            {
                st.recent_random_img_hashes.remove(&oldest_key);
            } else {
                break;
            }
        }
    }

    pub fn mark_peer_bot_activity(&self, group_id: &str, now_ts: i64, yield_secs: i64) {
        if yield_secs <= 0 {
            return;
        }
        let mut guard = lock_unpoisoned(&self.followup);
        let st = guard.entry(group_id.to_string()).or_default();
        let until = now_ts + yield_secs;
        if until > st.peer_bot_active_until_ts {
            st.peer_bot_active_until_ts = until;
        }
    }

    pub fn is_peer_bot_yielding(&self, group_id: &str, now_ts: i64) -> bool {
        let guard = lock_unpoisoned(&self.followup);
        guard
            .get(group_id)
            .map(|st| now_ts <= st.peer_bot_active_until_ts)
            .unwrap_or(false)
    }

    /// 记录某群友显式 `@他人/@同行Bot` 的最新时间戳，供在途 `GroupRandom`（如先发纯图紧接 `@同行Bot`）在持锁/发送前静默避让防抢答。
    pub fn mark_sender_at_other(&self, group_id: &str, sender_id: &str, now_ts: i64) {
        if sender_id.trim().is_empty() {
            return;
        }
        let mut guard = lock_unpoisoned(&self.followup);
        let st = guard.entry(group_id.to_string()).or_default();
        // 原 1v1 搭话对象一旦显式转向 `@他人/@同行Bot`，立刻结束旧保温追问窗防误揽新话题
        if st.last_partner_id == sender_id {
            st.active_until_ts = 0;
        }
        st.sender_at_other_ts
            .retain(|_, &mut ts| now_ts.saturating_sub(ts) <= 600);
        let entry = st
            .sender_at_other_ts
            .entry(sender_id.to_string())
            .or_insert(0);
        if now_ts > *entry {
            *entry = now_ts;
        }
        while st.sender_at_other_ts.len() > MAX_TRACKED_BOT_MSG_IDS {
            if let Some(oldest_key) = st
                .sender_at_other_ts
                .iter()
                .min_by_key(|(_, &ts)| ts)
                .map(|(k, _)| k.clone())
            {
                st.sender_at_other_ts.remove(&oldest_key);
            } else {
                break;
            }
        }
    }

    pub fn sender_sent_at_other_since(&self, group_id: &str, sender_id: &str, since_ts: i64) -> bool {
        if sender_id.trim().is_empty() {
            return false;
        }
        let guard = lock_unpoisoned(&self.followup);
        guard
            .get(group_id)
            .and_then(|st| st.sender_at_other_ts.get(sender_id).copied())
            .is_some_and(|ts| ts >= since_ts)
    }

    pub fn record_human_activity(&self, group_id: &str, now_ts: i64) {
        let mut guard = lock_unpoisoned(&self.followup);
        let st = guard.entry(group_id.to_string()).or_default();
        st.human_spoke_since_bot_reply = true;
        if now_ts > st.last_human_msg_ts {
            st.last_human_msg_ts = now_ts;
        }
    }

    /// 防止同行 AI 通过 `@` 或引用回复触发无限互聊循环：只要上次回复后尚无人类插话，一律断链拦截。
    pub fn peer_bot_needs_human_break(&self, group_id: &str) -> bool {
        let guard = lock_unpoisoned(&self.followup);
        guard
            .get(group_id)
            .map(|st| st.last_bot_reply_ts > 0 && !st.human_spoke_since_bot_reply)
            .unwrap_or(false)
    }

    pub fn can_chime_peer_bot(
        &self,
        group_id: &str,
        now_ts: i64,
        cooldown_secs: i64,
        human_active_window_secs: i64,
    ) -> Result<(), &'static str> {
        let guard = lock_unpoisoned(&self.followup);
        let Some(st) = guard.get(group_id) else {
            return Err("peer_bot_no_human_context");
        };
        if st.last_human_msg_ts <= 0
            || now_ts.saturating_sub(st.last_human_msg_ts) > human_active_window_secs
        {
            return Err("peer_bot_no_human_context");
        }
        if st.last_bot_reply_ts > 0 && !st.human_spoke_since_bot_reply {
            return Err("peer_bot_chain_break");
        }
        if cooldown_secs > 0
            && st.last_peer_bot_chime_ts > 0
            && now_ts.saturating_sub(st.last_peer_bot_chime_ts) < cooldown_secs
        {
            return Err("peer_bot_chime_cooldown");
        }
        Ok(())
    }

    pub fn mark_peer_bot_chime(&self, group_id: &str, now_ts: i64) {
        let mut guard = lock_unpoisoned(&self.followup);
        let st = guard.entry(group_id.to_string()).or_default();
        st.last_peer_bot_chime_ts = now_ts;
    }

    /// 普通群友对机器人明确表达驱赶/闭嘴时的局部冷静窗：
    /// 不影响全群其他人，仅立即关闭与该发送者的追问窗，并在 `duration_secs` 内停止对其触发随机插话/隐式追问。
    pub fn mute_sender_ambient(
        &self,
        group_id: &str,
        sender_id: &str,
        now_ts: i64,
        duration_secs: i64,
    ) {
        if sender_id.is_empty() || duration_secs <= 0 {
            return;
        }
        let mut guard = lock_unpoisoned(&self.followup);
        let st = guard.entry(group_id.to_string()).or_default();
        st.sender_ambient_mute_until.retain(|_, &mut until| until > now_ts);
        let until = now_ts + duration_secs;
        let entry = st
            .sender_ambient_mute_until
            .entry(sender_id.to_string())
            .or_insert(0);
        if until > *entry {
            *entry = until;
        }
        if st.last_partner_id == sender_id {
            st.active_until_ts = 0;
            st.turns_used = 0;
            st.window_opened_by_mention = false;
            st.last_partner_id.clear();
            st.followup_generation = st.followup_generation.wrapping_add(1);
        }
    }

    pub fn is_sender_ambient_muted(&self, group_id: &str, sender_id: &str, now_ts: i64) -> bool {
        if sender_id.is_empty() {
            return false;
        }
        let guard = lock_unpoisoned(&self.followup);
        guard
            .get(group_id)
            .and_then(|st| st.sender_ambient_mute_until.get(sender_id))
            .is_some_and(|&until| now_ts < until)
    }

    pub fn clear_sender_ambient_mute(&self, group_id: &str, sender_id: &str) {
        if sender_id.is_empty() {
            return;
        }
        let mut guard = lock_unpoisoned(&self.followup);
        if let Some(st) = guard.get_mut(group_id) {
            st.sender_ambient_mute_until.remove(sender_id);
        }
    }

    pub fn is_in_random_chime_cooldown(
        &self,
        group_id: &str,
        now_ts: i64,
        min_gap_secs: i64,
    ) -> bool {
        if min_gap_secs <= 0 {
            return false;
        }
        let guard = lock_unpoisoned(&self.followup);
        guard
            .get(group_id)
            .map(|st| {
                st.last_random_chime_ts > 0
                    && now_ts.saturating_sub(st.last_random_chime_ts) < min_gap_secs
            })
            .unwrap_or(false)
    }

    pub fn is_followup_window_valid(
        &self,
        group_id: &str,
        now_ts: i64,
        max_turns_cfg: usize,
    ) -> bool {
        self.is_followup_window_valid_for_sender(group_id, "", now_ts, max_turns_cfg)
    }

    /// 校验保温追问窗：若当前发言人正是本轮 1v1 对话对象，不受无关旁人 `@同行AI` 触发的 12s 全群避让误杀。
    pub fn is_followup_window_valid_for_sender(
        &self,
        group_id: &str,
        sender_id: &str,
        now_ts: i64,
        max_turns_cfg: usize,
    ) -> bool {
        if max_turns_cfg == 0 {
            return false;
        }
        let guard = lock_unpoisoned(&self.followup);
        let Some(st) = guard.get(group_id) else {
            return false;
        };
        let not_in_burst =
            st.burst_cooldown_until_ts <= 0 || now_ts >= st.burst_cooldown_until_ts;
        let is_same_partner = !sender_id.is_empty() && st.last_partner_id == sender_id;
        let not_in_peer_yield = is_same_partner
            || st.peer_bot_active_until_ts <= 0
            || now_ts > st.peer_bot_active_until_ts;
        now_ts <= st.active_until_ts
            && not_in_burst
            && not_in_peer_yield
            && st.max_turns > 0
            && st.turns_used < st.max_turns.min(max_turns_cfg)
    }

    pub fn current_followup_prob(
        &self,
        group_id: &str,
        now_ts: i64,
        probs: &[f64],
    ) -> Option<f64> {
        let guard = lock_unpoisoned(&self.followup);
        let st = guard.get(group_id)?;
        if now_ts > st.active_until_ts
            || now_ts < st.burst_cooldown_until_ts
            || st.max_turns == 0
            || st.turns_used >= st.max_turns
        {
            return None;
        }
        let p = probs
            .get(st.turns_used)
            .copied()
            .or_else(|| probs.last().copied())
            .unwrap_or(0.10);
        Some(p.clamp(0.0, 1.0))
    }

    pub fn secs_since_last_bot_reply(&self, group_id: &str, now_ts: i64) -> Option<i64> {
        let guard = lock_unpoisoned(&self.followup);
        let st = guard.get(group_id)?;
        if st.last_bot_reply_ts > 0 {
            Some(now_ts.saturating_sub(st.last_bot_reply_ts))
        } else {
            None
        }
    }

    pub fn followup_opened_by_mention(&self, group_id: &str, now_ts: i64) -> bool {
        let guard = lock_unpoisoned(&self.followup);
        guard
            .get(group_id)
            .map(|st| now_ts <= st.active_until_ts && st.window_opened_by_mention)
            .unwrap_or(false)
    }

    pub fn followup_partner_id(&self, group_id: &str, now_ts: i64) -> Option<String> {
        let guard = lock_unpoisoned(&self.followup);
        let st = guard.get(group_id)?;
        if now_ts <= st.active_until_ts && !st.last_partner_id.is_empty() {
            Some(st.last_partner_id.clone())
        } else {
            None
        }
    }

    pub fn followup_generation(&self, group_id: &str) -> u64 {
        let guard = lock_unpoisoned(&self.followup);
        guard
            .get(group_id)
            .map(|st| st.followup_generation)
            .unwrap_or(0)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_bot_reply(
        &self,
        group_id: &str,
        partner_sender_id: &str,
        sent_message_ids: &[String],
        now_ts: i64,
        window_secs: i64,
        max_turns: usize,
        burst_cooldown_secs: i64,
        trigger: TriggerKind,
        allow_open_followup: bool,
        in_existing_followup: bool,
    ) {
        let mut guard = lock_unpoisoned(&self.followup);
        let st = guard.entry(group_id.to_string()).or_default();
        st.last_bot_reply_ts = now_ts;
        st.human_spoke_since_bot_reply = false;

        for mid in sent_message_ids {
            if !mid.is_empty() && !st.bot_message_ids.iter().any(|x| x == mid) {
                if st.bot_message_ids.len() >= MAX_TRACKED_BOT_MSG_IDS {
                    st.bot_message_ids.pop_front();
                }
                st.bot_message_ids.push_back(mid.clone());
            }
        }

        if !allow_open_followup || window_secs <= 0 || max_turns == 0 {
            st.active_until_ts = 0;
            st.turns_used = 0;
            st.max_turns = max_turns;
            st.window_opened_by_mention = false;
            st.last_partner_id.clear();
            st.followup_generation = st.followup_generation.wrapping_add(1);
            return;
        }

        st.followup_generation = st.followup_generation.wrapping_add(1);
        st.last_partner_id = partner_sender_id.to_string();
        if trigger == TriggerKind::GroupFollowUp && in_existing_followup {
            st.turns_used = st.turns_used.saturating_add(1);
            if st.turns_used >= st.max_turns.max(1) {
                st.active_until_ts = 0;
                st.turns_used = 0;
                st.window_opened_by_mention = false;
                st.last_partner_id.clear();
                if burst_cooldown_secs > 0 {
                    st.burst_cooldown_until_ts = now_ts + burst_cooldown_secs;
                }
            } else {
                // 多轮追问仍在额度内时自动续期保温窗，防止模型思考/联网耗时把 45s 吃光
                st.active_until_ts = now_ts + window_secs;
            }
        } else if trigger == TriggerKind::GroupFollowUp {
            // 隐式隔空点名开启的新对话入口：新建保温窗，绝不误累旧轮数或直接打进 45s 全群冷却
            st.turns_used = 0;
            st.max_turns = max_turns;
            st.active_until_ts = now_ts + window_secs;
            st.window_opened_by_mention = false;
        } else if trigger == TriggerKind::GroupRandom {
            st.turns_used = 0;
            st.max_turns = max_turns.min(1);
            st.active_until_ts = now_ts + window_secs.min(45);
            st.window_opened_by_mention = false;
            st.last_random_chime_ts = now_ts;
        } else {
            st.turns_used = 0;
            st.max_turns = max_turns;
            st.active_until_ts = now_ts + window_secs;
            st.window_opened_by_mention = true;
        }
    }

    pub fn record_followup_silent(&self, group_id: &str) {
        let mut guard = lock_unpoisoned(&self.followup);
        if let Some(st) = guard.get_mut(group_id) {
            st.active_until_ts = 0;
            st.turns_used = 0;
            st.last_partner_id.clear();
            st.followup_generation = st.followup_generation.wrapping_add(1);
        }
    }

    /// 仅当跟进窗口代数与快照一致时才关闭窗口，防止旧异步 Jev 收尾判定误关另一位群友刚建立的新对话窗口。
    pub fn record_followup_silent_if_generation(&self, group_id: &str, expected_gen: u64) -> bool {
        let mut guard = lock_unpoisoned(&self.followup);
        if let Some(st) = guard.get_mut(group_id) {
            if st.followup_generation == expected_gen {
                st.active_until_ts = 0;
                st.turns_used = 0;
                st.last_partner_id.clear();
                st.followup_generation = st.followup_generation.wrapping_add(1);
                return true;
            }
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn followup_generation_blocks_stale_silent_close() {
        let buf = GroupContextBuffer::new(30, 120, 8, "伴侣");
        buf.record_bot_reply(
            "g1", "user_a", &["m1".into()], 100, 60, 2, 45, TriggerKind::GroupMention, true, false,
        );
        let gen_a = buf.followup_generation("g1");
        buf.record_bot_reply(
            "g1", "user_b", &["m2".into()], 105, 60, 2, 45, TriggerKind::GroupMention, true, false,
        );
        let gen_b = buf.followup_generation("g1");
        assert_ne!(gen_a, gen_b);
        assert!(
            !buf.record_followup_silent_if_generation("g1", gen_a),
            "旧 Jev 收尾判定不得误关新建立的对话窗口"
        );
        assert_eq!(buf.followup_partner_id("g1", 110).as_deref(), Some("user_b"));
        assert!(buf.record_followup_silent_if_generation("g1", gen_b));
        assert!(buf.followup_partner_id("g1", 110).is_none());
    }

    #[test]
    fn sender_ambient_mute_closes_own_followup_only_and_clears_on_reengage() {
        let buf = GroupContextBuffer::new(30, 120, 8, "小伴侣");
        buf.record_bot_reply(
            "g1", "user_a", &["m1".into()], 100, 60, 2, 45, TriggerKind::GroupMention, true, false,
        );
        buf.mute_sender_ambient("g1", "user_a", 110, 1200);
        assert!(buf.is_sender_ambient_muted("g1", "user_a", 120));
        assert!(!buf.is_sender_ambient_muted("g1", "user_b", 120));
        assert!(buf.followup_partner_id("g1", 120).is_none());
        assert!(!buf.is_sender_ambient_muted("g1", "user_a", 1311));
        buf.mute_sender_ambient("g1", "user_a", 1400, 1200);
        buf.clear_sender_ambient_mute("g1", "user_a");
        assert!(!buf.is_sender_ambient_muted("g1", "user_a", 1410));
    }
}
