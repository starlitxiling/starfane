//! SQLite WAL (`starfane.db`) + filesystem blob persistence (`inputs/`, `spool/`,
//! `remote-cache/`) with automatic one-time legacy JSON/JSONL migration and cleanup.

use crate::core::state::{PersistentStateSnapshot, State};
use crate::core::usage::{UsageLedgerData, UsageSourceEntry};
use crate::db::{DbMaintenanceReport, SqliteDb, DB_FILE_NAME};
use serde::Serialize;
use starfane_proto::{EmitRequest, NormalizedEvent};
use starfane_tmux::{
    list_snapshots, load_snapshot_file, BackupSaveOutcome, SnapshotSummary, TmuxBackupSnapshot,
};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::UNIX_EPOCH;

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

const DAY_MS: u64 = 86_400_000;
const ONE_HOUR_MS: u64 = 3_600_000;
pub const INPUTS_MAX_AGE_MS: u64 = 14 * DAY_MS;
pub const INPUTS_MAX_BYTES: u64 = 50 * 1024 * 1024;
const LEGACY_EVENTS_MAX_AGE_MS: u64 = 14 * DAY_MS;
const WAL_PASSIVE_CHECKPOINT_BYTES: u64 = 4 * 1024 * 1024;
const WAL_PASSIVE_CHECKPOINT_INTERVAL_MS: u64 = 5 * 60_000;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StoreMaintenanceReport {
    pub db: DbMaintenanceReport,
    pub removed_input_files: usize,
    pub freed_input_bytes: u64,
    pub removed_legacy_event_files: usize,
    pub removed_stale_tmp_files: usize,
}

#[derive(Debug, Clone)]
pub struct Store {
    pub state_dir: PathBuf,
    db: Arc<Mutex<Option<Arc<SqliteDb>>>>,
    audit_migrated: Arc<AtomicBool>,
    last_wal_checkpoint_ms: Arc<AtomicU64>,
}

impl Store {
    pub fn new(state_dir: PathBuf) -> Self {
        Store {
            state_dir,
            db: Arc::new(Mutex::new(None)),
            audit_migrated: Arc::new(AtomicBool::new(false)),
            last_wal_checkpoint_ms: Arc::new(AtomicU64::new(0)),
        }
    }

    pub fn db_path(&self) -> PathBuf {
        self.state_dir.join(DB_FILE_NAME)
    }

    pub fn snapshot_path(&self) -> PathBuf {
        self.state_dir.join("state.json")
    }
    pub fn events_dir(&self) -> PathBuf {
        self.state_dir.join("events")
    }
    pub fn spool_dir(&self) -> PathBuf {
        self.state_dir.join("spool")
    }
    pub fn inputs_dir(&self) -> PathBuf {
        self.state_dir.join("inputs")
    }
    pub fn audit_path(&self) -> PathBuf {
        self.state_dir.join("audit.jsonl")
    }

    pub fn ensure_dirs(&self) -> io::Result<()> {
        fs::create_dir_all(&self.state_dir)?;
        fs::create_dir_all(self.events_dir())?;
        fs::create_dir_all(self.spool_dir())?;
        fs::create_dir_all(self.inputs_dir())?;
        let _ = self.db()?;
        Ok(())
    }

    pub fn db(&self) -> io::Result<Arc<SqliteDb>> {
        let mut guard = self.db.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(ref existing) = *guard {
            return Ok(existing.clone());
        }
        let opened = Arc::new(SqliteDb::open(self.db_path())?);
        *guard = Some(opened.clone());
        Ok(opened)
    }

