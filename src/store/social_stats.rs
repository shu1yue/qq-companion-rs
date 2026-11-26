use super::relations::{strength_tier_label, BOT_RELATION_NODE};
use super::{Store, StoreError};
use crate::util::lock_unpoisoned;
use rusqlite::params;
use std::collections::{BTreeSet, HashMap, HashSet};

/// 同一发言人 90 秒内连续发送的多条消息合并为 1 个“发言轮次”，防连发刷屏虚高相邻计数。
const SAME_SPEAKER_TURN_MERGE_SECS: i64 = 90;
/// 两个不同发言人轮次间隔 <= 5 分钟视为相邻共现。
const ADJACENT_PAIR_MAX_GAP_SECS: i64 = 300;
/// `A -> B -> A` 形成一次乒乓回合的最大单步间隔（3 分钟）。
const PINGPONG_STEP_MAX_GAP_SECS: i64 = 180;

#[derive(Debug, Clone, Default)]
pub(super) struct GroupTurnTracker {
    prev_uid: String,
    prev_ts: i64,
    last_uid: String,
    last_ts: i64,
}

fn canonical_pair<'a>(a: &'a str, b: &'a str) -> (&'a str, &'a str) {
    if a < b { (a, b) } else { (b, a) }
}

impl Store {
    /// 0-Token 顺手埋点：每条群消息 O(1) 累加按日发言轮次、呼唤 Bot 次数、相邻共现与 A↔B↔A 乒乓回合。
    /// 不落盘聊天原文，30 天数据体积不足 50 KB。
    pub fn record_social_message(
        &self,
        group_id: &str,
        raw_uid: &str,
        ts: i64,
        mentioned_bot: bool,
    ) -> Result<(), StoreError> {
        let gid = group_id.trim();
        let uid = raw_uid.trim();
        if gid.is_empty() || uid.is_empty() || ts <= 0 {
            return Ok(());
        }
        let day = self.day_key(ts);

        let (is_new_turn, adj_peer, pp_peer) = {
            let mut trackers = lock_unpoisoned(&self.social_turns);
            let tr = trackers.entry(gid.to_string()).or_default();
            if tr.last_uid == uid && ts >= tr.last_ts && ts - tr.last_ts <= SAME_SPEAKER_TURN_MERGE_SECS
            {
                tr.last_ts = ts;
                (false, None, None)
            } else {
                let adj = if !tr.last_uid.is_empty()
                    && tr.last_uid != uid
                    && ts >= tr.last_ts
                    && ts - tr.last_ts <= ADJACENT_PAIR_MAX_GAP_SECS
                {
                    Some(tr.last_uid.clone())
                } else {
                    None
                };
                let pp = if !tr.prev_uid.is_empty()
                    && tr.prev_uid == uid
                    && !tr.last_uid.is_empty()
                    && tr.last_uid != uid
                    && tr.last_ts >= tr.prev_ts
                    && tr.last_ts - tr.prev_ts <= PINGPONG_STEP_MAX_GAP_SECS
                    && ts >= tr.last_ts
                    && ts - tr.last_ts <= PINGPONG_STEP_MAX_GAP_SECS
                {
                    Some(tr.last_uid.clone())
                } else {
                    None
                };
                tr.prev_uid = std::mem::take(&mut tr.last_uid);
                tr.prev_ts = tr.last_ts;
                tr.last_uid = uid.to_string();
                tr.last_ts = ts;
                (true, adj, pp)
            }
        };

        let turn_inc = i64::from(is_new_turn);
        let mention_inc = i64::from(mentioned_bot && uid != BOT_RELATION_NODE);
        let conn = lock_unpoisoned(&self.conn);
        conn.execute(
            "INSERT INTO social_activity_daily (group_id, day_key, user_id, msg_count, turn_count, mention_bot_count)
             VALUES (?1, ?2, ?3, 1, ?4, ?5)
             ON CONFLICT(group_id, day_key, user_id) DO UPDATE SET
               msg_count = msg_count + 1,
               turn_count = turn_count + excluded.turn_count,
               mention_bot_count = mention_bot_count + excluded.mention_bot_count",
            params![gid, &day, uid, turn_inc, mention_inc],
        )?;

        if let Some(peer) = adj_peer.as_deref() {
            let (ua, ub) = canonical_pair(uid, peer);
            let pp_inc = i64::from(pp_peer.as_deref() == Some(peer));
            conn.execute(
                "INSERT INTO social_pair_daily (group_id, day_key, uid_a, uid_b, adjacent_count, pingpong_count)
                 VALUES (?1, ?2, ?3, ?4, 1, ?5)
                 ON CONFLICT(group_id, day_key, uid_a, uid_b) DO UPDATE SET
                   adjacent_count = adjacent_count + 1,
                   pingpong_count = pingpong_count + excluded.pingpong_count",
                params![gid, &day, ua, ub, pp_inc],
            )?;
        }
        Ok(())
    }
}

