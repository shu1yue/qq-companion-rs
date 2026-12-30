mod episodes;
mod history;
mod image_gen;
mod ledger;
mod memory;
mod memory_match;
mod memory_tx;
mod quota;
mod relations;
mod sleep;
mod social_stats;
mod video;

pub use episodes::MemoryEpisodeRecord;
pub use history::{
    BotSelfMessage, ContextWindowState, PersistedGroupMessage, PersistedPrivateTurn,
};
pub use image_gen::{ImageGenReserveGuard, ImageGenReserveOutcome};
pub use ledger::{EventRegistration, ExistingLedgerRecord};
pub use memory::{
    MemoryDistillState, MemoryNoteRecord, MemoryProfileRecord, RecalledMemorySplit,
};
pub use memory_match::{
    format_existing_profiles_for_distill, format_existing_profiles_for_distill_with_speakers,
    truncate_profile_summary,
};
pub use memory_tx::{
    DeepRedistillCommitPlan, DeepRedistillCommitSummary, DistillCommitPlan, DistillCommitSummary,
    MemoryNoteWrite, MemoryProfileWrite, MemoryRelationWrite,
};
pub use quota::{
    MetricsSnapshot, ReserveOutcome, ReserveRequest, ReservedQuotaGuard, ScopeUsageSnapshot,
    TtsReserveGuard,
};
pub use relations::{
    normalize_relation_node, MemoryRelationRecord, RelationUpsertInput, BOT_RELATION_NODE,
};
pub use sleep::{
    GroupSleepSnapshot, SleepPolicy, StaminaConsumeOutcome, DEEP_SLEEP_INDEFINITE_SECS,
    DEEP_SLEEP_INDEFINITE_THRESHOLD_SECS,
};
pub use video::CachedVideoNote;

use crate::util::{local_fixed_offset, lock_unpoisoned};
use chrono::{TimeZone, Timelike};
use rusqlite::{params, Connection, TransactionBehavior};
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use thiserror::Error;

const CURRENT_SCHEMA_VERSION: i64 = 6;

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("SQLite 数据库错误: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("创建数据目录失败: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Debug, Clone, Default)]
pub struct MaintenanceReport {
    pub pruned_ledger: usize,
    pub pruned_video_cache: usize,
    pub pruned_meme_cache: usize,
    pub pruned_cooldowns: usize,
    pub pruned_daily_counters: usize,
}

#[derive(Clone)]
pub struct Store {
    pub(super) conn: Arc<Mutex<Connection>>,
    social_turns: Arc<Mutex<HashMap<String, social_stats::GroupTurnTracker>>>,
    tz_offset_hours: i32,
}

impl Store {
    pub fn open(data_dir: &Path, tz_offset_hours: i32) -> Result<Self, StoreError> {
        std::fs::create_dir_all(data_dir)?;
        let db_path = data_dir.join("bridge_state.db");
        let conn = Connection::open(db_path)?;
        Self::init_conn(conn, tz_offset_hours)
    }

