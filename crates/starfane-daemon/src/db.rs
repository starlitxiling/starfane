//! Embedded single-file SQLite (WAL mode) persistence engine for `starfane-daemon`.
//!
//! Replaces scattered JSON / JSONL state files (`state.json`, `usage_daily.json`,
//! `audit.jsonl`, `events/*.jsonl`, `tmux-backups/**/*.json`) with incremental row-level
//! transactions in `<state_dir>/starfane.db`, while keeping external blob directories
//! (`inputs/`, `remote-cache/`, `spool/`) on the filesystem.

use crate::core::state::{
    FeishuP2pFallbackBinding, FeishuUnreadInboxItem, NotifierThreadEntry, PersistentStateSnapshot,
    State,
};
use crate::core::usage::{UsageLedgerData, UsageSourceEntry};
use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use serde::Serialize;
use starfane_proto::{AgentKind, NormalizedEvent, PipelineId, SessionId};
use starfane_tmux::{BackupSaveOutcome, SnapshotSummary, TmuxBackupSnapshot};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

pub const SCHEMA_VERSION: i64 = 1;
pub const DB_FILE_NAME: &str = "starfane.db";
pub const DB_LOCATOR_MARKER: &str = "#tmux_snapshots/";

const META_STATE_INIT: &str = "state_initialized";
const META_STATE_FEISHU_MUTED_UNTIL: &str = "state.feishu_muted_until";
const META_STATE_GLOBAL_MUTE_UNTIL: &str = "state.global_mute_until_ms";
const META_STATE_P2P_FALLBACK: &str = "state.feishu_p2p_fallback";
const META_USAGE_INIT: &str = "usage_initialized";
const META_USAGE_TZ_OFFSET: &str = "usage.tz_offset";

const AUDIT_MAX_ROWS: i64 = 50_000;
const DAY_MS: u64 = 86_400_000;
const EVENTS_RETENTION_DAYS: u64 = 14;
const AUDIT_RETENTION_DAYS: u64 = 90;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DbMaintenanceReport {
    pub pruned_events: usize,
    pub pruned_audit_logs: usize,
    pub wal_checkpoint_busy: bool,
}

#[derive(Debug, Clone, Default)]
struct StateSyncCache {
    initialized: bool,
    scalars_hash: Option<u64>,
    sessions: HashMap<String, u64>,
    pipelines: HashMap<String, u64>,
    handoffs: HashMap<String, u64>,
    inbox: HashMap<String, u64>,
    artifacts: HashMap<String, u64>,
    reviews: HashMap<String, u64>,
    binds: HashMap<String, u64>,
    worktrees: HashMap<String, u64>,
    channel_mutes: HashMap<String, u64>,
    feishu_msgs: HashMap<String, u64>,
    feishu_session_msgs: HashMap<String, u64>,
    feishu_session_threads: HashMap<String, u64>,
    notifier_threads: HashMap<String, u64>,
    host_display_names: HashMap<String, u64>,
    managed_syncs: HashMap<String, u64>,
    unconfirmed_hash: Option<u64>,
    feishu_unread_inbox_hash: Option<u64>,
}

/// Embedded single-file SQLite WAL database with cached row hashes for incremental writes.
#[derive(Debug)]
pub struct SqliteDb {
    conn: Mutex<Connection>,
    db_path: PathBuf,
    sync_cache: Mutex<StateSyncCache>,
}

struct Fnv1a64(u64);

impl Fnv1a64 {
    const OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0100_0000_01b3;

    fn new() -> Self {
        Self(Self::OFFSET)
    }

    fn write_bytes(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 ^= u64::from(b);
            self.0 = self.0.wrapping_mul(Self::PRIME);
        }
    }

    fn finish_u64(self) -> u64 {
        self.0
    }
}

impl Hasher for Fnv1a64 {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        self.write_bytes(bytes);
    }
}

fn hash_str(s: &str) -> u64 {
    let mut h = Fnv1a64::new();
    h.write_bytes(s.as_bytes());
    h.finish_u64()
}

fn hash_str_with_seq(s: &str, seq: i64) -> u64 {
    let mut h = Fnv1a64::new();
    h.write_bytes(&seq.to_le_bytes());
    h.write_bytes(&[0]);
    h.write_bytes(s.as_bytes());
    h.finish_u64()
}

fn hash_list<T: Hash>(items: &[T]) -> u64 {
    let mut h = Fnv1a64::new();
    items.len().hash(&mut h);
    for item in items {
        item.hash(&mut h);
    }
    h.finish_u64()
}

fn hash_json_list<T: Serialize>(items: &[T]) -> io::Result<(Vec<String>, u64)> {
    let mut encoded = Vec::with_capacity(items.len());
    let mut h = Fnv1a64::new();
    items.len().hash(&mut h);
    for item in items {
        let s = serde_json::to_string(item)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        h.write_bytes(&[0xff]);
        h.write_bytes(s.as_bytes());
        encoded.push(s);
    }
    Ok((encoded, h.finish_u64()))
}

fn io_err(ctx: &str, err: impl std::fmt::Display) -> io::Error {
    io::Error::other(format!("{ctx}: {err}"))
}

fn map_sql_err(ctx: &str) -> impl FnOnce(rusqlite::Error) -> io::Error + '_ {
    move |e| io_err(ctx, e)
}

fn u64_to_i64(v: u64) -> i64 {
    i64::try_from(v).unwrap_or(i64::MAX)
}

fn i64_to_u64(v: i64) -> u64 {
    u64::try_from(v).unwrap_or(0)
}

fn usize_to_i64(v: usize) -> i64 {
    i64::try_from(v).unwrap_or(i64::MAX)
}

fn i64_to_usize(v: i64) -> usize {
    usize::try_from(v).unwrap_or(0)
}

fn enum_tag<T: Serialize>(v: &T) -> String {
    match serde_json::to_value(v) {
        Ok(serde_json::Value::String(s)) => s,
        Ok(other) => other.to_string(),
        Err(_) => String::new(),
    }
}

fn to_json<T: Serialize>(v: &T) -> io::Result<String> {
    serde_json::to_string(v).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

fn from_json<T: serde::de::DeserializeOwned>(s: &str, ctx: &str) -> io::Result<T> {
    serde_json::from_str(s)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("{ctx}: {e}")))
}

fn set_private_mode(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if path.exists() {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
        }
    }
    let _ = path;
    Ok(())
}

/// Build the canonical locator string stored in `BackupSaveOutcome` / `SnapshotSummary` paths.
pub fn format_db_snapshot_locator(db_path: &Path, host_id: &str, file_name: &str) -> PathBuf {
    PathBuf::from(format!(
        "{}{DB_LOCATOR_MARKER}{host_id}/{file_name}",
        db_path.display()
    ))
}

/// Parse `<db_path>#tmux_snapshots/<host_id>/<file_name>` if valid and free of traversal.
pub fn parse_db_snapshot_locator(raw: &str) -> Option<(String, String)> {
    let (_, rest) = raw.split_once(DB_LOCATOR_MARKER)?;
    let (host_id, file_name) = rest.split_once('/')?;
    let host_id = host_id.trim();
    let file_name = file_name.trim();
    if host_id.is_empty()
        || file_name.is_empty()
        || host_id.contains("..")
        || file_name.contains("..")
        || file_name.contains('/')
        || file_name.contains('\\')
    {
        return None;
    }
    Some((host_id.to_string(), file_name.to_string()))
}

