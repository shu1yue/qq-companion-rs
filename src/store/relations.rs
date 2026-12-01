use super::{Store, StoreError};
use crate::util::{lock_unpoisoned, truncate_chars};
use rusqlite::params;
use std::collections::{HashMap, HashSet};

pub const BOT_RELATION_NODE: &str = "BOT";

/// 关系强度指数半衰期（天）：久不互动按 21 天半衰期平滑降温至持久熟悉度底线。
const STRENGTH_HALF_LIFE_DAYS: f64 = 21.0;
/// 情绪温度与支配度向中性基线回归的半衰期（天）。
const AXIS_HALF_LIFE_DAYS: f64 = 30.0;
const WARMTH_NEUTRAL_BASELINE: f64 = 0.15;
const MAX_NOTE_CHARS: usize = 56;

#[derive(Debug, Clone)]
pub struct MemoryRelationRecord {
    pub scope: String,
    pub src_uid: String,
    pub dst_uid: String,
    pub strength: f64,
    pub warmth: f64,
    pub dominance: f64,
    pub contract: String,
    pub note: String,
    pub interactions: i64,
    pub last_interact_ts: i64,
    pub updated_ts: i64,
}

#[derive(Debug, Clone)]
pub struct RelationUpsertInput<'a> {
    pub scope: &'a str,
    pub node_a: &'a str,
    pub node_b: &'a str,
    pub target_strength: f64,
    pub target_warmth: f64,
    pub target_dominance: f64,
    pub contract: &'a str,
    pub note: &'a str,
    pub now_ts: i64,
}

impl MemoryRelationRecord {
    pub fn effective_strength(&self, now_ts: i64) -> f64 {
        decay_strength(self.strength, self.last_interact_ts, now_ts)
    }

    pub fn effective_warmth(&self, now_ts: i64) -> f64 {
        decay_axis(
            self.warmth,
            WARMTH_NEUTRAL_BASELINE,
            self.last_interact_ts,
            now_ts,
        )
    }

    pub fn effective_dominance(&self, now_ts: i64) -> f64 {
        decay_axis(self.dominance, 0.0, self.last_interact_ts, now_ts)
    }

    fn other_node(&self, uid: &str) -> Option<&str> {
        if self.src_uid == uid {
            Some(self.dst_uid.as_str())
        } else if self.dst_uid == uid {
            Some(self.src_uid.as_str())
        } else {
            None
        }
    }

    /// 返回从 `perspective_uid` 视角出发的支配度（正值=该方更占主动/拿捏对方，负值=偏配合/被对方带节奏）。
    fn dominance_from(&self, perspective_uid: &str, now_ts: i64) -> f64 {
        let eff = self.effective_dominance(now_ts);
        if self.src_uid == perspective_uid {
            eff
        } else {
            -eff
        }
    }
}

pub fn decay_strength(strength: f64, last_ts: i64, now_ts: i64) -> f64 {
    let clamped = strength.clamp(0.05, 1.0);
    let days_idle = (now_ts.saturating_sub(last_ts) as f64) / 86_400.0;
    if days_idle <= 0.0 {
        return clamped;
    }
    // 老熟人保留持久熟悉底线（最高 0.25），不会几周没聊就瞬间归零变陌生人
    let floor = (clamped * 0.35).min(0.25);
    let decayed = floor + (clamped - floor) * 0.5_f64.powf(days_idle / STRENGTH_HALF_LIFE_DAYS);
    decayed.clamp(0.05, 1.0)
}

pub fn decay_axis(value: f64, baseline: f64, last_ts: i64, now_ts: i64) -> f64 {
    let clamped = value.clamp(-1.0, 1.0);
    let days_idle = (now_ts.saturating_sub(last_ts) as f64) / 86_400.0;
    if days_idle <= 0.0 {
        return clamped;
    }
    let decayed = baseline + (clamped - baseline) * 0.5_f64.powf(days_idle / AXIS_HALF_LIFE_DAYS);
    decayed.clamp(-1.0, 1.0)
}