    fn init_conn(conn: Connection, tz_offset_hours: i32) -> Result<Self, StoreError> {
        // 关键：先设 busy_timeout 再切 WAL，防止与每日备份或重叠重启撞锁瞬间 SQLITE_BUSY 崩退
        conn.execute_batch(
            "
            PRAGMA busy_timeout = 5000;
            PRAGMA journal_mode = WAL;
            PRAGMA synchronous = NORMAL;
            PRAGMA journal_size_limit = 8388608;
            ",
        )?;
        create_base_tables(&conn)?;
        run_schema_migrations(&conn)?;

        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            social_turns: Arc::new(Mutex::new(HashMap::new())),
            tz_offset_hours,
        })
    }

    pub fn day_key(&self, now_ts: i64) -> String {
        let offset = local_fixed_offset(self.tz_offset_hours);
        match offset.timestamp_opt(now_ts, 0).single() {
            Some(dt) => dt.format("%Y-%m-%d").to_string(),
            None => "1970-01-01".to_string(),
        }
    }

    /// 昼夜均衡配速软上限：防止白天提前刷爆全天随机插嘴软顶导致晚间 19:00~24:00 黄金档完全哑火。
    /// 仅对 `base_limit >= 10` 的生产日配额分段（早午 45%、下午 75%、晚间 19:00 起全额 100% 放开），
    /// 且仅约束 `GroupRandom` 随缘插嘴，绝不影响 `@Bot` / 叫名 / 追问 / 私聊。
    pub fn effective_group_random_soft_stop_calls(&self, base_limit: u64, now_ts: i64) -> u64 {
        if base_limit < 10 {
            return base_limit;
        }
        let offset = local_fixed_offset(self.tz_offset_hours);
        let hour = offset
            .timestamp_opt(now_ts, 0)
            .single()
            .map(|dt| dt.hour())
            .unwrap_or(19);
        if hour < 14 {
            ((base_limit * 45) / 100).max(1)
        } else if hour < 19 {
            ((base_limit * 75) / 100).max(1)
        } else {
            base_limit
        }
    }

    /// 定期清理纯流水与短期外网缓存，绝不删除永久长期记忆（memory_profiles/memory_notes）、情景胶囊与休眠状态。
    pub fn run_maintenance(&self, now_ts: i64) -> Result<MaintenanceReport, StoreError> {
        let ledger_cutoff = now_ts.saturating_sub(14 * 86_400);
        let video_cutoff = now_ts.saturating_sub(14 * 86_400);
        let meme_cutoff = now_ts.saturating_sub(35 * 86_400);
        let cooldown_cutoff = now_ts.saturating_sub(2 * 86_400);
        let old_day_cutoff = self.day_key(now_ts.saturating_sub(90 * 86_400));

        let mut conn = lock_unpoisoned(&self.conn);
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let pruned_ledger = tx.execute(
            "DELETE FROM message_ledger WHERE updated_ts < ?1",
            params![ledger_cutoff],
        )?;
        let pruned_video_cache = tx.execute(
            "DELETE FROM video_cache WHERE updated_ts < ?1",
            params![video_cutoff],
        )?;
        let pruned_meme_cache = tx.execute(
            "DELETE FROM meme_cache WHERE updated_ts < ?1",
            params![meme_cutoff],
        )?;
        let pruned_cooldowns = tx.execute(
            "DELETE FROM cooldowns WHERE last_ts < ?1",
            params![cooldown_cutoff],
        )?;
        let pruned_daily_counters = tx.execute(
            "DELETE FROM daily_counters WHERE day_key < ?1",
            params![old_day_cutoff],
        )?;
        let _ = tx.execute(
            "DELETE FROM social_activity_daily WHERE day_key < ?1",
            params![old_day_cutoff],
        );
        let _ = tx.execute(
            "DELETE FROM social_pair_daily WHERE day_key < ?1",
            params![old_day_cutoff],
        );
        tx.commit()?;

        let _ = conn.execute_batch("PRAGMA wal_checkpoint(PASSIVE);");
        Ok(MaintenanceReport {
            pruned_ledger,
            pruned_video_cache,
            pruned_meme_cache,
            pruned_cooldowns,
            pruned_daily_counters,
        })
    }

    /// 优雅停机前执行 WAL 截断落盘，防止 `-wal` 文件长期停留在高水位。
    pub fn checkpoint_wal_truncate(&self) {
        let conn = lock_unpoisoned(&self.conn);
        let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
    }
}