    /// Read the JSON snapshot; `Ok(None)` when absent.
    pub fn load_snapshot<T: serde::de::DeserializeOwned>(&self) -> io::Result<Option<T>> {
        match fs::read_to_string(self.snapshot_path()) {
            Ok(text) => serde_json::from_str(&text)
                .map(Some)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    pub fn save_snapshot<T: Serialize>(&self, value: &T) -> io::Result<()> {
        let text = serde_json::to_string(value)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        atomic_write(&self.snapshot_path(), text.as_bytes())
    }

    /// Load `State` from `starfane.db`, performing an idempotent one-time migration from legacy
    /// `<state_dir>/state.json` if `starfane.db` has not been initialized yet.
    pub(crate) fn load_state(&self) -> io::Result<Option<State>> {
        let db = self.db()?;
        if let Some(st) = db.load_state()? {
            return Ok(Some(st));
        }
        let legacy: State = match self.load_snapshot::<State>()? {
            Some(s) => s,
            None => return Ok(None),
        };
        let marker = format!("migrated:{}", starfane_proto::id::now_ms());
        db.save_state_snapshot_with_marker(&legacy.persistent_snapshot(), &marker)?;
        log::info!(
            "migrated legacy state.json ({} session(s), {} thread(s)) into {}",
            legacy.sessions.len(),
            legacy.notifier_threads.len(),
            self.db_path().display()
        );
        Ok(Some(legacy))
    }

    pub(crate) fn save_state_snapshot(&self, snap: &PersistentStateSnapshot) -> io::Result<()> {
        self.db()?.save_state_snapshot(snap)?;
        self.maybe_passive_wal_checkpoint();
        Ok(())
    }

    /// Query the persisted state string (`"idle"`, `"ended"`, etc.) for `session_id` in `starfane.db`.
    pub fn db_session_state(&self, session_id: &str) -> io::Result<Option<String>> {
        if self.db_path().is_file() {
            return self.db()?.load_session_state(session_id);
        }
        let Some(st) = self.load_snapshot::<State>()? else {
            return Ok(None);
        };
        let Some(rec) = st.sessions.get(&starfane_proto::SessionId::new(session_id)) else {
            return Ok(None);
        };
        let tag = serde_json::to_value(rec.state)
            .ok()
            .and_then(|v| v.as_str().map(str::to_string));
        Ok(tag)
    }

    /// Load usage ledger from `starfane.db`, migrating legacy `usage_daily.json` on first startup.
    pub(crate) fn load_or_migrate_usage(&self) -> io::Result<Option<UsageLedgerData>> {
        let db = self.db()?;
        if let Some(data) = db.load_usage()? {
            return Ok(Some(data));
        }
        let legacy_path = self.state_dir.join("usage_daily.json");
        let raw = match fs::read_to_string(&legacy_path) {
            Ok(s) => s,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => {
                log::warn!(
                    "usage ledger {} unreadable ({e}); skipping migration",
                    legacy_path.display()
                );
                return Ok(None);
            }
        };
        let parsed: UsageLedgerData = match serde_json::from_str(&raw) {
            Ok(d) => d,
            Err(e) => {
                log::warn!(
                    "usage ledger {} invalid JSON ({e}); skipping migration",
                    legacy_path.display()
                );
                return Ok(None);
            }
        };
        let marker = format!("migrated:{}", starfane_proto::id::now_ms());
        db.save_usage_full(&parsed, &marker)?;
        log::info!(
            "migrated legacy usage_daily.json ({} source(s)) into {}",
            parsed.sources.len(),
            self.db_path().display()
        );
        Ok(Some(parsed))
    }

    pub(crate) fn flush_usage_delta(
        &self,
        tz_offset: Option<&str>,
        changed_sources: &[(String, UsageSourceEntry)],
        deleted_keys: &[String],
    ) -> io::Result<()> {
        self.db()?
            .flush_usage_delta(tz_offset, changed_sources, deleted_keys)
    }

    pub fn migrate_legacy_audit_if_needed(&self) -> io::Result<()> {
        if self.audit_migrated.load(Ordering::Acquire) {
            return Ok(());
        }
        let db = self.db()?;
        if db.meta_get("audit_migrated")?.is_some() {
            self.audit_migrated.store(true, Ordering::Release);
            return Ok(());
        }
        let audit_path = self.audit_path();
        let mut entries = Vec::new();
        if let Ok(file) = File::open(&audit_path) {
            for (idx, line) in BufReader::new(file).lines().enumerate() {
                match line {
                    Ok(raw) if raw.trim().is_empty() => {}
                    Ok(raw) => match serde_json::from_str::<serde_json::Value>(&raw) {
                        Ok(val) => entries.push(val),
                        Err(e) => log::warn!(
                            "audit migration skipping invalid JSON {}:{}: {e}",
                            audit_path.display(),
                            idx + 1
                        ),
                    },
                    Err(e) => {
                        log::warn!("audit migration read error {}: {e}", audit_path.display());
                        break;
                    }
                }
            }
        }
        let marker = format!("{}:{}", entries.len(), starfane_proto::id::now_ms());
        db.import_legacy_audit_lines(&entries, &marker)?;
        if !entries.is_empty() {
            log::info!(
                "migrated {} legacy audit entry(s) into {}",
                entries.len(),
                self.db_path().display()
            );
        }
        self.audit_migrated.store(true, Ordering::Release);
        Ok(())
    }

    pub fn migrate_legacy_tmux_backups_if_needed(&self, max_snapshots: usize) -> io::Result<()> {
        let db = self.db()?;
        if db.meta_get("tmux_backups_migrated")?.is_some() {
            return Ok(());
        }
        let base = self.state_dir.join("tmux-backups");
        let mut hosts_snaps: Vec<(String, Vec<(String, TmuxBackupSnapshot)>)> = Vec::new();

        let local_snaps = collect_legacy_dir_snapshots(&base);
        if !local_snaps.is_empty() {
            hosts_snaps.push((starfane_proto::LOCAL_HOST_ID.to_string(), local_snaps));
        }

        let hosts_dir = base.join("hosts");
        if let Ok(entries) = fs::read_dir(&hosts_dir) {
            for ent in entries.flatten() {
                let p = ent.path();
                if !p.is_dir() {
                    continue;
                }
                let Some(hid) = p.file_name().and_then(|n| n.to_str()).map(str::trim) else {
                    continue;
                };
                if hid.is_empty() || hid == starfane_proto::LOCAL_HOST_ID || hid.starts_with('.') {
                    continue;
                }
                let snaps = collect_legacy_dir_snapshots(&p);
                if !snaps.is_empty() {
                    hosts_snaps.push((hid.to_string(), snaps));
                }
            }
        }

        let host_count = hosts_snaps.len();
        let snap_count: usize = hosts_snaps.iter().map(|(_, v)| v.len()).sum();
        let marker = format!("{host_count}:{snap_count}:{}", starfane_proto::id::now_ms());
        db.import_legacy_tmux_snapshots(hosts_snaps, max_snapshots, &marker)?;
        if snap_count > 0 {
            log::info!(
                "migrated {snap_count} legacy tmux backup snapshot(s) across {host_count} host(s) into {}",
                self.db_path().display()
            );
        }
        Ok(())
    }

    pub fn save_tmux_snapshot_with_guard(
        &self,
        host_id: &str,
        snap: &TmuxBackupSnapshot,
        max_snapshots: usize,
        force: bool,
    ) -> io::Result<BackupSaveOutcome> {
        self.db()?
            .save_tmux_snapshot_with_guard(host_id, snap, max_snapshots, force)
    }

    pub fn load_latest_tmux_snapshot(
        &self,
        host_id: &str,
    ) -> io::Result<Option<(PathBuf, TmuxBackupSnapshot)>> {
        self.db()?.load_latest_tmux_snapshot(host_id)
    }

    pub fn load_tmux_snapshot_by_name(
        &self,
        host_id: &str,
        file_name: &str,
    ) -> io::Result<Option<(PathBuf, TmuxBackupSnapshot)>> {
        self.db()?.load_tmux_snapshot_by_name(host_id, file_name)
    }

    pub fn list_tmux_snapshots(&self, host_id: &str) -> io::Result<Vec<SnapshotSummary>> {
        self.db()?.list_tmux_snapshots(host_id)
    }

    /// Persist normalized hook event into SQLite `events` table.
    pub fn append_event(&self, ev: &NormalizedEvent) -> io::Result<()> {
        self.db()?.append_event(ev)?;
        self.maybe_passive_wal_checkpoint();
        Ok(())
    }

    /// Persist a batch of normalized hook events inside one SQLite transaction.
    pub fn append_events_batch(&self, events: &[NormalizedEvent]) -> io::Result<()> {
        self.db()?.append_events_batch(events)?;
        self.maybe_passive_wal_checkpoint();
        Ok(())
    }

    fn maybe_passive_wal_checkpoint(&self) {
        self.maybe_passive_wal_checkpoint_at(
            starfane_proto::id::now_ms(),
            WAL_PASSIVE_CHECKPOINT_BYTES,
            WAL_PASSIVE_CHECKPOINT_INTERVAL_MS,
        );
    }

    fn maybe_passive_wal_checkpoint_at(
        &self,
        now_ms: u64,
        min_wal_bytes: u64,
        min_interval_ms: u64,
    ) -> bool {
        let last = self.last_wal_checkpoint_ms.load(Ordering::Relaxed);
        if last != 0 && now_ms.saturating_sub(last) < min_interval_ms {
            return false;
        }
        if self
            .last_wal_checkpoint_ms
            .compare_exchange(last, now_ms, Ordering::AcqRel, Ordering::Relaxed)
            .is_err()
        {
            return false;
        }
        let db_path = self.db_path();
        let mut wal_os = db_path.as_os_str().to_os_string();
        wal_os.push("-wal");
        let wal_len = fs::metadata(Path::new(&wal_os))
            .map(|m| m.len())
            .unwrap_or(0);
        if wal_len <= min_wal_bytes {
            return false;
        }
        let flags =
            rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = match rusqlite::Connection::open_with_flags(&db_path, flags) {
            Ok(c) => c,
            Err(e) => {
                log::debug!("passive WAL checkpoint open skipped: {e}");
                return false;
            }
        };
        let _ = conn.busy_timeout(std::time::Duration::from_millis(50));
        match conn.query_row("PRAGMA wal_checkpoint(PASSIVE);", [], |r| {
            Ok((
                r.get::<_, i64>(0).unwrap_or(0),
                r.get::<_, i64>(1).unwrap_or(0),
                r.get::<_, i64>(2).unwrap_or(0),
            ))
        }) {
            Ok((busy, log_frames, checkpointed)) => {
                log::debug!(
                    "passive WAL checkpoint on {} ({} B): busy={busy} log={log_frames} checkpointed={checkpointed}",
                    db_path.display(),
                    wal_len
                );
                true
            }
            Err(e) => {
                log::debug!("passive WAL checkpoint failed: {e}");
                false
            }
        }
    }

    pub fn append_audit(&self, entry: &serde_json::Value) -> io::Result<()> {
        self.migrate_legacy_audit_if_needed()?;
        self.db()?.append_audit(entry)
    }

    /// Run DB retention pruning + WAL checkpoint, plus `inputs/`, legacy `events/`, and `state.tmp-*` cleanup.
    pub fn run_maintenance(&self, now_ms: u64) -> io::Result<StoreMaintenanceReport> {
        let db = self.db()?.run_db_maintenance(now_ms)?;
        let (removed_input_files, freed_input_bytes) =
            cleanup_old_inputs(&self.state_dir, now_ms, INPUTS_MAX_AGE_MS, INPUTS_MAX_BYTES)?;
        let removed_legacy_event_files =
            cleanup_old_legacy_event_files(&self.events_dir(), now_ms, LEGACY_EVENTS_MAX_AGE_MS)?;
        let removed_stale_tmp_files = cleanup_stale_state_tmp(&self.state_dir, now_ms)?;
        if let Err(e) = crate::remote_mirror::prune_remote_cache_dir(
            &self.state_dir.join("remote-cache"),
            crate::remote_mirror::MAX_REMOTE_CACHE_TOTAL_BYTES,
        ) {
            log::warn!("remote cache prune failed: {e}");
        }
        Ok(StoreMaintenanceReport {
            db,
            removed_input_files,
            freed_input_bytes,
            removed_legacy_event_files,
            removed_stale_tmp_files,
        })
    }

    /// Read and delete every spool file; malformed lines are reported in the
    /// returned error list (never silently dropped).
    pub fn drain_spool(&self) -> (Vec<EmitRequest>, Vec<String>) {
        let mut reqs = Vec::new();
        let mut errors = Vec::new();
        let entries = match fs::read_dir(self.spool_dir()) {
            Ok(e) => e,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return (reqs, errors),
            Err(e) => {
                errors.push(format!("read spool dir: {e}"));
                return (reqs, errors);
            }
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) != Some("jsonl") {
                continue;
            }
            match File::open(&path) {
                Ok(f) => {
                    for (i, line) in BufReader::new(f).lines().enumerate() {
                        match line {
                            Ok(l) if l.trim().is_empty() => {}
                            Ok(l) => match serde_json::from_str::<EmitRequest>(&l) {
                                Ok(r) => reqs.push(r),
                                Err(e) => errors.push(format!("{}:{}: {e}", path.display(), i + 1)),
                            },
                            Err(e) => errors.push(format!("{}: {e}", path.display())),
                        }
                    }
                    if let Err(e) = fs::remove_file(&path) {
                        errors.push(format!("remove {}: {e}", path.display()));
                    }
                }
                Err(e) => errors.push(format!("open {}: {e}", path.display())),
            }
        }
        (reqs, errors)
    }
}

fn collect_legacy_dir_snapshots(dir: &Path) -> Vec<(String, TmuxBackupSnapshot)> {
    if !dir.is_dir() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut seen_ts = std::collections::HashSet::new();
    if let Ok(mut summaries) = list_snapshots(dir) {
        summaries.sort_by_key(|s| s.created_ms);
        for s in summaries {
            if let Ok(snap) = load_snapshot_file(&s.path) {
                seen_ts.insert(snap.created_ms);
                out.push((s.file_name, snap));
            }
        }
    }
    let latest_path = dir.join("latest.json");
    if latest_path.is_file() {
        if let Ok(snap) = load_snapshot_file(&latest_path) {
            if !seen_ts.contains(&snap.created_ms) {
                let fname = format!("snapshot-{}.json", snap.created_ms);
                out.push((fname, snap));
            }
        }
    }
    out
}

fn file_mtime_ms(meta: &fs::Metadata) -> Option<u64> {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// Remove old `<state_dir>/inputs/` files older than `max_age_ms` and trim excess over
/// `max_total_bytes` (oldest first), while NEVER deleting files modified within the last hour.
pub fn cleanup_old_inputs(
    state_dir: &Path,
    now_ms: u64,
    max_age_ms: u64,
    max_total_bytes: u64,
) -> io::Result<(usize, u64)> {
    let inputs_dir = state_dir.join("inputs");
    let entries = match fs::read_dir(&inputs_dir) {
        Ok(e) => e,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok((0, 0)),
        Err(e) => return Err(e),
    };
    let protect_after_ms = now_ms.saturating_sub(ONE_HOUR_MS);
    let age_cutoff_ms = now_ms.saturating_sub(max_age_ms);

    let mut files: Vec<(PathBuf, u64, u64)> = Vec::new();
    for entry in entries.flatten() {
        let p = entry.path();
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let mtime = file_mtime_ms(&meta).unwrap_or(now_ms);
        files.push((p, meta.len(), mtime));
    }

    let mut removed_count = 0usize;
    let mut freed_bytes = 0u64;
    let mut kept = Vec::with_capacity(files.len());
    let mut total_bytes = 0u64;

    for (p, len, mtime) in files {
        if mtime < protect_after_ms && mtime < age_cutoff_ms && fs::remove_file(&p).is_ok() {
            removed_count += 1;
            freed_bytes = freed_bytes.saturating_add(len);
        } else {
            total_bytes = total_bytes.saturating_add(len);
            kept.push((p, len, mtime));
        }
    }

    if total_bytes > max_total_bytes {
        // Oldest first among eligible (>1h old) files.
        kept.sort_by_key(|a| a.2);
        for (p, len, mtime) in kept {
            if total_bytes <= max_total_bytes {
                break;
            }
            if mtime < protect_after_ms && fs::remove_file(&p).is_ok() {
                total_bytes = total_bytes.saturating_sub(len);
                removed_count += 1;
                freed_bytes = freed_bytes.saturating_add(len);
            }
        }
    }

    Ok((removed_count, freed_bytes))
}

fn cleanup_old_legacy_event_files(
    events_dir: &Path,
    now_ms: u64,
    max_age_ms: u64,
) -> io::Result<usize> {
    let entries = match fs::read_dir(events_dir) {
        Ok(e) => e,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(e),
    };
    let cutoff = now_ms.saturating_sub(max_age_ms);
    let mut removed = 0usize;
    for entry in entries.flatten() {
        let p = entry.path();
        if p.extension().and_then(|s| s.to_str()) != Some("jsonl") {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if meta.is_file()
            && file_mtime_ms(&meta).is_some_and(|m| m < cutoff)
            && fs::remove_file(&p).is_ok()
        {
            removed += 1;
        }
    }
    Ok(removed)
}

fn cleanup_stale_state_tmp(state_dir: &Path, now_ms: u64) -> io::Result<usize> {
    let entries = match fs::read_dir(state_dir) {
        Ok(e) => e,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(e),
    };
    let protect_after = now_ms.saturating_sub(ONE_HOUR_MS);
    let mut removed = 0usize;
    for entry in entries.flatten() {
        let p = entry.path();
        let Some(name) = p.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name.starts_with("state.tmp-") {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let old = file_mtime_ms(&meta).is_some_and(|m| m < protect_after);
        if meta.is_file() && (meta.len() == 0 || old) && fs::remove_file(&p).is_ok() {
            removed += 1;
        }
    }
    Ok(removed)
}

fn atomic_write_with_mode(path: &Path, bytes: &[u8], mode: Option<u32>) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension(format!(
        "tmp-{}-{}",
        std::process::id(),
        TMP_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    {
        #[cfg(unix)]
        let mut f = if let Some(m) = mode {
            use std::os::unix::fs::OpenOptionsExt;
            OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(m)
                .open(&tmp)?
        } else {
            File::create(&tmp)?
        };
        #[cfg(not(unix))]
        let mut f = {
            let _ = mode;
            File::create(&tmp)?
        };
        f.write_all(bytes)?;
        f.sync_all()?;
    }
    fs::rename(&tmp, path)
}

/// tmp + rename in the same directory.
pub fn atomic_write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    atomic_write_with_mode(path, bytes, None)
}

pub fn append_json_line<T: Serialize>(path: &Path, value: &T) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut line =
        serde_json::to_string(value).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    line.push('\n');
    let mut f = OpenOptions::new().create(true).append(true).open(path)?;
    f.write_all(line.as_bytes())
}

/// Write a file with mode 0600 from creation.
pub fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        atomic_write_with_mode(path, bytes, Some(0o600))?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))
    }
    #[cfg(not(unix))]
    {
        atomic_write_with_mode(path, bytes, None)
    }
}