#[derive(Default)]
struct SocialWindowTotals {
    msg_cnt: HashMap<String, i64>,
    turn_cnt: HashMap<String, i64>,
    mention_cnt: HashMap<String, i64>,
    active_days: HashMap<String, HashSet<String>>,
    all_days: BTreeSet<String>,
    pair_adj: HashMap<(String, String), (i64, i64)>,
}

impl Store {
    fn load_social_window_totals(
        &self,
        group_id: &str,
        cutoff_day: &str,
    ) -> Result<SocialWindowTotals, StoreError> {
        let mut t = SocialWindowTotals::default();
        let conn = lock_unpoisoned(&self.conn);
        let mut stmt = conn.prepare(
            "SELECT day_key, user_id, msg_count, turn_count, mention_bot_count
             FROM social_activity_daily
             WHERE group_id = ?1 AND day_key >= ?2",
        )?;
        let rows = stmt.query_map(params![group_id, cutoff_day], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, i64>(4)?,
            ))
        })?;
        for row in rows {
            let (day, uid, mc, tc, mnc) = row?;
            t.all_days.insert(day.clone());
            *t.msg_cnt.entry(uid.clone()).or_default() += mc;
            *t.turn_cnt.entry(uid.clone()).or_default() += tc;
            *t.mention_cnt.entry(uid.clone()).or_default() += mnc;
            t.active_days.entry(uid).or_default().insert(day);
        }

        let mut pstmt = conn.prepare(
            "SELECT uid_a, uid_b, SUM(adjacent_count), SUM(pingpong_count)
             FROM social_pair_daily
             WHERE group_id = ?1 AND day_key >= ?2
             GROUP BY uid_a, uid_b",
        )?;
        let prows = pstmt.query_map(params![group_id, cutoff_day], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
            ))
        })?;
        for row in prows {
            let (ua, ub, adj, pp) = row?;
            t.pair_adj.insert((ua, ub), (adj, pp));
        }
        Ok(t)
    }

    /// 按近 `days_window` 天纯统计计数表生成主人私聊 `/graph` 报表：
    /// 1) 群成员 × 机器人互动分级（L1~L4，严格剔除同行 Bot）；
    /// 2) PMI + 乒乓回合真实人类强搭子 Top 8；
    /// 3) Heider 核心人类三元闭环小团体；
    /// 4) 被 PMI 排雷的高频水王假关系。
    pub fn render_social_graph_report(
        &self,
        group_id: &str,
        bot_name: &str,
        excluded_bot_qqs: &HashSet<String>,
        days_window: i64,
        now_ts: i64,
    ) -> Result<String, StoreError> {
        let bot_label = if bot_name.trim().is_empty() {
            "本机"
        } else {
            bot_name.trim()
        };
        let cutoff_day =
            self.day_key(now_ts.saturating_sub(days_window.max(1).saturating_sub(1) * 86_400));
        let scope = format!("group_{group_id}");
        let name_map = self.load_scope_display_names(&scope);
        let totals = self.load_social_window_totals(group_id, &cutoff_day)?;
        let SocialWindowTotals {
            msg_cnt,
            turn_cnt,
            mention_cnt,
            active_days,
            all_days,
            pair_adj,
        } = totals;

        let total_turns: i64 = turn_cnt.values().sum();
        let total_adj: i64 = pair_adj.values().map(|(a, _)| *a).sum();
        if all_days.is_empty() || total_turns == 0 {
            return Ok(format!(
                "【群 {group_id} 动态关系图谱（近 {days_window} 天）】\n刚刚埋好 0-Token 计数埋点，尚无累积数据，群里聊起来后就会自动按天沉淀啦~"
            ));
        }

        let is_human = |u: &str| u != BOT_RELATION_NODE && !excluded_bot_qqs.contains(u);
        let label_of = |u: &str| -> String {
            if u == BOT_RELATION_NODE {
                bot_label.to_string()
            } else {
                name_map
                    .get(u)
                    .cloned()
                    .unwrap_or_else(|| format!("QQ:{u}"))
            }
        };

        let mut bot_rel_notes: HashMap<String, String> = HashMap::new();
        if let Ok(rels) = self.list_scope_relations(&scope) {
            for r in rels {
                if r.src_uid == BOT_RELATION_NODE {
                    bot_rel_notes.insert(
                        r.dst_uid.clone(),
                        format!(
                            "{}·{}",
                            strength_tier_label(r.effective_strength(now_ts)),
                            r.contract
                        ),
                    );
                } else if r.dst_uid == BOT_RELATION_NODE {
                    bot_rel_notes.insert(
                        r.src_uid.clone(),
                        format!(
                            "{}·{}",
                            strength_tier_label(r.effective_strength(now_ts)),
                            r.contract
                        ),
                    );
                }
            }
        }

        let total_turns_f = (total_turns as f64).max(1.0);
        let total_adj_f = (total_adj as f64).max(1.0);
        let bot_p = (*turn_cnt.get(BOT_RELATION_NODE).unwrap_or(&0) as f64) / total_turns_f;

        let mut lines = vec![format!(
            "【群 {group_id} 社交图谱报表（已累积 {} 天 | {} 发言轮次）】",
            all_days.len(),
            total_turns
        )];
        if all_days.len() < 3 {
            lines.push("（注：当前处于冷启动期，攒满 3~7 天后 PMI 排雷与三元闭环会更准）".to_string());
        }

        // 1) 群成员 × Bot 互动分级（纯人类）
        let mut bot_rank: Vec<(String, i64, usize, i64, i64, f64, f64)> = Vec::new();
        for (u, &mc) in &msg_cnt {
            if !is_human(u) || mc < 2 {
                continue;
            }
            let (ua, ub) = canonical_pair(BOT_RELATION_NODE, u);
            let (obs, pp) = *pair_adj.get(&(ua.to_string(), ub.to_string())).unwrap_or(&(0, 0));
            let dm = *mention_cnt.get(u).unwrap_or(&0);
            let days = active_days.get(u).map(HashSet::len).unwrap_or(0);
            let pu = (*turn_cnt.get(u).unwrap_or(&0) as f64) / total_turns_f;
            let exp = (2.0 * bot_p * pu * total_adj_f).max(0.5);
            let pmi = if obs > 0 { ((obs as f64) / exp).log2() } else { -2.0 };
            let raw = 0.42 * ((pp as f64).ln_1p())
                + 0.30 * ((dm as f64).ln_1p())
                + 0.18 * pmi.max(0.0)
                + 0.10 * (days as f64);
            bot_rank.push((u.clone(), mc, days, pp, dm, pmi, raw));
        }
        let max_raw = bot_rank.iter().map(|r| r.6).fold(0.0_f64, f64::max).max(0.001);
        bot_rank.sort_by(|a, b| b.6.partial_cmp(&a.6).unwrap_or(std::cmp::Ordering::Equal));
        if !bot_rank.is_empty() {
            lines.push(format!("\n1) 成员 × {bot_label}互动分级（纯人类 Top 8）"));
            for (u, mc, days, pp, dm, _, raw) in bot_rank.into_iter().take(8) {
                let norm = raw / max_raw;
                let tier = if norm >= 0.72 {
                    "L4 核心铁子"
                } else if norm >= 0.48 {
                    "L3 熟络常客"
                } else if norm >= 0.28 {
                    "L2 常规聊友"
                } else {
                    "L1 脸熟"
                };
                let sem_tag = bot_rel_notes
                    .get(&u)
                    .map(|s| format!(" [{s}]"))
                    .unwrap_or_default();
                lines.push(format!(
                    "- {}：{tier}({norm:.2}) | {mc}条/{days}天 乒乓{pp} 呼唤{dm}{sem_tag}",
                    label_of(&u)
                ));
            }
        }

        append_pair_and_triad_sections(
            &mut lines,
            bot_label,
            &pair_adj,
            &turn_cnt,
            total_turns_f,
            total_adj_f,
            excluded_bot_qqs,
            &name_map,
        );

        Ok(lines.join("\n"))
    }
}