fn create_base_tables(conn: &Connection) -> Result<(), rusqlite::Error> {
    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS message_ledger (
            dedup_key TEXT PRIMARY KEY,
            platform_message_id TEXT NOT NULL,
            raw_event_hash TEXT NOT NULL,
            scene TEXT NOT NULL,
            target_id TEXT NOT NULL,
            sender_id TEXT NOT NULL,
            first_seen_ts INTEGER NOT NULL,
            state TEXT NOT NULL,
            filter_reason TEXT,
            sampled INTEGER NOT NULL DEFAULT 0,
            sample_roll REAL,
            sample_hit INTEGER NOT NULL DEFAULT 0,
            model_called INTEGER NOT NULL DEFAULT 0,
            qq_replied INTEGER NOT NULL DEFAULT 0,
            cached_reply_json TEXT,
            error_code TEXT,
            updated_ts INTEGER NOT NULL
        );

        CREATE INDEX IF NOT EXISTS idx_ledger_hash ON message_ledger(raw_event_hash);

        CREATE TABLE IF NOT EXISTS daily_counters (
            day_key TEXT NOT NULL,
            counter_key TEXT NOT NULL,
            value INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY (day_key, counter_key)
        );

        CREATE TABLE IF NOT EXISTS cooldowns (
            cooldown_key TEXT PRIMARY KEY,
            last_ts INTEGER NOT NULL
        );

        CREATE TABLE IF NOT EXISTS private_turns (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            session_key TEXT NOT NULL,
            role TEXT NOT NULL,
            content TEXT NOT NULL,
            created_ts INTEGER NOT NULL
        );

        CREATE INDEX IF NOT EXISTS idx_priv_turns_session ON private_turns(session_key, id);

        CREATE TABLE IF NOT EXISTS group_recent_messages (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            group_id TEXT NOT NULL,
            message_id TEXT NOT NULL,
            sender_id TEXT NOT NULL,
            sender_name TEXT NOT NULL,
            timestamp INTEGER NOT NULL,
            content TEXT NOT NULL,
            is_bot_self INTEGER NOT NULL DEFAULT 0
        );

        CREATE INDEX IF NOT EXISTS idx_group_recent_gid_id ON group_recent_messages(group_id, id);

        CREATE TABLE IF NOT EXISTS memory_profiles (
            scope TEXT NOT NULL,
            user_id TEXT NOT NULL,
            display_name TEXT NOT NULL,
            aliases TEXT NOT NULL DEFAULT '',
            summary TEXT NOT NULL DEFAULT '',
            updated_ts INTEGER NOT NULL,
            PRIMARY KEY (scope, user_id)
        );

        CREATE TABLE IF NOT EXISTS memory_notes (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            scope TEXT NOT NULL,
            topic_key TEXT NOT NULL,
            content TEXT NOT NULL,
            keywords TEXT NOT NULL DEFAULT '',
            importance INTEGER NOT NULL DEFAULT 3,
            created_ts INTEGER NOT NULL,
            updated_ts INTEGER NOT NULL,
            UNIQUE(scope, topic_key)
        );

        CREATE INDEX IF NOT EXISTS idx_memory_notes_scope ON memory_notes(scope, importance DESC, updated_ts DESC);

        CREATE TABLE IF NOT EXISTS memory_distill_state (
            scope TEXT PRIMARY KEY,
            last_msg_id INTEGER NOT NULL DEFAULT 0,
            pending_count INTEGER NOT NULL DEFAULT 0,
            last_distill_ts INTEGER NOT NULL DEFAULT 0
        );

        CREATE TABLE IF NOT EXISTS meme_cache (
            term_norm TEXT PRIMARY KEY,
            term_raw TEXT NOT NULL,
            source TEXT NOT NULL,
            summary TEXT NOT NULL,
            updated_ts INTEGER NOT NULL
        );

        CREATE TABLE IF NOT EXISTS group_sleep_state (
            group_id TEXT PRIMARY KEY,
            stamina REAL NOT NULL,
            last_refill_ts INTEGER NOT NULL,
            light_sleep_until_ts INTEGER NOT NULL DEFAULT 0,
            deep_sleep_until_ts INTEGER NOT NULL DEFAULT 0,
            deep_sleep_by TEXT NOT NULL DEFAULT '',
            recent_chime_ts_json TEXT NOT NULL DEFAULT '[]',
            updated_ts INTEGER NOT NULL
        );

        CREATE TABLE IF NOT EXISTS video_cache (
            video_key TEXT PRIMARY KEY,
            title TEXT NOT NULL,
            summary TEXT NOT NULL,
            updated_ts INTEGER NOT NULL
        );
        ",
    )
}