const SCHEMA_V1_DDL: &str = r#"
CREATE TABLE IF NOT EXISTS meta (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS sessions (
    session_id TEXT PRIMARY KEY,
    host_id TEXT NOT NULL,
    agent TEXT NOT NULL,
    state TEXT NOT NULL,
    label TEXT,
    cwd TEXT,
    pane_id TEXT,
    resume_id TEXT,
    model TEXT,
    state_since_ms INTEGER NOT NULL,
    last_event_ms INTEGER NOT NULL,
    data_json TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_sessions_host_state ON sessions (host_id, state);
CREATE INDEX IF NOT EXISTS idx_sessions_last_event ON sessions (last_event_ms);

CREATE TABLE IF NOT EXISTS pipelines (
    pipeline_id TEXT PRIMARY KEY,
    status TEXT NOT NULL,
    updated_ms INTEGER NOT NULL,
    data_json TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS handoffs (
    handoff_id TEXT PRIMARY KEY,
    data_json TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS inbox_entries (
    session_id TEXT PRIMARY KEY,
    data_json TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS artifacts (
    artifact_id TEXT PRIMARY KEY,
    data_json TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS reviews (
    review_id TEXT PRIMARY KEY,
    data_json TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS binds (
    bind_token TEXT PRIMARY KEY,
    created_ms INTEGER NOT NULL,
    data_json TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS worktrees (
    pipeline_id TEXT PRIMARY KEY,
    data_json TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS channel_mutes (
    channel_id TEXT PRIMARY KEY,
    muted_until_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS feishu_msgs (
    message_id TEXT PRIMARY KEY,
    pipeline_id TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS feishu_session_msgs (
    message_id TEXT PRIMARY KEY,
    seq INTEGER NOT NULL,
    data_json TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS feishu_session_threads (
    session_id TEXT PRIMARY KEY,
    seq INTEGER NOT NULL,
    root_message_id TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS notifier_threads (
    map_key TEXT PRIMARY KEY,
    seq INTEGER NOT NULL,
    notifier_id TEXT NOT NULL,
    thread_key TEXT NOT NULL,
    chat_id TEXT NOT NULL,
    root_message_id TEXT NOT NULL,
    active_session_id TEXT NOT NULL,
    pane_id TEXT,
    tmux_target TEXT,
    resume_id TEXT,
    updated_ms INTEGER NOT NULL,
    data_json TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_notifier_threads_resume ON notifier_threads (notifier_id, resume_id);
CREATE INDEX IF NOT EXISTS idx_notifier_threads_target ON notifier_threads (notifier_id, tmux_target);

CREATE TABLE IF NOT EXISTS unconfirmed_attention (
    idx INTEGER PRIMARY KEY,
    data_json TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS feishu_unread_inbox (
    session_id TEXT NOT NULL,
    state_since_ms INTEGER NOT NULL,
    message_id TEXT NOT NULL,
    title TEXT,
    sent_ms INTEGER NOT NULL,
    escalated_ms INTEGER NOT NULL,
    PRIMARY KEY (session_id, state_since_ms, message_id)
);

CREATE TABLE IF NOT EXISTS host_display_names (
    host_id TEXT PRIMARY KEY,
    display_name TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS managed_syncs (
    sync_name TEXT PRIMARY KEY,
    data_json TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS usage_sources (
    source_key TEXT PRIMARY KEY,
    agent TEXT NOT NULL,
    session_id TEXT NOT NULL,
    label TEXT,
    model TEXT,
    file_len INTEGER NOT NULL,
    mtime_ns TEXT NOT NULL,
    last_active_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS usage_daily (
    source_key TEXT NOT NULL,
    ymd TEXT NOT NULL,
    input_tokens INTEGER NOT NULL,
    output_tokens INTEGER NOT NULL,
    cache_read_tokens INTEGER NOT NULL,
    PRIMARY KEY (source_key, ymd),
    FOREIGN KEY (source_key) REFERENCES usage_sources(source_key) ON DELETE CASCADE
);
CREATE INDEX IF NOT EXISTS idx_usage_daily_ymd ON usage_daily (ymd);

CREATE TABLE IF NOT EXISTS tmux_snapshots (
    host_id TEXT NOT NULL,
    file_name TEXT NOT NULL,
    created_ms INTEGER NOT NULL,
    session_count INTEGER NOT NULL,
    window_count INTEGER NOT NULL,
    pane_count INTEGER NOT NULL,
    zellij_session_count INTEGER NOT NULL,
    resumable_agent_count INTEGER NOT NULL,
    suspended_agent_count INTEGER NOT NULL,
    active_agent_count INTEGER NOT NULL,
    snapshot_json TEXT NOT NULL,
    PRIMARY KEY (host_id, file_name)
);
CREATE INDEX IF NOT EXISTS idx_tmux_snapshots_host_created ON tmux_snapshots (host_id, created_ms DESC);

CREATE TABLE IF NOT EXISTS audit_logs (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    ts_ms INTEGER NOT NULL,
    kind TEXT,
    session_id TEXT,
    entry_json TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_audit_logs_ts ON audit_logs (ts_ms DESC);

CREATE TABLE IF NOT EXISTS events (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    ts_ms INTEGER NOT NULL,
    ymd TEXT NOT NULL,
    session_id TEXT NOT NULL,
    agent TEXT NOT NULL,
    kind TEXT NOT NULL,
    event_json TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_events_ts ON events (ts_ms DESC);
CREATE INDEX IF NOT EXISTS idx_events_session_ts ON events (session_id, ts_ms DESC);
"#;

impl SqliteDb {
    /// Open or initialize `<db_path>` in WAL mode with v1 schema and restricted permissions (`0600`).
    pub fn open(db_path: impl Into<PathBuf>) -> io::Result<Self> {
        let db_path = db_path.into();
        if let Some(parent) = db_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut conn = Connection::open(&db_path).map_err(map_sql_err("open sqlite db"))?;
        set_private_mode(&db_path)?;

        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA foreign_keys = ON;
             PRAGMA temp_store = MEMORY;
             PRAGMA busy_timeout = 5000;
             PRAGMA cache_size = -8000;
             PRAGMA journal_size_limit = 8388608;",
        )
        .map_err(map_sql_err("configure sqlite pragmas"))?;

        let user_ver: i64 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .map_err(map_sql_err("read user_version"))?;
        if user_ver > SCHEMA_VERSION {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "unsupported sqlite schema version {user_ver} in {} (max supported {SCHEMA_VERSION})",
                    db_path.display()
                ),
            ));
        }
        if user_ver < SCHEMA_VERSION {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(map_sql_err("begin schema migration tx"))?;
            tx.execute_batch(SCHEMA_V1_DDL)
                .map_err(map_sql_err("apply schema v1"))?;
            tx.pragma_update(None, "user_version", SCHEMA_VERSION)
                .map_err(map_sql_err("set user_version"))?;
            tx.commit().map_err(map_sql_err("commit schema v1"))?;
        }

        Ok(Self {
            conn: Mutex::new(conn),
            db_path,
            sync_cache: Mutex::new(StateSyncCache::default()),
        })
    }

    pub fn db_path(&self) -> &Path {
        &self.db_path
    }

    pub fn meta_get(&self, key: &str) -> io::Result<Option<String>> {
        let conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        meta_get_conn(&conn, key)
    }

    pub fn meta_set(&self, key: &str, value: &str) -> io::Result<()> {
        let mut conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql_err("begin meta_set tx"))?;
        meta_set_tx(&tx, key, value)?;
        tx.commit().map_err(map_sql_err("commit meta_set tx"))
    }

    /// Incrementally persist all changed rows of `PersistentStateSnapshot` in a single WAL transaction.
    pub(crate) fn save_state_snapshot(&self, snap: &PersistentStateSnapshot) -> io::Result<()> {
        self.save_state_snapshot_with_marker(snap, "1")
    }

    pub(crate) fn save_state_snapshot_with_marker(
        &self,
        snap: &PersistentStateSnapshot,
        init_marker: &str,
    ) -> io::Result<()> {
        let mut conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let prev = self
            .sync_cache
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let force_all = !prev.initialized;
        let mut next = prev.clone();
        next.initialized = true;

        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql_err("begin state snapshot tx"))?;

        // 1. Scalar metadata keys.
        let p2p_json = snap.feishu_p2p_fallback.as_ref().map(to_json).transpose()?;
        let scalars_hash = {
            let mut h = Fnv1a64::new();
            snap.feishu_muted_until.hash(&mut h);
            snap.global_mute_until_ms.hash(&mut h);
            p2p_json.hash(&mut h);
            h.finish_u64()
        };
        if force_all || prev.scalars_hash != Some(scalars_hash) {
            if meta_get_tx(&tx, META_STATE_INIT)?.is_none() || init_marker != "1" {
                meta_set_tx(&tx, META_STATE_INIT, init_marker)?;
            }
            match snap.feishu_muted_until {
                Some(v) => meta_set_tx(&tx, META_STATE_FEISHU_MUTED_UNTIL, &v.to_string())?,
                None => meta_del_tx(&tx, META_STATE_FEISHU_MUTED_UNTIL)?,
            }
            match snap.global_mute_until_ms {
                Some(v) => meta_set_tx(&tx, META_STATE_GLOBAL_MUTE_UNTIL, &v.to_string())?,
                None => meta_del_tx(&tx, META_STATE_GLOBAL_MUTE_UNTIL)?,
            }
            match p2p_json.as_deref() {
                Some(v) => meta_set_tx(&tx, META_STATE_P2P_FALLBACK, v)?,
                None => meta_del_tx(&tx, META_STATE_P2P_FALLBACK)?,
            }
            next.scalars_hash = Some(scalars_hash);
        } else if meta_get_tx(&tx, META_STATE_INIT)?.is_none() {
            meta_set_tx(&tx, META_STATE_INIT, init_marker)?;
        }

        // 2. Keyed domain tables.
        {
            let mut rows = Vec::with_capacity(snap.sessions.len());
            for (sid, rec) in &snap.sessions {
                let json = to_json(rec)?;
                let h = hash_str(&json);
                rows.push((sid.as_str().to_string(), h, (rec, json)));
            }
            sync_keyed_rows(
                &tx,
                "DELETE FROM sessions WHERE session_id = ?1",
                &prev.sessions,
                &mut next.sessions,
                rows,
                force_all,
                "INSERT OR REPLACE INTO sessions (session_id, host_id, agent, state, label, cwd, pane_id, resume_id, model, state_since_ms, last_event_ms, data_json)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                |stmt, key, (rec, json)| {
                    let state_str = enum_tag(&rec.state);
                    stmt.execute(params![
                        key,
                        rec.effective_host_id(),
                        rec.agent.as_str(),
                        state_str,
                        rec.tmux_label.as_deref(),
                        rec.cwd.as_deref(),
                        rec.pane.as_ref().map(|p| p.as_str()),
                        rec.resume_id.as_deref(),
                        rec.model.as_deref(),
                        u64_to_i64(rec.state_since_ms),
                        u64_to_i64(rec.last_event_ms),
                        json,
                    ])
                },
            )?;
        }

        {
            let mut rows = Vec::with_capacity(snap.pipelines.len());
            for (pid, p) in &snap.pipelines {
                let json = to_json(p)?;
                let h = hash_str(&json);
                rows.push((pid.as_str().to_string(), h, (p, json)));
            }
            sync_keyed_rows(
                &tx,
                "DELETE FROM pipelines WHERE pipeline_id = ?1",
                &prev.pipelines,
                &mut next.pipelines,
                rows,
                force_all,
                "INSERT OR REPLACE INTO pipelines (pipeline_id, status, updated_ms, data_json) VALUES (?1, ?2, ?3, ?4)",
                |stmt, key, (p, json)| {
                    let st = enum_tag(&p.status);
                    stmt.execute(params![key, st, u64_to_i64(p.updated_ms), json])
                },
            )?;
        }

        sync_json_blob_table(
            &tx,
            "handoffs",
            "handoff_id",
            &prev.handoffs,
            &mut next.handoffs,
            snap.handoffs
                .iter()
                .map(|(k, v)| (k.as_str().to_string(), v)),
            force_all,
        )?;
        sync_json_blob_table(
            &tx,
            "inbox_entries",
            "session_id",
            &prev.inbox,
            &mut next.inbox,
            snap.inbox.iter().map(|(k, v)| (k.as_str().to_string(), v)),
            force_all,
        )?;
        sync_json_blob_table(
            &tx,
            "artifacts",
            "artifact_id",
            &prev.artifacts,
            &mut next.artifacts,
            snap.artifacts
                .iter()
                .map(|(k, v)| (k.as_str().to_string(), v)),
            force_all,
        )?;
        sync_json_blob_table(
            &tx,
            "reviews",
            "review_id",
            &prev.reviews,
            &mut next.reviews,
            snap.reviews
                .iter()
                .map(|(k, v)| (k.as_str().to_string(), v)),
            force_all,
        )?;

        {
            let mut rows = Vec::with_capacity(snap.binds.len());
            for (tok, b) in &snap.binds {
                let json = to_json(b)?;
                let h = hash_str(&json);
                rows.push((tok.as_str().to_string(), h, (b.created_ms, json)));
            }
            sync_keyed_rows(
                &tx,
                "DELETE FROM binds WHERE bind_token = ?1",
                &prev.binds,
                &mut next.binds,
                rows,
                force_all,
                "INSERT OR REPLACE INTO binds (bind_token, created_ms, data_json) VALUES (?1, ?2, ?3)",
                |stmt, key, (created_ms, json)| {
                    stmt.execute(params![key, u64_to_i64(created_ms), json])
                },
            )?;
        }

        sync_json_blob_table(
            &tx,
            "worktrees",
            "pipeline_id",
            &prev.worktrees,
            &mut next.worktrees,
            snap.worktrees
                .iter()
                .map(|(k, v)| (k.as_str().to_string(), v)),
            force_all,
        )?;

        {
            let mut rows = Vec::with_capacity(snap.channel_mutes.len());
            for (ch, &until_ms) in &snap.channel_mutes {
                rows.push((ch.clone(), until_ms, until_ms));
            }
            sync_keyed_rows(
                &tx,
                "DELETE FROM channel_mutes WHERE channel_id = ?1",
                &prev.channel_mutes,
                &mut next.channel_mutes,
                rows,
                force_all,
                "INSERT OR REPLACE INTO channel_mutes (channel_id, muted_until_ms) VALUES (?1, ?2)",
                |stmt, key, until_ms| stmt.execute(params![key, u64_to_i64(until_ms)]),
            )?;
        }

        {
            let mut rows = Vec::with_capacity(snap.feishu_msgs.len());
            for (mid, pid) in &snap.feishu_msgs {
                rows.push((
                    mid.clone(),
                    hash_str(pid.as_str()),
                    pid.as_str().to_string(),
                ));
            }
            sync_keyed_rows(
                &tx,
                "DELETE FROM feishu_msgs WHERE message_id = ?1",
                &prev.feishu_msgs,
                &mut next.feishu_msgs,
                rows,
                force_all,
                "INSERT OR REPLACE INTO feishu_msgs (message_id, pipeline_id) VALUES (?1, ?2)",
                |stmt, key, pid| stmt.execute(params![key, pid]),
            )?;
        }

        // Ordered maps (`*_order` sequence preserved via `seq INTEGER`).
        {
            let order_map = compute_order_map(
                snap.feishu_session_msg_order.iter().map(String::as_str),
                snap.feishu_session_msgs.keys().map(String::as_str),
            );
            let mut rows = Vec::with_capacity(snap.feishu_session_msgs.len());
            for (mid, target) in &snap.feishu_session_msgs {
                let seq = order_map[mid.as_str()];
                let json = to_json(target)?;
                let h = hash_str_with_seq(&json, seq);
                rows.push((mid.clone(), h, (seq, json)));
            }
            sync_keyed_rows(
                &tx,
                "DELETE FROM feishu_session_msgs WHERE message_id = ?1",
                &prev.feishu_session_msgs,
                &mut next.feishu_session_msgs,
                rows,
                force_all,
                "INSERT OR REPLACE INTO feishu_session_msgs (message_id, seq, data_json) VALUES (?1, ?2, ?3)",
                |stmt, key, (seq, json)| stmt.execute(params![key, seq, json]),
            )?;
        }

        {
            let order_map = compute_order_map(
                snap.feishu_session_thread_order.iter().map(|s| s.as_str()),
                snap.feishu_session_threads.keys().map(|s| s.as_str()),
            );
            let mut rows = Vec::with_capacity(snap.feishu_session_threads.len());
            for (sid, root_mid) in &snap.feishu_session_threads {
                let seq = order_map[sid.as_str()];
                let h = hash_str_with_seq(root_mid, seq);
                rows.push((sid.as_str().to_string(), h, (seq, root_mid.clone())));
            }
            sync_keyed_rows(
                &tx,
                "DELETE FROM feishu_session_threads WHERE session_id = ?1",
                &prev.feishu_session_threads,
                &mut next.feishu_session_threads,
                rows,
                force_all,
                "INSERT OR REPLACE INTO feishu_session_threads (session_id, seq, root_message_id) VALUES (?1, ?2, ?3)",
                |stmt, key, (seq, root_mid)| stmt.execute(params![key, seq, root_mid]),
            )?;
        }

        {
            let order_map = compute_order_map(
                snap.notifier_thread_order.iter().map(String::as_str),
                snap.notifier_threads.keys().map(String::as_str),
            );
            let mut rows = Vec::with_capacity(snap.notifier_threads.len());
            for (mk, entry) in &snap.notifier_threads {
                let seq = order_map[mk.as_str()];
                let json = to_json(entry)?;
                let h = hash_str_with_seq(&json, seq);
                rows.push((mk.clone(), h, (seq, entry, json)));
            }
            sync_keyed_rows(
                &tx,
                "DELETE FROM notifier_threads WHERE map_key = ?1",
                &prev.notifier_threads,
                &mut next.notifier_threads,
                rows,
                force_all,
                "INSERT OR REPLACE INTO notifier_threads (map_key, seq, notifier_id, thread_key, chat_id, root_message_id, active_session_id, pane_id, tmux_target, resume_id, updated_ms, data_json)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                |stmt, key, (seq, e, json)| {
                    stmt.execute(params![
                        key,
                        seq,
                        e.notifier_id,
                        e.thread_key,
                        e.chat_id,
                        e.root_message_id,
                        e.active_session_id.as_str(),
                        e.pane_id.as_ref().map(|p| p.as_str()),
                        e.tmux_target.as_deref(),
                        e.resume_id.as_deref(),
                        u64_to_i64(e.updated_ms),
                        json,
                    ])
                },
            )?;
        }

        {
            let mut rows = Vec::with_capacity(snap.host_display_names.len());
            for (hid, name) in &snap.host_display_names {
                rows.push((hid.as_str().to_string(), hash_str(name), name.clone()));
            }
            sync_keyed_rows(
                &tx,
                "DELETE FROM host_display_names WHERE host_id = ?1",
                &prev.host_display_names,
                &mut next.host_display_names,
                rows,
                force_all,
                "INSERT OR REPLACE INTO host_display_names (host_id, display_name) VALUES (?1, ?2)",
                |stmt, key, name| stmt.execute(params![key, name]),
            )?;
        }

        sync_json_blob_table(
            &tx,
            "managed_syncs",
            "sync_name",
            &prev.managed_syncs,
            &mut next.managed_syncs,
            snap.syncs.iter().map(|(k, v)| (k.clone(), v)),
            force_all,
        )?;

        // 3. List tables (`unconfirmed_attention`, `feishu_unread_inbox`).
        let (unconf_json, unconf_hash) = hash_json_list(&snap.unconfirmed)?;
        if force_all || prev.unconfirmed_hash != Some(unconf_hash) {
            tx.execute("DELETE FROM unconfirmed_attention", [])
                .map_err(map_sql_err("clear unconfirmed_attention"))?;
            if !unconf_json.is_empty() {
                let mut stmt = tx
                    .prepare_cached(
                        "INSERT INTO unconfirmed_attention (idx, data_json) VALUES (?1, ?2)",
                    )
                    .map_err(map_sql_err("prepare unconfirmed_attention"))?;
                for (idx, j) in unconf_json.iter().enumerate() {
                    stmt.execute(params![usize_to_i64(idx), j])
                        .map_err(map_sql_err("insert unconfirmed_attention"))?;
                }
            }
            next.unconfirmed_hash = Some(unconf_hash);
        }

        let unread_hash = hash_list(&snap.feishu_unread_inbox);
        if force_all || prev.feishu_unread_inbox_hash != Some(unread_hash) {
            tx.execute("DELETE FROM feishu_unread_inbox", [])
                .map_err(map_sql_err("clear feishu_unread_inbox"))?;
            if !snap.feishu_unread_inbox.is_empty() {
                let mut stmt = tx
                    .prepare_cached(
                        "INSERT OR REPLACE INTO feishu_unread_inbox (session_id, state_since_ms, message_id, title, sent_ms, escalated_ms)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    )
                    .map_err(map_sql_err("prepare feishu_unread_inbox"))?;
                for item in &snap.feishu_unread_inbox {
                    stmt.execute(params![
                        item.session_id.as_str(),
                        u64_to_i64(item.state_since_ms),
                        item.message_id,
                        item.title.as_deref(),
                        u64_to_i64(item.sent_ms),
                        u64_to_i64(item.escalated_ms),
                    ])
                    .map_err(map_sql_err("insert feishu_unread_inbox"))?;
                }
            }
            next.feishu_unread_inbox_hash = Some(unread_hash);
        }

        tx.commit().map_err(map_sql_err("commit state snapshot"))?;
        *self.sync_cache.lock().unwrap_or_else(|p| p.into_inner()) = next;
        Ok(())
    }

    /// Load `State` from SQLite and prime `StateSyncCache` so subsequent flushes are incremental.
    /// Returns `Ok(None)` if `state_initialized` has not been set yet.
    pub(crate) fn load_state(&self) -> io::Result<Option<State>> {
        let conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        if meta_get_conn(&conn, META_STATE_INIT)?.is_none() {
            return Ok(None);
        }

        let mut st = State::default();
        let mut cache = StateSyncCache {
            initialized: true,
            ..Default::default()
        };

        st.feishu_muted_until = meta_get_conn(&conn, META_STATE_FEISHU_MUTED_UNTIL)?
            .and_then(|s| s.parse::<u64>().ok());
        st.global_mute_until_ms =
            meta_get_conn(&conn, META_STATE_GLOBAL_MUTE_UNTIL)?.and_then(|s| s.parse::<u64>().ok());
        let p2p_json = meta_get_conn(&conn, META_STATE_P2P_FALLBACK)?;
        if let Some(ref raw) = p2p_json {
            st.feishu_p2p_fallback = Some(from_json::<FeishuP2pFallbackBinding>(
                raw,
                "meta.feishu_p2p_fallback",
            )?);
        }
        cache.scalars_hash = Some({
            let mut h = Fnv1a64::new();
            st.feishu_muted_until.hash(&mut h);
            st.global_mute_until_ms.hash(&mut h);
            p2p_json.hash(&mut h);
            h.finish_u64()
        });

        load_json_map(
            &conn,
            "SELECT session_id, data_json FROM sessions",
            |k, json| {
                let rec = from_json(&json, "sessions.data_json")?;
                cache.sessions.insert(k.clone(), hash_str(&json));
                st.sessions.insert(SessionId::new(k), rec);
                Ok(())
            },
        )?;
        load_json_map(
            &conn,
            "SELECT pipeline_id, data_json FROM pipelines",
            |k, json| {
                let p = from_json(&json, "pipelines.data_json")?;
                cache.pipelines.insert(k.clone(), hash_str(&json));
                st.pipelines.insert(PipelineId::new(k), p);
                Ok(())
            },
        )?;
        load_json_map(
            &conn,
            "SELECT handoff_id, data_json FROM handoffs",
            |k, json| {
                let v = from_json(&json, "handoffs.data_json")?;
                cache.handoffs.insert(k.clone(), hash_str(&json));
                st.handoffs.insert(starfane_proto::HandoffId::new(k), v);
                Ok(())
            },
        )?;
        load_json_map(
            &conn,
            "SELECT session_id, data_json FROM inbox_entries",
            |k, json| {
                let v = from_json(&json, "inbox_entries.data_json")?;
                cache.inbox.insert(k.clone(), hash_str(&json));
                st.inbox.insert(SessionId::new(k), v);
                Ok(())
            },
        )?;
        load_json_map(
            &conn,
            "SELECT artifact_id, data_json FROM artifacts",
            |k, json| {
                let v = from_json(&json, "artifacts.data_json")?;
                cache.artifacts.insert(k.clone(), hash_str(&json));
                st.artifacts.insert(starfane_proto::ArtifactId::new(k), v);
                Ok(())
            },
        )?;
        load_json_map(
            &conn,
            "SELECT review_id, data_json FROM reviews",
            |k, json| {
                let v = from_json(&json, "reviews.data_json")?;
                cache.reviews.insert(k.clone(), hash_str(&json));
                st.reviews.insert(starfane_proto::ReviewId::new(k), v);
                Ok(())
            },
        )?;
        load_json_map(
            &conn,
            "SELECT bind_token, data_json FROM binds",
            |k, json| {
                let v = from_json(&json, "binds.data_json")?;
                cache.binds.insert(k.clone(), hash_str(&json));
                st.binds.insert(starfane_proto::BindToken::new(k), v);
                Ok(())
            },
        )?;
        load_json_map(
            &conn,
            "SELECT pipeline_id, data_json FROM worktrees",
            |k, json| {
                let v = from_json(&json, "worktrees.data_json")?;
                cache.worktrees.insert(k.clone(), hash_str(&json));
                st.worktrees.insert(PipelineId::new(k), v);
                Ok(())
            },
        )?;
        load_json_map(
            &conn,
            "SELECT sync_name, data_json FROM managed_syncs",
            |k, json| {
                let v = from_json(&json, "managed_syncs.data_json")?;
                cache.managed_syncs.insert(k.clone(), hash_str(&json));
                st.syncs.insert(k, v);
                Ok(())
            },
        )?;

        {
            let mut stmt = conn
                .prepare("SELECT channel_id, muted_until_ms FROM channel_mutes")
                .map_err(map_sql_err("prepare channel_mutes"))?;
            let mut rows = stmt.query([]).map_err(map_sql_err("query channel_mutes"))?;
            while let Some(r) = rows.next().map_err(map_sql_err("row channel_mutes"))? {
                let ch: String = r.get(0).map_err(map_sql_err("col ch"))?;
                let ms = i64_to_u64(r.get::<_, i64>(1).map_err(map_sql_err("col ms"))?);
                cache.channel_mutes.insert(ch.clone(), ms);
                st.channel_mutes.insert(ch, ms);
            }
        }

        {
            let mut stmt = conn
                .prepare("SELECT message_id, pipeline_id FROM feishu_msgs")
                .map_err(map_sql_err("prepare feishu_msgs"))?;
            let mut rows = stmt.query([]).map_err(map_sql_err("query feishu_msgs"))?;
            while let Some(r) = rows.next().map_err(map_sql_err("row feishu_msgs"))? {
                let mid: String = r.get(0).map_err(map_sql_err("col mid"))?;
                let pid: String = r.get(1).map_err(map_sql_err("col pid"))?;
                cache.feishu_msgs.insert(mid.clone(), hash_str(&pid));
                st.feishu_msgs.insert(mid, PipelineId::new(pid));
            }
        }

        {
            let mut stmt = conn
                .prepare(
                    "SELECT message_id, seq, data_json FROM feishu_session_msgs ORDER BY seq ASC",
                )
                .map_err(map_sql_err("prepare feishu_session_msgs"))?;
            let mut rows = stmt
                .query([])
                .map_err(map_sql_err("query feishu_session_msgs"))?;
            while let Some(r) = rows
                .next()
                .map_err(map_sql_err("row feishu_session_msgs"))?
            {
                let mid: String = r.get(0).map_err(map_sql_err("col mid"))?;
                let seq: i64 = r.get(1).map_err(map_sql_err("col seq"))?;
                let json: String = r.get(2).map_err(map_sql_err("col json"))?;
                let target = from_json(&json, "feishu_session_msgs.data_json")?;
                cache
                    .feishu_session_msgs
                    .insert(mid.clone(), hash_str_with_seq(&json, seq));
                st.feishu_session_msgs.insert(mid.clone(), target);
                st.feishu_session_msg_order.push(mid);
            }
        }

        {
            let mut stmt = conn
                .prepare("SELECT session_id, seq, root_message_id FROM feishu_session_threads ORDER BY seq ASC")
                .map_err(map_sql_err("prepare feishu_session_threads"))?;
            let mut rows = stmt
                .query([])
                .map_err(map_sql_err("query feishu_session_threads"))?;
            while let Some(r) = rows
                .next()
                .map_err(map_sql_err("row feishu_session_threads"))?
            {
                let sid_str: String = r.get(0).map_err(map_sql_err("col sid"))?;
                let seq: i64 = r.get(1).map_err(map_sql_err("col seq"))?;
                let root: String = r.get(2).map_err(map_sql_err("col root"))?;
                cache
                    .feishu_session_threads
                    .insert(sid_str.clone(), hash_str_with_seq(&root, seq));
                let sid = SessionId::new(sid_str);
                st.feishu_session_threads.insert(sid.clone(), root);
                st.feishu_session_thread_order.push(sid);
            }
        }

        {
            let mut stmt = conn
                .prepare("SELECT map_key, seq, data_json FROM notifier_threads ORDER BY seq ASC")
                .map_err(map_sql_err("prepare notifier_threads"))?;
            let mut rows = stmt
                .query([])
                .map_err(map_sql_err("query notifier_threads"))?;
            while let Some(r) = rows.next().map_err(map_sql_err("row notifier_threads"))? {
                let mk: String = r.get(0).map_err(map_sql_err("col mk"))?;
                let seq: i64 = r.get(1).map_err(map_sql_err("col seq"))?;
                let json: String = r.get(2).map_err(map_sql_err("col json"))?;
                let entry: NotifierThreadEntry = from_json(&json, "notifier_threads.data_json")?;
                cache
                    .notifier_threads
                    .insert(mk.clone(), hash_str_with_seq(&json, seq));
                st.notifier_threads.insert(mk.clone(), entry);
                st.notifier_thread_order.push(mk);
            }
        }

        {
            let mut stmt = conn
                .prepare("SELECT host_id, display_name FROM host_display_names")
                .map_err(map_sql_err("prepare host_display_names"))?;
            let mut rows = stmt
                .query([])
                .map_err(map_sql_err("query host_display_names"))?;
            while let Some(r) = rows.next().map_err(map_sql_err("row host_display_names"))? {
                let hid: String = r.get(0).map_err(map_sql_err("col hid"))?;
                let name: String = r.get(1).map_err(map_sql_err("col name"))?;
                cache
                    .host_display_names
                    .insert(hid.clone(), hash_str(&name));
                st.host_display_names
                    .insert(starfane_proto::HostId::new(hid), name);
            }
        }

        {
            let mut stmt = conn
                .prepare("SELECT data_json FROM unconfirmed_attention ORDER BY idx ASC")
                .map_err(map_sql_err("prepare unconfirmed_attention"))?;
            let mut rows = stmt
                .query([])
                .map_err(map_sql_err("query unconfirmed_attention"))?;
            while let Some(r) = rows
                .next()
                .map_err(map_sql_err("row unconfirmed_attention"))?
            {
                let json: String = r.get(0).map_err(map_sql_err("col json"))?;
                st.unconfirmed
                    .push(from_json(&json, "unconfirmed_attention.data_json")?);
            }
            let (_, h) = hash_json_list(&st.unconfirmed)?;
            cache.unconfirmed_hash = Some(h);
        }

        {
            let mut stmt = conn
                .prepare(
                    "SELECT session_id, state_since_ms, message_id, title, sent_ms, escalated_ms
                     FROM feishu_unread_inbox
                     ORDER BY sent_ms ASC, escalated_ms ASC, session_id ASC",
                )
                .map_err(map_sql_err("prepare feishu_unread_inbox"))?;
            let mut rows = stmt
                .query([])
                .map_err(map_sql_err("query feishu_unread_inbox"))?;
            while let Some(r) = rows
                .next()
                .map_err(map_sql_err("row feishu_unread_inbox"))?
            {
                let sid: String = r.get(0).map_err(map_sql_err("col sid"))?;
                let s_ms = i64_to_u64(r.get::<_, i64>(1).map_err(map_sql_err("col s_ms"))?);
                let mid: String = r.get(2).map_err(map_sql_err("col mid"))?;
                let title: Option<String> = r.get(3).map_err(map_sql_err("col title"))?;
                let sent_ms = i64_to_u64(r.get::<_, i64>(4).map_err(map_sql_err("col sent"))?);
                let esc_ms = i64_to_u64(r.get::<_, i64>(5).map_err(map_sql_err("col esc"))?);
                st.feishu_unread_inbox.push(FeishuUnreadInboxItem {
                    session_id: SessionId::new(sid),
                    state_since_ms: s_ms,
                    message_id: mid,
                    title,
                    sent_ms,
                    escalated_ms: esc_ms,
                });
            }
            cache.feishu_unread_inbox_hash = Some(hash_list(&st.feishu_unread_inbox));
        }

        *self.sync_cache.lock().unwrap_or_else(|p| p.into_inner()) = cache;
        Ok(Some(st))
    }

    // ------------------------------------------------------------------
    // Usage ledger
    // ------------------------------------------------------------------

    pub(crate) fn load_usage(&self) -> io::Result<Option<UsageLedgerData>> {
        let conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        if meta_get_conn(&conn, META_USAGE_INIT)?.is_none() {
            return Ok(None);
        }
        let tz_offset = meta_get_conn(&conn, META_USAGE_TZ_OFFSET)?.unwrap_or_default();
        let mut sources: HashMap<String, UsageSourceEntry> = HashMap::new();

        {
            let mut stmt = conn
                .prepare(
                    "SELECT source_key, agent, session_id, label, model, file_len, mtime_ns, last_active_ms
                     FROM usage_sources",
                )
                .map_err(map_sql_err("prepare load usage_sources"))?;
            let mut rows = stmt.query([]).map_err(map_sql_err("query usage_sources"))?;
            while let Some(r) = rows.next().map_err(map_sql_err("row usage_sources"))? {
                let source_key: String = r.get(0).map_err(map_sql_err("col source_key"))?;
                let agent_raw: String = r.get(1).map_err(map_sql_err("col agent"))?;
                let agent = AgentKind::parse(&agent_raw).unwrap_or(AgentKind::Shell);
                let session_id: String = r.get(2).map_err(map_sql_err("col session_id"))?;
                let label: Option<String> = r.get(3).map_err(map_sql_err("col label"))?;
                let model: Option<String> = r.get(4).map_err(map_sql_err("col model"))?;
                let file_len = i64_to_u64(r.get::<_, i64>(5).map_err(map_sql_err("col file_len"))?);
                let mtime_raw: String = r.get(6).map_err(map_sql_err("col mtime_ns"))?;
                let mtime_ns = mtime_raw.parse::<u128>().unwrap_or(0);
                let last_active_ms =
                    i64_to_u64(r.get::<_, i64>(7).map_err(map_sql_err("col last_active"))?);
                sources.insert(
                    source_key,
                    UsageSourceEntry {
                        agent,
                        session_id,
                        label,
                        model,
                        file_len,
                        mtime_ns,
                        last_active_ms,
                        daily: BTreeMap::new(),
                    },
                );
            }
        }

        {
            let mut stmt = conn
                .prepare(
                    "SELECT source_key, ymd, input_tokens, output_tokens, cache_read_tokens
                     FROM usage_daily",
                )
                .map_err(map_sql_err("prepare load usage_daily"))?;
            let mut rows = stmt.query([]).map_err(map_sql_err("query usage_daily"))?;
            while let Some(r) = rows.next().map_err(map_sql_err("row usage_daily"))? {
                let source_key: String = r.get(0).map_err(map_sql_err("col sk"))?;
                let ymd: String = r.get(1).map_err(map_sql_err("col ymd"))?;
                let inp = i64_to_u64(r.get::<_, i64>(2).map_err(map_sql_err("col inp"))?);
                let out = i64_to_u64(r.get::<_, i64>(3).map_err(map_sql_err("col out"))?);
                let cr = i64_to_u64(r.get::<_, i64>(4).map_err(map_sql_err("col cr"))?);
                if let Some(entry) = sources.get_mut(&source_key) {
                    entry.daily.insert(
                        ymd,
                        crate::core::metrics::DailyTokenCounts {
                            input_tokens: inp,
                            output_tokens: out,
                            cache_read_tokens: cr,
                        },
                    );
                }
            }
        }

        Ok(Some(UsageLedgerData {
            v: 1,
            tz_offset,
            sources,
        }))
    }

    pub(crate) fn save_usage_full(&self, data: &UsageLedgerData, marker: &str) -> io::Result<()> {
        let mut conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql_err("begin save_usage_full tx"))?;
        tx.execute("DELETE FROM usage_daily", [])
            .map_err(map_sql_err("clear usage_daily"))?;
        tx.execute("DELETE FROM usage_sources", [])
            .map_err(map_sql_err("clear usage_sources"))?;
        meta_set_tx(&tx, META_USAGE_INIT, marker)?;
        meta_set_tx(&tx, META_USAGE_TZ_OFFSET, &data.tz_offset)?;
        upsert_usage_entries_tx(&tx, data.sources.iter().map(|(k, v)| (k.as_str(), v)))?;
        tx.commit().map_err(map_sql_err("commit save_usage_full"))
    }

    pub(crate) fn flush_usage_delta(
        &self,
        tz_offset: Option<&str>,
        changed_sources: &[(String, UsageSourceEntry)],
    ) -> io::Result<()> {
        let mut conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql_err("begin flush_usage_delta tx"))?;
        if meta_get_tx(&tx, META_USAGE_INIT)?.is_none() {
            meta_set_tx(&tx, META_USAGE_INIT, "1")?;
        }
        if let Some(tz) = tz_offset {
            meta_set_tx(&tx, META_USAGE_TZ_OFFSET, tz)?;
        }
        upsert_usage_entries_tx(&tx, changed_sources.iter().map(|(k, v)| (k.as_str(), v)))?;
        tx.commit().map_err(map_sql_err("commit flush_usage_delta"))
    }

    // ------------------------------------------------------------------
    // Tmux & Zellij backup snapshots
    // ------------------------------------------------------------------

    pub fn save_tmux_snapshot_with_guard(
        &self,
        host_id: &str,
        snap: &TmuxBackupSnapshot,
        max_snapshots: usize,
        force: bool,
    ) -> io::Result<BackupSaveOutcome> {
        let mut conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql_err("begin tmux snapshot tx"))?;

        let latest_row: Option<(String, String)> = tx
            .query_row(
                "SELECT file_name, snapshot_json FROM tmux_snapshots
                 WHERE host_id = ?1
                 ORDER BY created_ms DESC, file_name DESC
                 LIMIT 1",
                params![host_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(map_sql_err("query latest tmux snapshot"))?;

        let latest_parsed = latest_row.as_ref().and_then(|(fname, raw)| {
            serde_json::from_str::<TmuxBackupSnapshot>(raw)
                .ok()
                .map(|s| (fname.as_str(), s))
        });

        if !force && snap.sessions.is_empty() && snap.zellij_sessions.is_empty() {
            if let Some((prev_fname, prev_snap)) = &latest_parsed {
                if !prev_snap.sessions.is_empty() || !prev_snap.zellij_sessions.is_empty() {
                    return Ok(BackupSaveOutcome {
                        saved: false,
                        skipped_reason: Some("empty_live_preserves_existing".to_string()),
                        path: None,
                        latest_path: format_db_snapshot_locator(&self.db_path, host_id, prev_fname),
                        ..Default::default()
                    });
                }
            }
        }

        let session_count = snap.sessions.len();
        let window_count = snap.window_count();
        let pane_count = snap.pane_count();
        let resumable_agent_count = snap.resumable_agent_count();
        let suspended_agent_count = snap.suspended_agent_count();
        let active_agent_count = snap.active_agent_count();
        let non_resumable_agent_count = snap.non_resumable_agent_count();
        let zellij_session_count = snap.zellij_sessions.len();

        let latest_loc = latest_row
            .as_ref()
            .map(|(f, _)| format_db_snapshot_locator(&self.db_path, host_id, f))
            .unwrap_or_else(|| format_db_snapshot_locator(&self.db_path, host_id, "latest.json"));

        let make_outcome =
            |saved: bool, skipped_reason: Option<String>, fname: Option<&str>| BackupSaveOutcome {
                saved,
                skipped_reason,
                path: fname.map(|f| format_db_snapshot_locator(&self.db_path, host_id, f)),
                latest_path: fname
                    .map(|f| format_db_snapshot_locator(&self.db_path, host_id, f))
                    .unwrap_or_else(|| latest_loc.clone()),
                session_count,
                window_count,
                pane_count,
                resumable_agent_count,
                suspended_agent_count,
                active_agent_count,
                non_resumable_agent_count,
                zellij_session_count,
            };

        if snap.sessions.is_empty() && snap.zellij_sessions.is_empty() {
            return Ok(make_outcome(false, Some("empty_tmux".to_string()), None));
        }

        if !force {
            if let Some((_, prev_snap)) = &latest_parsed {
                if prev_snap.same_topology(snap) {
                    return Ok(make_outcome(false, Some("unchanged".to_string()), None));
                }
            }
        }

        let file_name = unique_db_snapshot_name(&tx, host_id, snap.created_ms)?;
        let snapshot_json = to_json(snap)?;
        tx.execute(
            "INSERT INTO tmux_snapshots (
                host_id, file_name, created_ms, session_count, window_count, pane_count,
                zellij_session_count, resumable_agent_count, suspended_agent_count,
                active_agent_count, snapshot_json
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                host_id,
                file_name,
                u64_to_i64(snap.created_ms),
                usize_to_i64(session_count),
                usize_to_i64(window_count),
                usize_to_i64(pane_count),
                usize_to_i64(zellij_session_count),
                usize_to_i64(resumable_agent_count),
                usize_to_i64(suspended_agent_count),
                usize_to_i64(active_agent_count),
                snapshot_json,
            ],
        )
        .map_err(map_sql_err("insert tmux snapshot"))?;

        let keep = max_snapshots.max(1);
        tx.execute(
            "DELETE FROM tmux_snapshots
             WHERE host_id = ?1 AND file_name NOT IN (
                 SELECT file_name FROM tmux_snapshots
                 WHERE host_id = ?1
                 ORDER BY created_ms DESC, file_name DESC
                 LIMIT ?2
             )",
            params![host_id, usize_to_i64(keep)],
        )
        .map_err(map_sql_err("prune old tmux snapshots"))?;

        tx.commit().map_err(map_sql_err("commit tmux snapshot"))?;
        Ok(make_outcome(true, None, Some(&file_name)))
    }

    pub fn load_latest_tmux_snapshot(
        &self,
        host_id: &str,
    ) -> io::Result<Option<(PathBuf, TmuxBackupSnapshot)>> {
        let conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let row: Option<(String, String)> = conn
            .query_row(
                "SELECT file_name, snapshot_json FROM tmux_snapshots
                 WHERE host_id = ?1
                 ORDER BY created_ms DESC, file_name DESC
                 LIMIT 1",
                params![host_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(map_sql_err("load latest tmux snapshot"))?;
        let Some((fname, raw)) = row else {
            return Ok(None);
        };
        let snap: TmuxBackupSnapshot = from_json(&raw, "tmux_snapshots.snapshot_json")?;
        Ok(Some((
            format_db_snapshot_locator(&self.db_path, host_id, &fname),
            snap,
        )))
    }

    pub fn load_tmux_snapshot_by_name(
        &self,
        host_id: &str,
        file_name: &str,
    ) -> io::Result<Option<(PathBuf, TmuxBackupSnapshot)>> {
        if file_name == "latest.json" {
            return self.load_latest_tmux_snapshot(host_id);
        }
        let conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let row: Option<String> = conn
            .query_row(
                "SELECT snapshot_json FROM tmux_snapshots WHERE host_id = ?1 AND file_name = ?2",
                params![host_id, file_name],
                |r| r.get(0),
            )
            .optional()
            .map_err(map_sql_err("load tmux snapshot by name"))?;
        let Some(raw) = row else {
            return Ok(None);
        };
        let snap: TmuxBackupSnapshot = from_json(&raw, "tmux_snapshots.snapshot_json")?;
        Ok(Some((
            format_db_snapshot_locator(&self.db_path, host_id, file_name),
            snap,
        )))
    }

    pub fn list_tmux_snapshots(&self, host_id: &str) -> io::Result<Vec<SnapshotSummary>> {
        let conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let mut stmt = conn
            .prepare(
                "SELECT file_name, created_ms, session_count, window_count, pane_count,
                        zellij_session_count, resumable_agent_count, suspended_agent_count,
                        active_agent_count, snapshot_json
                 FROM tmux_snapshots
                 WHERE host_id = ?1
                 ORDER BY created_ms DESC, file_name DESC",
            )
            .map_err(map_sql_err("prepare list tmux snapshots"))?;
        let mut rows = stmt
            .query(params![host_id])
            .map_err(map_sql_err("query list tmux snapshots"))?;
        let mut out = Vec::new();
        while let Some(r) = rows
            .next()
            .map_err(map_sql_err("row list tmux snapshots"))?
        {
            let file_name: String = r.get(0).map_err(map_sql_err("col file_name"))?;
            let created_ms = i64_to_u64(r.get::<_, i64>(1).map_err(map_sql_err("col created_ms"))?);
            let session_count = i64_to_usize(r.get::<_, i64>(2).map_err(map_sql_err("col sc"))?);
            let window_count = i64_to_usize(r.get::<_, i64>(3).map_err(map_sql_err("col wc"))?);
            let pane_count = i64_to_usize(r.get::<_, i64>(4).map_err(map_sql_err("col pc"))?);
            let zellij_session_count =
                i64_to_usize(r.get::<_, i64>(5).map_err(map_sql_err("col zc"))?);
            let resumable_agent_count =
                i64_to_usize(r.get::<_, i64>(6).map_err(map_sql_err("col rc"))?);
            let suspended_agent_count =
                i64_to_usize(r.get::<_, i64>(7).map_err(map_sql_err("col suc"))?);
            let active_agent_count =
                i64_to_usize(r.get::<_, i64>(8).map_err(map_sql_err("col ac"))?);
            let raw_json: String = r.get(9).map_err(map_sql_err("col json"))?;
            let non_resumable_agent_count = serde_json::from_str::<TmuxBackupSnapshot>(&raw_json)
                .map(|s| s.non_resumable_agent_count())
                .unwrap_or(0);
            out.push(SnapshotSummary {
                path: format_db_snapshot_locator(&self.db_path, host_id, &file_name),
                file_name,
                created_ms,
                session_count,
                window_count,
                pane_count,
                resumable_agent_count,
                suspended_agent_count,
                active_agent_count,
                non_resumable_agent_count,
                zellij_session_count,
            });
        }
        Ok(out)
    }

    pub fn import_legacy_tmux_snapshots(
        &self,
        hosts_snaps: Vec<(String, Vec<(String, TmuxBackupSnapshot)>)>,
        max_snapshots: usize,
        marker: &str,
    ) -> io::Result<()> {
        let mut conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql_err("begin import legacy tmux snapshots"))?;
        let keep = max_snapshots.max(1);
        for (host_id, snaps) in hosts_snaps {
            for (file_name, snap) in snaps {
                let exists: Option<i64> = tx
                    .query_row(
                        "SELECT 1 FROM tmux_snapshots WHERE host_id = ?1 AND (file_name = ?2 OR created_ms = ?3) LIMIT 1",
                        params![host_id, file_name, u64_to_i64(snap.created_ms)],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(map_sql_err("check existing legacy snapshot"))?;
                if exists.is_some() {
                    continue;
                }
                let final_name = unique_db_snapshot_name(&tx, &host_id, snap.created_ms)?;
                let json = to_json(&snap)?;
                tx.execute(
                    "INSERT INTO tmux_snapshots (
                        host_id, file_name, created_ms, session_count, window_count, pane_count,
                        zellij_session_count, resumable_agent_count, suspended_agent_count,
                        active_agent_count, snapshot_json
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                    params![
                        host_id,
                        final_name,
                        u64_to_i64(snap.created_ms),
                        usize_to_i64(snap.sessions.len()),
                        usize_to_i64(snap.window_count()),
                        usize_to_i64(snap.pane_count()),
                        usize_to_i64(snap.zellij_sessions.len()),
                        usize_to_i64(snap.resumable_agent_count()),
                        usize_to_i64(snap.suspended_agent_count()),
                        usize_to_i64(snap.active_agent_count()),
                        json,
                    ],
                )
                .map_err(map_sql_err("insert legacy tmux snapshot"))?;
            }
            tx.execute(
                "DELETE FROM tmux_snapshots
                 WHERE host_id = ?1 AND file_name NOT IN (
                     SELECT file_name FROM tmux_snapshots
                     WHERE host_id = ?1
                     ORDER BY created_ms DESC, file_name DESC
                     LIMIT ?2
                 )",
                params![host_id, usize_to_i64(keep)],
            )
            .map_err(map_sql_err("prune imported tmux snapshots"))?;
        }
        meta_set_tx(&tx, "tmux_backups_migrated", marker)?;
        tx.commit()
            .map_err(map_sql_err("commit legacy tmux snapshots"))
    }

    // ------------------------------------------------------------------
    // Audit logs & normalized events
    // ------------------------------------------------------------------

    pub fn append_audit(&self, entry: &serde_json::Value) -> io::Result<()> {
        let (ts_ms, kind, session_id, json) = extract_audit_fields(entry)?;
        let conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        conn.execute(
            "INSERT INTO audit_logs (ts_ms, kind, session_id, entry_json) VALUES (?1, ?2, ?3, ?4)",
            params![
                u64_to_i64(ts_ms),
                kind.as_deref(),
                session_id.as_deref(),
                json
            ],
        )
        .map_err(map_sql_err("insert audit log"))?;
        Ok(())
    }

    pub fn import_legacy_audit_lines(
        &self,
        entries: &[serde_json::Value],
        marker: &str,
    ) -> io::Result<()> {
        let mut conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql_err("begin import audit tx"))?;
        {
            let mut stmt = tx
                .prepare_cached(
                    "INSERT INTO audit_logs (ts_ms, kind, session_id, entry_json) VALUES (?1, ?2, ?3, ?4)",
                )
                .map_err(map_sql_err("prepare import audit"))?;
            for entry in entries {
                let (ts_ms, kind, session_id, json) = extract_audit_fields(entry)?;
                stmt.execute(params![
                    u64_to_i64(ts_ms),
                    kind.as_deref(),
                    session_id.as_deref(),
                    json
                ])
                .map_err(map_sql_err("insert imported audit"))?;
            }
        }
        meta_set_tx(&tx, "audit_migrated", marker)?;
        tx.commit().map_err(map_sql_err("commit import audit tx"))
    }

    pub fn append_event(&self, ev: &NormalizedEvent) -> io::Result<()> {
        let ymd = crate::store::civil_date(ev.ts_ms);
        let agent = ev.agent.as_str();
        let kind = enum_tag(&ev.kind);
        let json = to_json(ev)?;
        let conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        conn.execute(
            "INSERT INTO events (ts_ms, ymd, session_id, agent, kind, event_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                u64_to_i64(ev.ts_ms),
                ymd,
                ev.session_id.as_str(),
                agent,
                kind,
                json,
            ],
        )
        .map_err(map_sql_err("insert event"))?;
        Ok(())
    }

    // ------------------------------------------------------------------
    // Retention pruning & WAL checkpoint
    // ------------------------------------------------------------------

    pub fn run_db_maintenance(&self, now_ms: u64) -> io::Result<DbMaintenanceReport> {
        let events_cutoff = u64_to_i64(now_ms.saturating_sub(EVENTS_RETENTION_DAYS * DAY_MS));
        let audit_cutoff = u64_to_i64(now_ms.saturating_sub(AUDIT_RETENTION_DAYS * DAY_MS));

        let mut conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql_err("begin maintenance tx"))?;
        let pruned_events = tx
            .execute(
                "DELETE FROM events WHERE ts_ms < ?1",
                params![events_cutoff],
            )
            .map_err(map_sql_err("prune old events"))?;
        let pruned_audit_age = tx
            .execute(
                "DELETE FROM audit_logs WHERE ts_ms < ?1",
                params![audit_cutoff],
            )
            .map_err(map_sql_err("prune old audit_logs"))?;
        let pruned_audit_cap = tx
            .execute(
                "DELETE FROM audit_logs WHERE id NOT IN (
                     SELECT id FROM audit_logs ORDER BY ts_ms DESC, id DESC LIMIT ?1
                 )",
                params![AUDIT_MAX_ROWS],
            )
            .map_err(map_sql_err("cap audit_logs"))?;
        tx.commit().map_err(map_sql_err("commit maintenance tx"))?;

        let busy: i64 = conn
            .query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |r| r.get(0))
            .unwrap_or(0);

        Ok(DbMaintenanceReport {
            pruned_events,
            pruned_audit_logs: pruned_audit_age + pruned_audit_cap,
            wal_checkpoint_busy: busy != 0,
        })
    }
}

fn meta_get_conn(conn: &Connection, key: &str) -> io::Result<Option<String>> {
    conn.query_row("SELECT value FROM meta WHERE key = ?1", params![key], |r| {
        r.get(0)
    })
    .optional()
    .map_err(map_sql_err("query meta"))
}

fn meta_get_tx(tx: &Transaction<'_>, key: &str) -> io::Result<Option<String>> {
    meta_get_conn(tx, key)
}

fn meta_set_tx(tx: &Transaction<'_>, key: &str, value: &str) -> io::Result<()> {
    tx.execute(
        "INSERT OR REPLACE INTO meta (key, value) VALUES (?1, ?2)",
        params![key, value],
    )
    .map_err(map_sql_err("upsert meta"))?;
    Ok(())
}

fn meta_del_tx(tx: &Transaction<'_>, key: &str) -> io::Result<()> {
    tx.execute("DELETE FROM meta WHERE key = ?1", params![key])
        .map_err(map_sql_err("delete meta"))?;
    Ok(())
}

fn load_json_map<F>(conn: &Connection, sql: &str, mut on_row: F) -> io::Result<()>
where
    F: FnMut(String, String) -> io::Result<()>,
{
    let mut stmt = conn
        .prepare(sql)
        .map_err(map_sql_err("prepare load_json_map"))?;
    let mut rows = stmt.query([]).map_err(map_sql_err("query load_json_map"))?;
    while let Some(r) = rows.next().map_err(map_sql_err("row load_json_map"))? {
        let key: String = r.get(0).map_err(map_sql_err("col key"))?;
        let json: String = r.get(1).map_err(map_sql_err("col json"))?;
        on_row(key, json)?;
    }
    Ok(())
}

fn compute_order_map<'a>(
    order: impl Iterator<Item = &'a str>,
    map_keys: impl Iterator<Item = &'a str>,
) -> HashMap<String, i64> {
    let mut out = HashMap::new();
    let present: HashSet<&str> = map_keys.collect();
    let mut seq = 0i64;
    for k in order {
        if present.contains(k) && !out.contains_key(k) {
            out.insert(k.to_string(), seq);
            seq += 1;
        }
    }
    let mut extras: Vec<&str> = present
        .into_iter()
        .filter(|k| !out.contains_key(*k))
        .collect();
    extras.sort_unstable();
    for k in extras {
        out.insert(k.to_string(), seq);
        seq += 1;
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn sync_keyed_rows<P, F>(
    tx: &Transaction<'_>,
    delete_sql: &str,
    prev_hashes: &HashMap<String, u64>,
    next_hashes: &mut HashMap<String, u64>,
    rows: Vec<(String, u64, P)>,
    force_all: bool,
    upsert_sql: &str,
    mut exec_upsert: F,
) -> io::Result<()>
where
    F: FnMut(&mut rusqlite::Statement<'_>, &str, P) -> rusqlite::Result<usize>,
{
    next_hashes.clear();
    next_hashes.reserve(rows.len());

    let mut present_keys = HashSet::with_capacity(rows.len());
    let mut changed = Vec::new();
    for (k, h, payload) in rows {
        present_keys.insert(k.clone());
        next_hashes.insert(k.clone(), h);
        if force_all || prev_hashes.get(&k) != Some(&h) {
            changed.push((k, payload));
        }
    }

    if force_all {
        let table = delete_sql
            .strip_prefix("DELETE FROM ")
            .and_then(|s| s.split_whitespace().next())
            .ok_or_else(|| io::Error::other("invalid delete_sql"))?;
        tx.execute(&format!("DELETE FROM {table}"), [])
            .map_err(map_sql_err("clear table for full sync"))?;
    } else {
        let mut del_stmt = tx
            .prepare_cached(delete_sql)
            .map_err(map_sql_err("prepare delete row"))?;
        for old_k in prev_hashes.keys() {
            if !present_keys.contains(old_k) {
                del_stmt
                    .execute(params![old_k])
                    .map_err(map_sql_err("delete stale row"))?;
            }
        }
    }

    if !changed.is_empty() {
        let mut up_stmt = tx
            .prepare_cached(upsert_sql)
            .map_err(map_sql_err("prepare upsert row"))?;
        for (k, payload) in changed {
            exec_upsert(&mut up_stmt, &k, payload).map_err(map_sql_err("upsert row"))?;
        }
    }
    Ok(())
}

fn sync_json_blob_table<'a, V: Serialize + 'a>(
    tx: &Transaction<'_>,
    table: &str,
    pk_col: &str,
    prev_hashes: &HashMap<String, u64>,
    next_hashes: &mut HashMap<String, u64>,
    items: impl Iterator<Item = (String, &'a V)>,
    force_all: bool,
) -> io::Result<()> {
    let mut rows = Vec::new();
    for (k, v) in items {
        let json = to_json(v)?;
        let h = hash_str(&json);
        rows.push((k, h, json));
    }
    let del_sql = format!("DELETE FROM {table} WHERE {pk_col} = ?1");
    let up_sql = format!("INSERT OR REPLACE INTO {table} ({pk_col}, data_json) VALUES (?1, ?2)");
    sync_keyed_rows(
        tx,
        &del_sql,
        prev_hashes,
        next_hashes,
        rows,
        force_all,
        &up_sql,
        |stmt, key, json| stmt.execute(params![key, json]),
    )
}

fn upsert_usage_entries_tx<'a>(
    tx: &Transaction<'_>,
    entries: impl Iterator<Item = (&'a str, &'a UsageSourceEntry)>,
) -> io::Result<()> {
    let mut src_stmt = tx
        .prepare_cached(
            "INSERT OR REPLACE INTO usage_sources (
                source_key, agent, session_id, label, model, file_len, mtime_ns, last_active_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        )
        .map_err(map_sql_err("prepare usage_sources upsert"))?;
    let mut del_daily_stmt = tx
        .prepare_cached("DELETE FROM usage_daily WHERE source_key = ?1")
        .map_err(map_sql_err("prepare usage_daily delete"))?;
    let mut ins_daily_stmt = tx
        .prepare_cached(
            "INSERT INTO usage_daily (source_key, ymd, input_tokens, output_tokens, cache_read_tokens)
             VALUES (?1, ?2, ?3, ?4, ?5)",
        )
        .map_err(map_sql_err("prepare usage_daily insert"))?;

    for (source_key, entry) in entries {
        src_stmt
            .execute(params![
                source_key,
                entry.agent.as_str(),
                entry.session_id,
                entry.label.as_deref(),
                entry.model.as_deref(),
                u64_to_i64(entry.file_len),
                entry.mtime_ns.to_string(),
                u64_to_i64(entry.last_active_ms),
            ])
            .map_err(map_sql_err("upsert usage_source"))?;
        del_daily_stmt
            .execute(params![source_key])
            .map_err(map_sql_err("delete old usage_daily rows"))?;
        for (ymd, cnt) in &entry.daily {
            if cnt.is_zero() {
                continue;
            }
            ins_daily_stmt
                .execute(params![
                    source_key,
                    ymd,
                    u64_to_i64(cnt.input_tokens),
                    u64_to_i64(cnt.output_tokens),
                    u64_to_i64(cnt.cache_read_tokens),
                ])
                .map_err(map_sql_err("insert usage_daily row"))?;
        }
    }
    Ok(())
}

fn unique_db_snapshot_name(
    tx: &Transaction<'_>,
    host_id: &str,
    created_ms: u64,
) -> io::Result<String> {
    let primary = format!("snapshot-{created_ms}.json");
    let exists: Option<i64> = tx
        .query_row(
            "SELECT 1 FROM tmux_snapshots WHERE host_id = ?1 AND file_name = ?2",
            params![host_id, primary],
            |r| r.get(0),
        )
        .optional()
        .map_err(map_sql_err("check snapshot file_name"))?;
    if exists.is_none() {
        return Ok(primary);
    }
    let mut seq = 1u32;
    loop {
        let cand = format!("snapshot-{created_ms}-{seq}.json");
        let taken: Option<i64> = tx
            .query_row(
                "SELECT 1 FROM tmux_snapshots WHERE host_id = ?1 AND file_name = ?2",
                params![host_id, cand],
                |r| r.get(0),
            )
            .optional()
            .map_err(map_sql_err("check disambiguated snapshot file_name"))?;
        if taken.is_none() {
            return Ok(cand);
        }
        seq += 1;
    }
}

fn extract_audit_fields(
    entry: &serde_json::Value,
) -> io::Result<(u64, Option<String>, Option<String>, String)> {
    let ts_ms = entry
        .get("ts_ms")
        .and_then(|v| v.as_u64())
        .unwrap_or_else(starfane_proto::id::now_ms);
    let kind = entry
        .get("source")
        .or_else(|| entry.get("kind"))
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let session_id = entry
        .pointer("/entry/session_id")
        .or_else(|| entry.get("session_id"))
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let json = to_json(entry)?;
    Ok((ts_ms, kind, session_id, json))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::metrics::DailyTokenCounts;
    use starfane_proto::{
        Confidence, EventDetail, EventId, EventKind, HostId, PaneId, PaneResolution, SessionRecord,
        SessionState,
    };
    use starfane_tmux::{SavedPane, SavedSession, SavedWindow, BACKUP_VERSION};

    fn temp_dir(prefix: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "starfane-db-{prefix}-{}",
            starfane_proto::id::new_id("T")
        ));
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    fn mk_session(sid: &str, state: SessionState, pane: &str) -> SessionRecord {
        SessionRecord {
            session_id: SessionId::new(sid),
            agent: AgentKind::Claude,
            pane: Some(PaneId::new(pane)),
            pane_resolution: PaneResolution::Env,
            cwd: Some("/tmp/repo".into()),
            git_root: Some("/tmp/repo".into()),
            model: Some("claude-opus-4-6".into()),
            effort: Some("high".into()),
            state,
            state_since_ms: 1_000,
            last_event_id: None,
            last_event_ms: 1_000,
            last_message: Some("done".into()),
            last_error: None,
            parent_session_id: None,
            is_subagent: false,
            subagent_count: 0,
            active_subagents: 0,
            stage: None,
            unread_inbox: 0,
            confidence: Confidence::Exact,
            tmux_target: Some("work:0.0".into()),
            tmux_label: Some("work-main".into()),
            discovered_only: false,
            transcript_path: Some("/tmp/t.jsonl".into()),
            metrics: None,
            host_id: None,
            host_display_name: None,
            mux_kind: Some("tmux".into()),
            resume_id: Some("res-1".into()),
            suspended_at_ms: None,
            recovery: None,
        }
    }

    #[test]
    fn opens_wal_mode_0600_and_rejects_future_schema_version() {
        let dir = temp_dir("open");
        let db_path = dir.join(DB_FILE_NAME);
        let db = SqliteDb::open(&db_path).unwrap();

        let (mode, ver): (String, i64) = {
            let conn = db.conn.lock().unwrap();
            let mode: String = conn
                .query_row("PRAGMA journal_mode", [], |r| r.get(0))
                .unwrap();
            let ver: i64 = conn
                .query_row("PRAGMA user_version", [], |r| r.get(0))
                .unwrap();
            conn.pragma_update(None, "user_version", SCHEMA_VERSION + 1)
                .unwrap();
            (mode, ver)
        };
        assert_eq!(mode.to_ascii_lowercase(), "wal");
        assert_eq!(ver, SCHEMA_VERSION);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let perm = std::fs::metadata(&db_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(perm, 0o600);
        }

        drop(db);
        let err = SqliteDb::open(&db_path).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn incremental_state_roundtrip_updates_only_changed_rows_and_deletes_stale() {
        let dir = temp_dir("inc-state");
        let db_path = dir.join(DB_FILE_NAME);
        let db = SqliteDb::open(&db_path).unwrap();
        assert!(db.load_state().unwrap().is_none());

        let mut st = State::default();
        st.sessions.insert(
            SessionId::new("s1"),
            mk_session("s1", SessionState::Idle, "%1"),
        );
        st.sessions.insert(
            SessionId::new("s2"),
            mk_session("s2", SessionState::Working, "%2"),
        );
        st.feishu_unread_inbox.push(FeishuUnreadInboxItem {
            session_id: SessionId::new("s1"),
            state_since_ms: 1_000,
            message_id: "om_1".into(),
            title: Some("finished".into()),
            sent_ms: 1_100,
            escalated_ms: 2_000,
        });
        st.feishu_session_threads
            .insert(SessionId::new("s1"), "om_root_1".into());
        st.feishu_session_thread_order.push(SessionId::new("s1"));
        st.notifier_threads.insert(
            "feishu|pane:local:%1".into(),
            NotifierThreadEntry {
                notifier_id: "feishu".into(),
                thread_key: "pane:local:%1".into(),
                chat_id: "oc_1".into(),
                root_message_id: "om_root_1".into(),
                external_thread_id: None,
                active_session_id: SessionId::new("s1"),
                pane_id: Some(PaneId::new("%1")),
                tmux_target: Some("work:0.0".into()),
                resume_id: Some("res-1".into()),
                anchor_sig: "sig".into(),
                created_ms: 100,
                updated_ms: 200,
            },
        );
        st.notifier_thread_order.push("feishu|pane:local:%1".into());
        st.host_display_names
            .insert(HostId::new("local"), "Mac Studio".into());

        db.save_state_snapshot(&st.persistent_snapshot()).unwrap();

        // Update only s1, remove s2 -> s1 updates, s2 deletes, s3 inserts.
        st.sessions.get_mut(&SessionId::new("s1")).unwrap().state = SessionState::Working;
        st.sessions.remove(&SessionId::new("s2"));
        st.sessions.insert(
            SessionId::new("s3"),
            mk_session("s3", SessionState::Idle, "%3"),
        );
        db.save_state_snapshot(&st.persistent_snapshot()).unwrap();
        drop(db);

        let reopened = SqliteDb::open(&db_path).unwrap();
        let loaded = reopened.load_state().unwrap().expect("state present");
        assert_eq!(loaded.sessions.len(), 2);
        assert_eq!(
            loaded.sessions[&SessionId::new("s1")].state,
            SessionState::Working
        );
        assert!(!loaded.sessions.contains_key(&SessionId::new("s2")));
        assert!(loaded.sessions.contains_key(&SessionId::new("s3")));
        assert_eq!(loaded.feishu_unread_inbox.len(), 1);
        assert_eq!(
            loaded.feishu_session_thread_order,
            vec![SessionId::new("s1")]
        );
        assert_eq!(loaded.notifier_thread_order, vec!["feishu|pane:local:%1"]);
        assert_eq!(
            loaded.host_display_names[&HostId::new("local")],
            "Mac Studio"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tmux_snapshot_guards_empty_live_dedupes_unchanged_and_prunes_max() {
        let dir = temp_dir("tmux-snaps");
        let db = SqliteDb::open(dir.join(DB_FILE_NAME)).unwrap();

        let mk_snap = |ts: u64, sess: &str| TmuxBackupSnapshot {
            v: BACKUP_VERSION,
            created_ms: ts,
            active_session: Some(sess.into()),
            sessions: vec![SavedSession {
                name: sess.into(),
                active_window_index: 0,
                windows: vec![SavedWindow {
                    index: 0,
                    name: "main".into(),
                    layout: "".into(),
                    active: true,
                    panes: vec![SavedPane {
                        index: 0,
                        cwd: "/tmp".into(),
                        command: "claude".into(),
                        active: true,
                        agent: Some(AgentKind::Claude),
                        resume_id: Some("res-1".into()),
                        model: Some("opus".into()),
                        effort: Some("high".into()),
                        suspended: true,
                    }],
                }],
            }],
            zellij_sessions: Vec::new(),
        };

        let out1 = db
            .save_tmux_snapshot_with_guard("mac-xiling", &mk_snap(100, "s1"), 2, false)
            .unwrap();
        assert!(out1.saved);
        assert_eq!(out1.suspended_agent_count, 1);

        // Identical topology skipped when !force.
        let dup = db
            .save_tmux_snapshot_with_guard("mac-xiling", &mk_snap(200, "s1"), 2, false)
            .unwrap();
        assert!(!dup.saved);
        assert_eq!(dup.skipped_reason.as_deref(), Some("unchanged"));

        // Empty live snapshot preserves non-empty latest when !force.
        let empty = TmuxBackupSnapshot {
            v: BACKUP_VERSION,
            created_ms: 300,
            active_session: None,
            sessions: Vec::new(),
            zellij_sessions: Vec::new(),
        };
        let guarded = db
            .save_tmux_snapshot_with_guard("mac-xiling", &empty, 2, false)
            .unwrap();
        assert!(!guarded.saved);
        assert_eq!(
            guarded.skipped_reason.as_deref(),
            Some("empty_live_preserves_existing")
        );

        // Insert 2 more distinct snapshots -> pruned to max 2.
        assert!(
            db.save_tmux_snapshot_with_guard("mac-xiling", &mk_snap(400, "s2"), 2, false)
                .unwrap()
                .saved
        );
        assert!(
            db.save_tmux_snapshot_with_guard("mac-xiling", &mk_snap(500, "s3"), 2, false)
                .unwrap()
                .saved
        );

        let listed = db.list_tmux_snapshots("mac-xiling").unwrap();
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0].created_ms, 500);
        assert_eq!(listed[1].created_ms, 400);

        let (loc, latest) = db.load_latest_tmux_snapshot("mac-xiling").unwrap().unwrap();
        assert_eq!(latest.created_ms, 500);
        assert!(parse_db_snapshot_locator(&loc.to_string_lossy()).is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn usage_events_audit_and_maintenance_pruning_work() {
        let dir = temp_dir("maint");
        let db = SqliteDb::open(dir.join(DB_FILE_NAME)).unwrap();

        let mut daily = BTreeMap::new();
        daily.insert(
            "2026-12-01".into(),
            DailyTokenCounts {
                input_tokens: 100,
                output_tokens: 20,
                cache_read_tokens: 50,
            },
        );
        db.flush_usage_delta(
            Some("+08:00"),
            &[(
                "/tmp/a.jsonl".into(),
                UsageSourceEntry {
                    agent: AgentKind::Codex,
                    session_id: "s1".into(),
                    label: Some("proj".into()),
                    model: Some("gpt-6".into()),
                    file_len: 42,
                    mtime_ns: 99_999_999_999_999_999_u128,
                    last_active_ms: 1_000,
                    daily,
                },
            )],
        )
        .unwrap();
        let loaded_usage = db.load_usage().unwrap().unwrap();
        assert_eq!(loaded_usage.tz_offset, "+08:00");
        assert_eq!(
            loaded_usage.sources["/tmp/a.jsonl"].mtime_ns,
            99_999_999_999_999_999_u128
        );

        let now_ms = 200 * DAY_MS;
        let mk_ev = |ts_ms: u64| NormalizedEvent {
            v: 1,
            id: EventId::new("E1"),
            ts_ms,
            agent: AgentKind::Codex,
            kind: EventKind::TurnComplete,
            confidence: Confidence::Exact,
            session_id: SessionId::new("s1"),
            subagent_id: None,
            pane: Some(PaneId::new("%1")),
            cwd: None,
            model: None,
            native_event: "Stop".into(),
            transcript_path: None,
            bind_token: None,
            detail: EventDetail::default(),
        };
        db.append_event(&mk_ev(now_ms - 15 * DAY_MS)).unwrap();
        db.append_event(&mk_ev(now_ms - DAY_MS)).unwrap();

        db.append_audit(&serde_json::json!({
            "ts_ms": now_ms - 95 * DAY_MS,
            "source": "old",
            "entry": {"session_id": "s1"}
        }))
        .unwrap();
        db.append_audit(&serde_json::json!({
            "ts_ms": now_ms - DAY_MS,
            "source": "fresh",
            "entry": {"session_id": "s1"}
        }))
        .unwrap();

        let rep = db.run_db_maintenance(now_ms).unwrap();
        assert_eq!(rep.pruned_events, 1);
        assert_eq!(rep.pruned_audit_logs, 1);

        let conn = db.conn.lock().unwrap();
        let ev_cnt: i64 = conn
            .query_row("SELECT COUNT(*) FROM events", [], |r| r.get(0))
            .unwrap();
        let aud_cnt: i64 = conn
            .query_row("SELECT COUNT(*) FROM audit_logs", [], |r| r.get(0))
            .unwrap();
        assert_eq!(ev_cnt, 1);
        assert_eq!(aud_cnt, 1);
        drop(conn);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