#[allow(clippy::too_many_arguments)]
fn append_pair_and_triad_sections(
    lines: &mut Vec<String>,
    bot_label: &str,
    pair_adj: &HashMap<(String, String), (i64, i64)>,
    turn_cnt: &HashMap<String, i64>,
    total_turns_f: f64,
    total_adj_f: f64,
    excluded_bot_qqs: &HashSet<String>,
    name_map: &HashMap<String, String>,
) {
    let is_human = |u: &str| u != BOT_RELATION_NODE && !excluded_bot_qqs.contains(u);
    let label_of = |u: &str| -> String {
        if u == BOT_RELATION_NODE {
            bot_label.to_string()
        } else {
            name_map.get(u).cloned().unwrap_or_else(|| format!("QQ:{u}"))
        }
    };
    let mut strong_pairs: Vec<(String, String, i64, f64, f64, i64)> = Vec::new();
    let mut false_pos: Vec<(String, String, i64, f64, f64, i64)> = Vec::new();
    let mut strong_adj: HashMap<String, HashSet<String>> = HashMap::new();

    for ((ua, ub), &(obs, pp)) in pair_adj {
        let ta = *turn_cnt.get(ua).unwrap_or(&0);
        let tb = *turn_cnt.get(ub).unwrap_or(&0);
        if ta < 3 || tb < 3 {
            continue;
        }
        let exp = 2.0 * (ta as f64 / total_turns_f) * (tb as f64 / total_turns_f) * total_adj_f;
        if exp < 0.8 {
            continue;
        }
        let lift = (obs as f64) / exp;
        let pmi = if obs > 0 { lift.log2() } else { -3.0 };
        if is_human(ua) && is_human(ub) && pmi >= 0.25 && pp >= 2 && obs >= 4 {
            strong_pairs.push((ua.clone(), ub.clone(), obs, exp, pmi, pp));
            strong_adj.entry(ua.clone()).or_default().insert(ub.clone());
            strong_adj.entry(ub.clone()).or_default().insert(ua.clone());
        } else if (is_human(ua) || ua == BOT_RELATION_NODE)
            && (is_human(ub) || ub == BOT_RELATION_NODE)
            && exp >= 6.0
            && pmi <= -0.35
        {
            false_pos.push((ua.clone(), ub.clone(), obs, exp, pmi, pp));
        }
    }

    strong_pairs.sort_by(|a, b| {
        ((b.5 as f64) * b.4.max(0.2))
            .partial_cmp(&((a.5 as f64) * a.4.max(0.2)))
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    if !strong_pairs.is_empty() {
        lines.push("\n2) PMI + 乒乓强搭子（纯人类 Top 8）".to_string());
        for (ua, ub, obs, exp, pmi, pp) in strong_pairs.into_iter().take(8) {
            lines.push(format!(
                "- {} ↔ {} | 乒乓{pp} 相邻{obs}/{exp:.1} PMI {pmi:+.2}",
                label_of(&ua),
                label_of(&ub)
            ));
        }
    }

    let mut triads: BTreeSet<(String, String, String)> = BTreeSet::new();
    for (a, nbrs_a) in &strong_adj {
        for b in nbrs_a {
            if b <= a {
                continue;
            }
            if let Some(nbrs_b) = strong_adj.get(b) {
                for c in nbrs_a.intersection(nbrs_b) {
                    if c > b {
                        triads.insert((a.clone(), b.clone(), c.clone()));
                    }
                }
            }
        }
    }
    if !triads.is_empty() {
        lines.push("\n3) 核心人类小团体（Heider 三元闭环）".to_string());
        for (a, b, c) in triads.into_iter().take(5) {
            lines.push(format!("- {} — {} — {}", label_of(&a), label_of(&b), label_of(&c)));
        }
    }

    false_pos.sort_by(|a, b| a.4.partial_cmp(&b.4).unwrap_or(std::cmp::Ordering::Equal));
    if !false_pos.is_empty() {
        lines.push("\n4) PMI 排雷的高频假关系（各聊各的大水怪）".to_string());
        for (ua, ub, obs, exp, pmi, pp) in false_pos.into_iter().take(4) {
            lines.push(format!(
                "- {} ↔ {} | 相邻{obs}/{exp:.1} PMI {pmi:+.2} 乒乓{pp}",
                label_of(&ua),
                label_of(&ub)
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn social_stats_tracks_turns_pingpong_pmi_triads_and_excludes_peer_bots() {
        let tmp = TempDir::new().unwrap();
        let store = Store::open(tmp.path(), 8).unwrap();
        let mut ts = 1_774_300_000i64;
        store.upsert_memory_profile("group_g1", "101", "阿明", "", "群友", ts).unwrap();
        store.upsert_memory_profile("group_g1", "102", "老林", "", "群友", ts).unwrap();
        store.upsert_memory_profile("group_g1", "103", "小周", "", "群友", ts).unwrap();
        store.upsert_memory_profile("group_g1", "104", "阿杰", "", "群友", ts).unwrap();

        // 101 <-> BOT 高频乒乓
        for _ in 0..6 {
            store.record_social_message("g1", "101", ts, true).unwrap();
            store.record_social_message("g1", "101", ts + 5, false).unwrap(); // 90s 内连发合并为 1 轮
            ts += 20;
            store.record_social_message("g1", BOT_RELATION_NODE, ts, false).unwrap();
            ts += 20;
        }
        // 101 <-> 102 <-> 103 形成强人类三元闭环 + 另一拨 104 <-> 999(peer bot) 噪音
        for (a, b) in [("101", "102"), ("102", "103"), ("101", "103"), ("104", "999")] {
            for _ in 0..5 {
                store.record_social_message("g1", a, ts, false).unwrap();
                ts += 15;
                store.record_social_message("g1", b, ts, false).unwrap();
                ts += 15;
            }
            ts += 400; // 断开不同对话段的相邻关联
        }

        let excluded: HashSet<String> = ["999".to_string()].into_iter().collect();
        let report = store
            .render_social_graph_report("g1", "小星", &excluded, 30, ts)
            .unwrap();
        assert!(report.contains("阿明：L4 核心铁子"), "report:\n{report}");
        assert!(report.contains("阿明 ↔ 老林") || report.contains("老林 ↔ 阿明"), "report:\n{report}");
        assert!(report.contains("Heider 三元闭环"), "report:\n{report}");
        assert!(!report.contains("QQ:999"), "同行 Bot 绝不能混进人类强搭子与成员榜: {report}");
    }
}