fn run_schema_migrations(conn: &Connection) -> Result<(), rusqlite::Error> {
    let version: i64 = conn.query_row("PRAGMA user_version;", [], |r| r.get(0))?;
    if version < 2 {
        conn.execute_batch(
            "
            CREATE INDEX IF NOT EXISTS idx_ledger_updated_ts ON message_ledger(updated_ts);
            CREATE INDEX IF NOT EXISTS idx_meme_cache_updated_ts ON meme_cache(updated_ts);
            CREATE INDEX IF NOT EXISTS idx_video_cache_updated_ts ON video_cache(updated_ts);
            CREATE INDEX IF NOT EXISTS idx_memory_profiles_scope_updated ON memory_profiles(scope, updated_ts DESC);
            CREATE INDEX IF NOT EXISTS idx_group_recent_gid_bot_id ON group_recent_messages(group_id, is_bot_self, id);

            CREATE TABLE IF NOT EXISTS group_context_state (
                scope TEXT PRIMARY KEY,
                window_start_id INTEGER NOT NULL DEFAULT 0,
                episode_cursor_id INTEGER NOT NULL DEFAULT 0,
                bot_self_cursor_id INTEGER NOT NULL DEFAULT 0,
                updated_ts INTEGER NOT NULL DEFAULT 0
            );

            CREATE TABLE IF NOT EXISTS bot_self_messages (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                group_id TEXT NOT NULL,
                message_id TEXT NOT NULL,
                timestamp INTEGER NOT NULL,
                content TEXT NOT NULL,
                recent_msg_id INTEGER NOT NULL DEFAULT 0
            );

            CREATE INDEX IF NOT EXISTS idx_bot_self_gid_id ON bot_self_messages(group_id, id);

            CREATE TABLE IF NOT EXISTS memory_episodes (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                scope TEXT NOT NULL,
                start_ts INTEGER NOT NULL,
                end_ts INTEGER NOT NULL,
                source_end_msg_id INTEGER NOT NULL DEFAULT 0,
                summary TEXT NOT NULL,
                keywords TEXT NOT NULL DEFAULT '',
                created_ts INTEGER NOT NULL
            );

            CREATE INDEX IF NOT EXISTS idx_memory_episodes_scope_id ON memory_episodes(scope, id);
            CREATE INDEX IF NOT EXISTS idx_memory_episodes_scope_end_ts ON memory_episodes(scope, end_ts);
            ",
        )?;
        conn.execute_batch("PRAGMA user_version = 2;")?;
    }
    if version < 3 {
        let has_recent_col: bool = conn
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('bot_self_messages') WHERE name = 'recent_msg_id'",
                [],
                |r| r.get::<_, i64>(0),
            )
            .unwrap_or(0)
            > 0;
        if !has_recent_col {
            conn.execute_batch(
                "ALTER TABLE bot_self_messages ADD COLUMN recent_msg_id INTEGER NOT NULL DEFAULT 0;",
            )?;
        }
        conn.execute_batch(
            "
            CREATE INDEX IF NOT EXISTS idx_bot_self_gid_recent_id ON bot_self_messages(group_id, recent_msg_id);
            INSERT INTO bot_self_messages (group_id, message_id, timestamp, content, recent_msg_id)
            SELECT g.group_id, g.message_id, g.timestamp, substr(trim(g.content), 1, 220), g.id
            FROM group_recent_messages g
            WHERE g.is_bot_self = 1
              AND trim(g.content) != ''
              AND NOT EXISTS (
                  SELECT 1 FROM bot_self_messages b
                  WHERE b.group_id = g.group_id
                    AND (b.recent_msg_id = g.id OR (b.recent_msg_id = 0 AND b.message_id != '' AND b.message_id = g.message_id))
              )
            ORDER BY g.id ASC;
            ",
        )?;
        conn.execute_batch("PRAGMA user_version = 3;")?;
    }
    if version < 4 {
        // v4 幂等修复：为任何残留 recent_msg_id=0 的 v4.6.0 旧行补全 recent_msg_id，
        // 并按真实时间/消息序重排 bot_self_messages（每群保最新 100 条），彻底消除混合升级 id 倒置。
        conn.execute_batch(
            "
            BEGIN IMMEDIATE;
            UPDATE bot_self_messages
            SET recent_msg_id = COALESCE(
                (SELECT g.id FROM group_recent_messages g
                 WHERE g.group_id = bot_self_messages.group_id
                   AND g.is_bot_self = 1
                   AND bot_self_messages.message_id != ''
                   AND g.message_id = bot_self_messages.message_id
                 ORDER BY g.id DESC LIMIT 1),
                recent_msg_id
            )
            WHERE recent_msg_id <= 0;

            CREATE TEMP TABLE bot_self_rebuilt AS
            SELECT group_id, message_id, timestamp, content, recent_msg_id
            FROM (
                SELECT group_id, message_id, timestamp, content, recent_msg_id,
                       ROW_NUMBER() OVER (
                           PARTITION BY group_id
                           ORDER BY timestamp DESC, recent_msg_id DESC, id DESC
                       ) AS rn
                FROM bot_self_messages
            )
            WHERE rn <= 100
            ORDER BY group_id ASC, timestamp ASC, recent_msg_id ASC;

            DELETE FROM bot_self_messages;
            INSERT INTO bot_self_messages (group_id, message_id, timestamp, content, recent_msg_id)
            SELECT group_id, message_id, timestamp, content, recent_msg_id FROM bot_self_rebuilt;
            DROP TABLE bot_self_rebuilt;
            COMMIT;
            ",
        )?;
        conn.execute_batch("PRAGMA user_version = 4;")?;
    }
    migrate_v5_and_v6(conn, version)
}