pub fn normalize_relation_node(
    raw: &str,
    bot_qq: &str,
    bot_aliases: &[String],
) -> Option<String> {
    let t = raw.trim().trim_start_matches("QQ:").trim();
    if t.is_empty() {
        return None;
    }
    let lower = t.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "bot" | "self" | "assistant" | "机器人" | "我自己" | "助手" | "小星" | "星澜"
    ) || (!bot_qq.is_empty() && t == bot_qq)
        || bot_aliases
            .iter()
            .any(|a| !a.trim().is_empty() && a.trim().eq_ignore_ascii_case(t))
    {
        return Some(BOT_RELATION_NODE.to_string());
    }
    if t.bytes().all(|b| b.is_ascii_digit()) {
        Some(t.to_string())
    } else {
        None
    }
}

pub fn normalize_social_contract(raw: &str) -> &'static str {
    let t = raw.trim();
    if t.contains("共同分享") || t.contains("共担") || t.contains("护短") {
        "共同分享"
    } else if t.contains("权威") || t.contains("师徒") || t.contains("前辈") {
        "权威排序"
    } else if t.contains("市场") || t.contains("算账") || t.contains("交易") || t.contains("记账") {
        "市场定价"
    } else {
        "平等匹配"
    }
}

fn canonicalize_edge(a: &str, b: &str, dominance_a_over_b: f64) -> Option<(String, String, f64)> {
    let na = a.trim();
    let nb = b.trim();
    if na.is_empty() || nb.is_empty() || na == nb {
        return None;
    }
    if na < nb {
        Some((na.to_string(), nb.to_string(), dominance_a_over_b))
    } else {
        Some((nb.to_string(), na.to_string(), -dominance_a_over_b))
    }
}

pub fn strength_tier_label(eff_s: f64) -> &'static str {
    if eff_s >= 0.75 {
        "铁杆熟人"
    } else if eff_s >= 0.52 {
        "常聊熟友"
    } else if eff_s >= 0.30 {
        "普通熟脸"
    } else {
        "刚混脸熟"
    }
}

fn vibe_label(eff_w: f64, eff_d: f64, is_bot_edge: bool) -> String {
    let warm = if eff_w >= 0.45 {
        "熟稔护短"
    } else if eff_w >= 0.12 {
        "轻松互怼"
    } else if eff_w >= -0.22 {
        "平淡克制"
    } else {
        "爱抬杠较真"
    };
    let dom_tail = if eff_d >= 0.30 {
        if is_bot_edge {
            "·你常拿捏调侃对方"
        } else {
            "·占主动"
        }
    } else if eff_d <= -0.30 {
        if is_bot_edge {
            "·对方爱逗你带节奏"
        } else {
            "·偏配合或常向对方请教"
        }
    } else {
        ""
    };
    format!("{warm}{dom_tail}")
}

fn map_relation(row: &rusqlite::Row<'_>) -> rusqlite::Result<MemoryRelationRecord> {
    Ok(MemoryRelationRecord {
        scope: row.get(0)?,
        src_uid: row.get(1)?,
        dst_uid: row.get(2)?,
        strength: row.get(3)?,
        warmth: row.get(4)?,
        dominance: row.get(5)?,
        contract: row.get(6)?,
        note: row.get(7)?,
        interactions: row.get(8)?,
        last_interact_ts: row.get(9)?,
        updated_ts: row.get(10)?,
    })
}