/// `YYYY-MM-DD` (UTC) for a Unix-ms timestamp (Howard Hinnant's civil algorithm).
pub fn civil_date(ts_ms: u64) -> String {
    let days = (ts_ms / 86_400_000) as i64;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use starfane_proto::AgentKind;
    use starfane_tmux::{
        save_snapshot_to_dir, SavedPane, SavedSession, SavedWindow, BACKUP_VERSION,
    };
    use std::time::{Duration, SystemTime};

    fn tmp_dir(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "starfane-store-{tag}-{}",
            starfane_proto::id::new_id("T")
        ))
    }

    fn set_mtime(path: &Path, age_ms: u64) {
        let ts = SystemTime::now()
            .checked_sub(Duration::from_millis(age_ms))
            .unwrap_or(UNIX_EPOCH);
        let times = fs::FileTimes::new().set_modified(ts);
        File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_times(times)
            .unwrap();
    }

    #[test]
    fn civil_dates() {
        assert_eq!(civil_date(0), "1970-01-01");
        assert_eq!(civil_date(951_782_400_000), "2000-02-29");
        assert_eq!(civil_date(1_763_596_800_000), "2025-11-20");
    }

    #[test]
    fn snapshot_and_spool_roundtrip() {
        let dir = tmp_dir("spool");
        let store = Store::new(dir.clone());
        store.ensure_dirs().unwrap();
        assert!(store.db_path().is_file());
        assert!(store
            .load_snapshot::<serde_json::Value>()
            .unwrap()
            .is_none());
        store.save_snapshot(&serde_json::json!({"a": 1})).unwrap();
        let v: serde_json::Value = store.load_snapshot().unwrap().unwrap();
        assert_eq!(v["a"], 1);
        let req = EmitRequest {
            v: 1,
            agent: AgentKind::Codex,
            custom_agent: None,
            hook_event: Some("Stop".into()),
            payload: serde_json::json!({"session_id": "s"}),
            env: Default::default(),
            recv_ts_ms: 1,
        };
        let spool = store.spool_dir().join("1-1.jsonl");
        append_json_line(&spool, &req).unwrap();
        fs::write(store.spool_dir().join("2-2.jsonl"), "not json\n").unwrap();
        let (reqs, errs) = store.drain_spool();
        assert_eq!(reqs.len(), 1);
        assert_eq!(errs.len(), 1);
        assert!(fs::read_dir(store.spool_dir()).unwrap().next().is_none());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn legacy_json_audit_and_tmux_backups_migrate_idempotently() {
        let dir = tmp_dir("migrate");
        fs::create_dir_all(dir.join("tmux-backups/hosts/mac-xiling")).unwrap();

        // Legacy state.json + audit.jsonl + local & remote tmux-backups.
        let mut legacy_state = State::default();
        legacy_state
            .host_display_names
            .insert(starfane_proto::HostId::new("mac-xiling"), "Xiling".into());
        fs::write(
            dir.join("state.json"),
            serde_json::to_string(&legacy_state.persistent_snapshot()).unwrap(),
        )
        .unwrap();

        fs::write(
            dir.join("audit.jsonl"),
            "{\"ts_ms\":1000,\"source\":\"web\",\"entry\":{\"session_id\":\"s1\"}}\nbad line\n",
        )
        .unwrap();

        let mk_snap = |ts: u64, name: &str| TmuxBackupSnapshot {
            v: BACKUP_VERSION,
            created_ms: ts,
            active_session: Some(name.into()),
            sessions: vec![SavedSession {
                name: name.into(),
                active_window_index: 0,
                windows: vec![SavedWindow {
                    index: 0,
                    name: "w".into(),
                    layout: "".into(),
                    active: true,
                    panes: vec![SavedPane {
                        index: 0,
                        cwd: "/tmp".into(),
                        command: "claude".into(),
                        active: true,
                        agent: Some(AgentKind::Claude),
                        resume_id: Some("res-1".into()),
                        model: None,
                        effort: None,
                        suspended: false,
                    }],
                }],
            }],
            zellij_sessions: Vec::new(),
        };
        save_snapshot_to_dir(&dir.join("tmux-backups"), &mk_snap(100, "loc"), 5, true).unwrap();
        save_snapshot_to_dir(
            &dir.join("tmux-backups/hosts/mac-xiling"),
            &mk_snap(200, "rem"),
            5,
            true,
        )
        .unwrap();

        let store = Store::new(dir.clone());
        store.ensure_dirs().unwrap();
        let st = store.load_state().unwrap().expect("migrated state");
        assert_eq!(
            st.host_display_names[&starfane_proto::HostId::new("mac-xiling")],
            "Xiling"
        );
        store.migrate_legacy_audit_if_needed().unwrap();
        store.migrate_legacy_tmux_backups_if_needed(5).unwrap();
        // Idempotent second call + original JSON files remain untouched on disk.
        store.migrate_legacy_audit_if_needed().unwrap();
        store.migrate_legacy_tmux_backups_if_needed(5).unwrap();
        assert!(dir.join("state.json").is_file());
        assert!(dir.join("audit.jsonl").is_file());

        let local_list = store.list_tmux_snapshots("local").unwrap();
        let remote_list = store.list_tmux_snapshots("mac-xiling").unwrap();
        assert_eq!(local_list.len(), 1);
        assert_eq!(remote_list.len(), 1);
        assert_eq!(local_list[0].created_ms, 100);
        assert_eq!(remote_list[0].created_ms, 200);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn cleanup_old_inputs_respects_ttl_cap_and_recent_1h_guard() {
        let dir = tmp_dir("inputs-clean");
        let inputs = dir.join("inputs");
        fs::create_dir_all(&inputs).unwrap();

        let expired = inputs.join("img-expired.png");
        let older_over_cap = inputs.join("img-old-cap.png");
        let newer_over_cap = inputs.join("img-new-cap.png");
        let recent_big = inputs.join("img-recent-protected.png");

        fs::write(&expired, vec![1u8; 100]).unwrap();
        fs::write(&older_over_cap, vec![2u8; 120]).unwrap();
        fs::write(&newer_over_cap, vec![3u8; 80]).unwrap();
        fs::write(&recent_big, vec![4u8; 90]).unwrap();

        let now_ms = file_mtime_ms(&fs::metadata(&recent_big).unwrap()).unwrap_or(0) + 1_000;
        set_mtime(&expired, 15 * DAY_MS);
        set_mtime(&older_over_cap, 3 * ONE_HOUR_MS);
        set_mtime(&newer_over_cap, 2 * ONE_HOUR_MS);
        set_mtime(&recent_big, 5 * 60_000);

        let (removed, freed) = cleanup_old_inputs(&dir, now_ms, INPUTS_MAX_AGE_MS, 180).unwrap();
        // expired (100B, >14d) removed first; remaining=290 > 180 -> older_over_cap (120B) removed -> remaining=170 <= 180.
        assert_eq!(removed, 2);
        assert_eq!(freed, 220);
        assert!(!expired.exists());
        assert!(!older_over_cap.exists());
        assert!(newer_over_cap.exists());
        assert!(recent_big.exists());

        // Even if cap were 10 bytes, <1h file must NEVER be deleted.
        let (removed2, _) = cleanup_old_inputs(&dir, now_ms, INPUTS_MAX_AGE_MS, 10).unwrap();
        assert_eq!(removed2, 1);
        assert!(!newer_over_cap.exists());
        assert!(recent_big.exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn maybe_passive_wal_checkpoint_respects_size_and_interval_throttle() {
        let dir = tmp_dir("wal-ckpt");
        let store = Store::new(dir.clone());
        store.ensure_dirs().unwrap();
        let mut wal_os = store.db_path().as_os_str().to_os_string();
        wal_os.push("-wal");
        let wal_path = PathBuf::from(wal_os);

        // First call at t=1000 with threshold above the initial schema WAL does not checkpoint
        // but records the check timestamp.
        let init_wal_len = fs::metadata(&wal_path).map(|m| m.len()).unwrap_or(0);
        let high_threshold = init_wal_len.max(WAL_PASSIVE_CHECKPOINT_BYTES);
        assert!(!store.maybe_passive_wal_checkpoint_at(1_000, high_threshold, 5 * 60_000));
        // Within throttle interval (<5 min), skipped even if threshold lowered to 0.
        assert!(!store.maybe_passive_wal_checkpoint_at(1_000 + 60_000, 0, 5 * 60_000));

        // Write a non-empty WAL directly via SqliteDb (bypassing wall-clock checkpoint),
        // then trigger past the 5-minute virtual throttle interval.
        let ev = starfane_proto::NormalizedEvent {
            v: 1,
            id: starfane_proto::EventId::new("ev-wal-1"),
            ts_ms: 1_000,
            agent: AgentKind::Claude,
            custom_agent: None,
            kind: starfane_proto::EventKind::TurnComplete,
            confidence: starfane_proto::Confidence::Exact,
            session_id: starfane_proto::SessionId::new("s1"),
            subagent_id: None,
            pane: Some(starfane_proto::PaneId::new("%1")),
            cwd: Some("/tmp".into()),
            model: None,
            native_event: "Stop".into(),
            transcript_path: None,
            bind_token: None,
            detail: starfane_proto::EventDetail {
                last_message: Some("x".repeat(4096)),
                ..Default::default()
            },
        };
        store.db().unwrap().append_event(&ev).unwrap();
        let wal_len = fs::metadata(&wal_path).map(|m| m.len()).unwrap_or(0);
        if wal_len > 0 {
            assert!(store.maybe_passive_wal_checkpoint_at(
                1_000 + 5 * 60_000,
                wal_len.saturating_sub(1),
                5 * 60_000
            ));
        }
        fs::remove_dir_all(dir).unwrap();
    }
}