fn migrate_v5_and_v6(conn: &Connection, version: i64) -> Result<(), rusqlite::Error> {
    if version < 5 {
        conn.execute_batch(
            "
            CREATE TABLE IF NOT EXISTS memory_relations (
                scope TEXT NOT NULL,
                src_uid TEXT NOT NULL,
                dst_uid TEXT NOT NULL,
                strength REAL NOT NULL DEFAULT 0.35,
                warmth REAL NOT NULL DEFAULT 0.20,
                dominance REAL NOT NULL DEFAULT 0.0,
                contract TEXT NOT NULL DEFAULT '平等匹配',
                note TEXT NOT NULL DEFAULT '',
                interactions INTEGER NOT NULL DEFAULT 1,
                last_interact_ts INTEGER NOT NULL,
                updated_ts INTEGER NOT NULL,
                PRIMARY KEY (scope, src_uid, dst_uid)
            );
            CREATE INDEX IF NOT EXISTS idx_memory_relations_scope_src ON memory_relations(scope, src_uid);
            CREATE INDEX IF NOT EXISTS idx_memory_relations_scope_dst ON memory_relations(scope, dst_uid);
            ",
        )?;
        conn.execute_batch("PRAGMA user_version = 5;")?;
    }
    if version < 6 {
        conn.execute_batch(
            "
            CREATE TABLE IF NOT EXISTS social_activity_daily (
                group_id TEXT NOT NULL,
                day_key TEXT NOT NULL,
                user_id TEXT NOT NULL,
                msg_count INTEGER NOT NULL DEFAULT 0,
                turn_count INTEGER NOT NULL DEFAULT 0,
                mention_bot_count INTEGER NOT NULL DEFAULT 0,
                PRIMARY KEY (group_id, day_key, user_id)
            );
            CREATE TABLE IF NOT EXISTS social_pair_daily (
                group_id TEXT NOT NULL,
                day_key TEXT NOT NULL,
                uid_a TEXT NOT NULL,
                uid_b TEXT NOT NULL,
                adjacent_count INTEGER NOT NULL DEFAULT 0,
                pingpong_count INTEGER NOT NULL DEFAULT 0,
                PRIMARY KEY (group_id, day_key, uid_a, uid_b)
            );
            CREATE INDEX IF NOT EXISTS idx_social_activity_gid_day ON social_activity_daily(group_id, day_key);
            CREATE INDEX IF NOT EXISTS idx_social_pair_gid_day ON social_pair_daily(group_id, day_key);
            ",
        )?;
        conn.execute_batch(&format!("PRAGMA user_version = {CURRENT_SCHEMA_VERSION};"))?;
    }
    Ok(())
}