impl Store {
    /// 平滑写入/演化一条关系边（带指数降温先验 + 单批防刷屏限幅，杜绝刷十句彩虹屁直接拉满或一次互怼洗白老熟人）。
    pub fn upsert_distilled_relation(&self, input: RelationUpsertInput<'_>) -> Result<bool, StoreError> {
        let Some((src_uid, dst_uid, target_dom)) =
            canonicalize_edge(input.node_a, input.node_b, input.target_dominance.clamp(-1.0, 1.0))
        else {
            return Ok(false);
        };
        let target_s = input.target_strength.clamp(0.05, 1.0);
        let target_w = input.target_warmth.clamp(-1.0, 1.0);
        let contract = normalize_social_contract(input.contract);
        let clean_note = truncate_chars(input.note.trim(), MAX_NOTE_CHARS);

        let conn = lock_unpoisoned(&self.conn);
        let existing: Option<MemoryRelationRecord> = conn
            .query_row(
                "SELECT scope, src_uid, dst_uid, strength, warmth, dominance, contract, note, interactions, last_interact_ts, updated_ts
                 FROM memory_relations
                 WHERE scope = ?1 AND src_uid = ?2 AND dst_uid = ?3",
                params![input.scope, &src_uid, &dst_uid],
                map_relation,
            )
            .ok();

        let (new_s, new_w, new_d, new_note, interactions) = match existing {
            Some(old) => {
                let cur_s = old.effective_strength(input.now_ts);
                let cur_w = old.effective_warmth(input.now_ts);
                let cur_d = old.effective_dominance(input.now_ts);
                let blended_s = cur_s * 0.72 + target_s * 0.28;
                let ns = (cur_s + (blended_s - cur_s).clamp(-0.14, 0.12)).clamp(0.05, 1.0);
                let nw = (cur_w + (target_w - cur_w).clamp(-0.18, 0.18)).clamp(-1.0, 1.0);
                let nd = (cur_d + (target_dom - cur_d).clamp(-0.15, 0.15)).clamp(-1.0, 1.0);
                let note = if clean_note.is_empty() {
                    old.note
                } else {
                    clean_note
                };
                (ns, nw, nd, note, old.interactions.saturating_add(1))
            }
            None => (
                target_s.clamp(0.15, 0.52),
                target_w.clamp(-0.45, 0.55),
                target_dom.clamp(-0.45, 0.45),
                clean_note,
                1,
            ),
        };

        conn.execute(
            "INSERT INTO memory_relations (scope, src_uid, dst_uid, strength, warmth, dominance, contract, note, interactions, last_interact_ts, updated_ts)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?10)
             ON CONFLICT(scope, src_uid, dst_uid) DO UPDATE SET
               strength = excluded.strength,
               warmth = excluded.warmth,
               dominance = excluded.dominance,
               contract = excluded.contract,
               note = excluded.note,
               interactions = excluded.interactions,
               last_interact_ts = excluded.last_interact_ts,
               updated_ts = excluded.updated_ts",
            params![
                input.scope,
                &src_uid,
                &dst_uid,
                new_s,
                new_w,
                new_d,
                contract,
                &new_note,
                interactions,
                input.now_ts
            ],
        )?;
        Ok(true)
    }

    pub fn list_scope_relations(&self, scope: &str) -> Result<Vec<MemoryRelationRecord>, StoreError> {
        let conn = lock_unpoisoned(&self.conn);
        let mut stmt = conn.prepare(
            "SELECT scope, src_uid, dst_uid, strength, warmth, dominance, contract, note, interactions, last_interact_ts, updated_ts
             FROM memory_relations
             WHERE scope = ?1
             ORDER BY updated_ts DESC",
        )?;
        let rows = stmt.query_map(params![scope], map_relation)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// 按当前发言人动态组装 Layer 3 微型关系图谱（自身与 Bot 的关系 + 1～2 跳最热邻近群友关系，上限 3 行，零缓存击穿）。
    pub fn build_speaker_relation_context(
        &self,
        scope: &str,
        speaker_uid: &str,
        focus_peer_uids: &[String],
        now_ts: i64,
    ) -> Result<Option<String>, StoreError> {
        let uid = speaker_uid.trim();
        if uid.is_empty() {
            return Ok(None);
        }
        let all_edges = self.list_scope_relations(scope)?;
        if all_edges.is_empty() {
            return Ok(None);
        }
        let name_map = self.load_scope_display_names(scope);
        let focus_set: HashSet<&str> = focus_peer_uids
            .iter()
            .map(String::as_str)
            .filter(|u| !u.is_empty() && *u != uid && *u != BOT_RELATION_NODE)
            .collect();

        let mut lines: Vec<String> = Vec::with_capacity(4);
        let mut one_hop: Vec<(&MemoryRelationRecord, &str, f64, bool)> = Vec::new();

        for edge in &all_edges {
            let Some(other) = edge.other_node(uid) else {
                continue;
            };
            let eff_s = edge.effective_strength(now_ts);
            if other == BOT_RELATION_NODE {
                let eff_w = edge.effective_warmth(now_ts);
                let bot_dom = edge.dominance_from(BOT_RELATION_NODE, now_ts);
                let note_tail = format_note_tail(&edge.note);
                lines.push(format!(
                    "- 与你：{}（{} · {}）{}",
                    strength_tier_label(eff_s),
                    vibe_label(eff_w, bot_dom, true),
                    edge.contract,
                    note_tail
                ));
            } else {
                one_hop.push((edge, other, eff_s, focus_set.contains(other)));
            }
        }

        one_hop.sort_by(|a, b| {
            b.3.cmp(&a.3)
                .then_with(|| b.2.partial_cmp(&a.2).unwrap_or(std::cmp::Ordering::Equal))
        });
        let mut one_hop_neighbors: HashSet<&str> = HashSet::new();
        for (edge, other, eff_s, _) in one_hop.iter().take(2) {
            one_hop_neighbors.insert(*other);
            let other_name = resolve_node_label(other, &name_map);
            let eff_w = edge.effective_warmth(now_ts);
            let spk_dom = edge.dominance_from(uid, now_ts);
            let note_tail = format_note_tail(&edge.note);
            lines.push(format!(
                "- 与{other_name}：{}（{} · {}）{}",
                strength_tier_label(*eff_s),
                vibe_label(eff_w, spk_dom, false),
                edge.contract,
                note_tail
            ));
        }

        // 若本轮指向某位群友但尚无直连边，则尝试补 1 条 2 跳共同熟人桥接边
        if lines.len() < 3 && !focus_set.is_empty() && !one_hop_neighbors.is_empty() {
            let mut best_bridge: Option<(&str, &str, f64, &str)> = None;
            for edge in &all_edges {
                for &mid in &one_hop_neighbors {
                    let Some(target) = edge.other_node(mid) else {
                        continue;
                    };
                    if focus_set.contains(target) && !one_hop_neighbors.contains(target) {
                        let s = edge.effective_strength(now_ts);
                        if best_bridge.is_none_or(|b| s > b.2) {
                            best_bridge = Some((mid, target, s, edge.note.as_str()));
                        }
                    }
                }
            }
            if let Some((mid, target, s, note)) = best_bridge {
                let mid_name = resolve_node_label(mid, &name_map);
                let target_name = resolve_node_label(target, &name_map);
                let note_tail = format_note_tail(note);
                lines.push(format!(
                    "- 经由{mid_name}关联{target_name}（{}）{}",
                    strength_tier_label(s),
                    note_tail
                ));
            }
        }

        if lines.is_empty() {
            return Ok(None);
        }
        Ok(Some(format!(
            "【当前发言人近期关系温度（随互动与时间自然演变，仅作拿捏亲疏语气的参考，切勿念出档位词或提及图谱）】\n{}",
            lines.join("\n")
        )))
    }

    /// 供后台记忆蒸馏参考的已有关系边清单（仅列出本批活跃说话人相关边，帮助平滑演化而非重复建边）。
    pub fn format_existing_relations_for_distill(
        &self,
        scope: &str,
        active_uids: &[String],
        now_ts: i64,
    ) -> Option<String> {
        let edges = self.list_scope_relations(scope).ok()?;
        if edges.is_empty() {
            return None;
        }
        let active_set: HashSet<&str> = active_uids.iter().map(String::as_str).collect();
        let mut relevant: Vec<&MemoryRelationRecord> = edges
            .iter()
            .filter(|e| {
                active_set.is_empty()
                    || active_set.contains(e.src_uid.as_str())
                    || active_set.contains(e.dst_uid.as_str())
            })
            .collect();
        if relevant.is_empty() {
            return None;
        }
        relevant.sort_by(|a, b| {
            b.effective_strength(now_ts)
                .partial_cmp(&a.effective_strength(now_ts))
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        let lines: Vec<String> = relevant
            .into_iter()
            .take(16)
            .map(|e| {
                let eff_s = e.effective_strength(now_ts);
                let eff_w = e.effective_warmth(now_ts);
                format!(
                    "- {} <-> {} | 档位:{}({:.2}) 温度:{:.2} 契约:{} 备注:{}",
                    e.src_uid,
                    e.dst_uid,
                    strength_tier_label(eff_s),
                    eff_s,
                    eff_w,
                    e.contract,
                    e.note
                )
            })
            .collect();
        Some(format!("【已有动态关系边参考（按当前活跃度降温后展示）】\n{}", lines.join("\n")))
    }

    pub(super) fn load_scope_display_names(&self, scope: &str) -> HashMap<String, String> {
        let mut map = HashMap::new();
        if let Ok(profiles) = self.list_memory_profiles(scope) {
            for p in profiles {
                let primary_alias = p
                    .aliases
                    .split(['、', ',', '，', '/', ' '])
                    .map(str::trim)
                    .find(|s| !s.is_empty());
                let label = match primary_alias {
                    Some(a) if a != p.display_name => format!("{}({})", p.display_name, a),
                    _ => p.display_name,
                };
                map.insert(p.user_id, label);
            }
        }
        map
    }
}

fn resolve_node_label(uid: &str, name_map: &HashMap<String, String>) -> String {
    name_map
        .get(uid)
        .cloned()
        .unwrap_or_else(|| format!("QQ:{uid}"))
}

fn format_note_tail(note: &str) -> String {
    let t = note.trim();
    if t.is_empty() {
        String::new()
    } else {
        format!("：{t}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn cooling_curve_and_anti_spam_clamping_behave_smoothly() {
        let tmp = TempDir::new().unwrap();
        let store = Store::open(tmp.path(), 8).unwrap();
        let t0 = 1_774_000_000i64;

        // 首次写入即使目标给 1.0 也要被首轮上限 0.52 拦住（防一次聊天直接拉满铁杆）
        store
            .upsert_distilled_relation(RelationUpsertInput {
                scope: "group_1",
                node_a: BOT_RELATION_NODE,
                node_b: "1001",
                target_strength: 1.0,
                target_warmth: 0.95,
                target_dominance: 0.0,
                contract: "共同分享",
                note: "头号熟人",
                now_ts: t0,
            })
            .unwrap();
        let r1 = &store.list_scope_relations("group_1").unwrap()[0];
        assert!(r1.strength <= 0.52 + 1e-6 && r1.warmth <= 0.55 + 1e-6);

        // 连续高频刷一次也不能一步登天（单批最多 +0.12）
        store
            .upsert_distilled_relation(RelationUpsertInput {
                scope: "group_1",
                node_a: "1001",
                node_b: BOT_RELATION_NODE,
                target_strength: 1.0,
                target_warmth: 1.0,
                target_dominance: 0.0,
                contract: "共同分享",
                note: "持续热聊",
                now_ts: t0 + 60,
            })
            .unwrap();
        let r2 = &store.list_scope_relations("group_1").unwrap()[0];
        assert!(r2.strength - r1.strength <= 0.12 + 1e-6);
        assert_eq!(r2.interactions, 2);

        // 42 天不聊（2 个半衰期）后，活跃强度明显降温但保持熟悉底线不归零
        let cooled = r2.effective_strength(t0 + 42 * 86_400);
        assert!(cooled < r2.strength * 0.65 && cooled >= 0.20, "cooled={cooled}");
    }

    #[test]
    fn ego_graph_renders_bot_edge_one_hop_and_two_hop_without_floats() {
        let tmp = TempDir::new().unwrap();
        let store = Store::open(tmp.path(), 8).unwrap();
        let t0 = 1_774_000_000i64;
        store.upsert_memory_profile("group_1", "1001", "阿明", "明明", "群友", t0).unwrap();
        store.upsert_memory_profile("group_1", "1002", "老林", "林哥", "群主", t0).unwrap();
        store.upsert_memory_profile("group_1", "1003", "小周", "周哥", "群友", t0).unwrap();

        for (a, b, s, w, c, note) in [
            (BOT_RELATION_NODE, "1001", 0.50, 0.35, "平等匹配", "爱嘴硬互怼但开得起玩笑"),
            ("1001", "1002", 0.52, 0.40, "市场定价", "老林常被阿明催着请喝奶茶"),
            ("1002", "1003", 0.50, 0.45, "共同分享", "周末经常一起组队打联机游戏"),
        ] {
            store
                .upsert_distilled_relation(RelationUpsertInput {
                    scope: "group_1",
                    node_a: a,
                    node_b: b,
                    target_strength: s,
                    target_warmth: w,
                    target_dominance: 0.0,
                    contract: c,
                    note,
                    now_ts: t0,
                })
                .unwrap();
        }

        let block = store
            .build_speaker_relation_context("group_1", "1001", &["1003".to_string()], t0 + 10)
            .unwrap()
            .expect("should build ego graph");
        assert!(block.contains("与你：") && block.contains("轻松互怼"));
        assert!(block.contains("老林(林哥)") && block.contains("市场定价"));
        assert!(block.contains("经由老林(林哥)关联小周(周哥)"));
        assert!(!block.contains("0.50") && !block.contains("0.35"), "绝不能把生硬浮点分数泄露给主脑: {block}");
    }
}
