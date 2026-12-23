//! AGY SSD Write-Amplification Guard & DB Size Monitor:
//!
//! 1. **Disk-Burn Guard (`LogProgress` O(N²) detector)**:
//!    Watches active AGY sessions' `~/.gemini/antigravity-cli/brain/<conv_id>/.system_generated/tasks/task-*.log`
//!    files across `local` and online SSH hosts (throttled, near-zero IO).
//!    When a `task-*.log` file is `>= 2 MiB` and its `mtime` advances across two consecutive
//!    samples within 30s (signature of `agy`'s full-file truncate-and-rewrite loop), emits a
//!    `DiskBurnAlert` to Web UI (`StateSnapshot` + SSE `disk_alerts`) and routes a cooldown-gated
//!    alert through `Core::notify` (Feishu / Slack / Discord). Never auto-kills processes.
//!
//! 2. **AGY DB+WAL Size Tracker & On-Demand Safe Compact**:
//!    Stats `<conv_id>.db` + `<conv_id>.db-wal` for active/suspended AGY sessions in memory
//!    (zero `starfane.db` writes) so Web UI can show a subtle size warning pill (`>= 100 MiB`)
//!    and allow one-click safe `agy conversations compact --yes <conv_id>` when idle/suspended.

use super::{lock, Core, LOCAL_HOST_ID};
use crate::notice::{Notice, NoticeKind};
use starfane_proto::{
    id, AgentKind, ApiError, DaemonEvent, DiskBurnAlert, ErrorCode, HostId, HostKind, HostStatus,
    SessionId, SessionRecord, SessionState,
};
use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Minimum `task-*.log` size (2 MiB) to treat repeated rewrites as a disk-burn hazard.
pub(crate) const MIN_BURN_FILE_BYTES: u64 = 2 * 1024 * 1024;
/// Maximum interval between consecutive `mtime` advances to count as sustained rewriting.
const REWRITE_WINDOW_MS: u64 = 30_000;
/// Grace period after the last observed rewrite before auto-clearing an alert.
const ALERT_STALE_MS: u64 = 35_000;
/// Cooldown before re-sending an IM notification for the same alert ID (5 minutes).
const IM_NOTIFY_COOLDOWN_MS: u64 = 5 * 60 * 1000;
/// Snooze window when the user explicitly clicks Dismiss in Web UI (15 minutes).
const USER_SNOOZE_MS: u64 = 15 * 60 * 1000;
/// Minimum interval between local disk-guard sweeps.
const LOCAL_SWEEP_INTERVAL_MS: u64 = 8_000;
/// Minimum interval between remote SSH disk-guard sweeps per host.
const REMOTE_SWEEP_INTERVAL_MS: u64 = 15_000;
/// Bucket granularity (1 MiB) for suppressing noisy SSE broadcasts on minor `.db` growth.
const DB_SIZE_BUCKET_BYTES: u64 = 1024 * 1024;

#[derive(Debug, Clone)]
pub struct TaskLogObservation {
    pub conv_id: String,
    pub session_id: Option<SessionId>,
    pub session_label: String,
    pub file_path: String,
    pub file_name: String,
    pub size_bytes: u64,
    /// Monotonic file modification timestamp in nanoseconds (or `secs * 1e9` from remote stat).
    pub mtime_ns: u64,
}

#[derive(Debug, Clone, Default)]
pub struct RemoteAgyDiskProbe {
    pub db_sizes_by_conv: HashMap<String, u64>,
    pub task_logs: Vec<TaskLogObservation>,
}

#[derive(Debug, Clone)]
struct TrackedTaskLog {
    last_size_bytes: u64,
    last_mtime_ns: u64,
    last_change_ms: u64,
    last_seen_ms: u64,
    consecutive_rewrites: u32,
    first_burn_ms: u64,
    estimated_write_bps: u64,
}

#[derive(Debug, Default)]
pub(crate) struct DiskGuardState {
    tracked: HashMap<String, TrackedTaskLog>,
    active_by_host: HashMap<String, Vec<DiskBurnAlert>>,
    agy_db_sizes: BTreeMap<SessionId, u64>,
    last_notified_ms: HashMap<String, u64>,
    snoozed_until_ms: HashMap<String, u64>,
    last_local_sweep_ms: u64,
    last_remote_sweep_ms: HashMap<HostId, u64>,
}

impl DiskGuardState {
    pub(crate) fn snapshot_alerts(&self) -> Vec<DiskBurnAlert> {
        let mut out: Vec<DiskBurnAlert> = self
            .active_by_host
            .values()
            .flat_map(|v| v.iter().cloned())
            .collect();
        out.sort_by(|a, b| {
            b.estimated_write_bps
                .cmp(&a.estimated_write_bps)
                .then_with(|| b.file_size_bytes.cmp(&a.file_size_bytes))
                .then_with(|| a.id.cmp(&b.id))
        });
        out
    }

    pub(crate) fn snapshot_db_sizes(&self) -> BTreeMap<SessionId, u64> {
        self.agy_db_sizes.clone()
    }

    pub(crate) fn dismiss(&mut self, alert_id: &str, now_ms: u64) -> bool {
        let until = now_ms.saturating_add(USER_SNOOZE_MS);
        self.snoozed_until_ms.insert(alert_id.to_string(), until);
        let mut removed = false;
        for list in self.active_by_host.values_mut() {
            let before = list.len();
            list.retain(|a| a.id != alert_id);
            if list.len() != before {
                removed = true;
            }
        }
        removed
    }

    /// Update tracked task logs for one host and return `(newly_notify_alerts, snapshot_changed)`.
    pub(crate) fn ingest_host_observations(
        &mut self,
        host_id: &str,
        host_display_name: &str,
        observations: &[TaskLogObservation],
        db_updates: &[(SessionId, u64)],
        live_host_session_ids: &[SessionId],
        now_ms: u64,
    ) -> (Vec<DiskBurnAlert>, bool) {
        let prev_alerts = self.snapshot_alerts();
        let prev_db_buckets = Self::bucketize_db_sizes(&self.agy_db_sizes);

        // Update DB sizes for this host's sessions (prune ended sessions on this host).
        let live_set: std::collections::HashSet<&SessionId> =
            live_host_session_ids.iter().collect();
        let host_prefix = format!("{host_id}:");
        self.agy_db_sizes.retain(|sid, _| {
            let belongs = if host_id == LOCAL_HOST_ID {
                !sid.as_str().contains(':')
            } else {
                sid.as_str().starts_with(&host_prefix)
            };
            !belongs || live_set.contains(sid)
        });
        for (sid, bytes) in db_updates {
            if *bytes > 0 {
                self.agy_db_sizes.insert(sid.clone(), *bytes);
            }
        }

        // Purge expired snoozes.
        self.snoozed_until_ms.retain(|_, until| *until > now_ms);

        let mut next_host_alerts: Vec<DiskBurnAlert> = Vec::new();
        let mut notify_alerts: Vec<DiskBurnAlert> = Vec::new();
        let mut seen_keys: std::collections::HashSet<String> = std::collections::HashSet::new();

        for obs in observations {
            if obs.size_bytes < MIN_BURN_FILE_BYTES {
                continue;
            }
            let alert_id = format!("{host_id}:{}:{}", obs.conv_id, obs.file_name);
            seen_keys.insert(alert_id.clone());

            let entry = self
                .tracked
                .entry(alert_id.clone())
                .or_insert(TrackedTaskLog {
                    last_size_bytes: obs.size_bytes,
                    last_mtime_ns: obs.mtime_ns,
                    last_change_ms: now_ms,
                    last_seen_ms: now_ms,
                    consecutive_rewrites: 0,
                    first_burn_ms: 0,
                    estimated_write_bps: 0,
                });

            let changed =
                obs.mtime_ns > entry.last_mtime_ns || obs.size_bytes != entry.last_size_bytes;
            if changed {
                let dt_ms = now_ms.saturating_sub(entry.last_change_ms);
                if dt_ms <= REWRITE_WINDOW_MS {
                    entry.consecutive_rewrites = entry.consecutive_rewrites.saturating_add(1);
                    let dt_secs = (dt_ms as f64 / 1000.0).max(1.0);
                    // `agy` LogProgress rewrites the entire file on each progress flush.
                    entry.estimated_write_bps = (obs.size_bytes as f64 / dt_secs).round() as u64;
                    if entry.consecutive_rewrites >= 2 && entry.first_burn_ms == 0 {
                        entry.first_burn_ms = now_ms;
                    }
                } else {
                    entry.consecutive_rewrites = 1;
                    entry.first_burn_ms = 0;
                    entry.estimated_write_bps = obs.size_bytes;
                }
                entry.last_size_bytes = obs.size_bytes;
                entry.last_mtime_ns = obs.mtime_ns;
                entry.last_change_ms = now_ms;
            } else if now_ms.saturating_sub(entry.last_change_ms) > ALERT_STALE_MS {
                entry.consecutive_rewrites = 0;
                entry.first_burn_ms = 0;
                entry.estimated_write_bps = 0;
            }
            entry.last_seen_ms = now_ms;

            let snoozed = self
                .snoozed_until_ms
                .get(&alert_id)
                .is_some_and(|until| *until > now_ms);
            if !snoozed
                && entry.consecutive_rewrites >= 2
                && now_ms.saturating_sub(entry.last_change_ms) <= ALERT_STALE_MS
            {
                let alert = DiskBurnAlert {
                    id: alert_id.clone(),
                    host_id: host_id.to_string(),
                    host_display_name: host_display_name.to_string(),
                    session_id: obs.session_id.clone(),
                    session_label: obs.session_label.clone(),
                    file_path: obs.file_path.clone(),
                    file_name: obs.file_name.clone(),
                    file_size_bytes: obs.size_bytes,
                    estimated_write_bps: entry.estimated_write_bps.max(obs.size_bytes / 15),
                    consecutive_rewrites: entry.consecutive_rewrites,
                    first_seen_ms: if entry.first_burn_ms > 0 {
                        entry.first_burn_ms
                    } else {
                        now_ms
                    },
                    updated_ms: now_ms,
                };
                let should_notify = self
                    .last_notified_ms
                    .get(&alert_id)
                    .is_none_or(|t| now_ms.saturating_sub(*t) >= IM_NOTIFY_COOLDOWN_MS);
                if should_notify {
                    self.last_notified_ms.insert(alert_id, now_ms);
                    notify_alerts.push(alert.clone());
                }
                next_host_alerts.push(alert);
            }
        }

        // Prune stale tracked entries for this host.
        let key_prefix = format!("{host_id}:");
        self.tracked.retain(|k, v| {
            !k.starts_with(&key_prefix)
                || seen_keys.contains(k)
                || now_ms.saturating_sub(v.last_seen_ms) <= ALERT_STALE_MS * 2
        });

        if next_host_alerts.is_empty() {
            self.active_by_host.remove(host_id);
        } else {
            self.active_by_host
                .insert(host_id.to_string(), next_host_alerts);
        }

        let next_alerts = self.snapshot_alerts();
        let next_db_buckets = Self::bucketize_db_sizes(&self.agy_db_sizes);
        let changed = prev_alerts != next_alerts || prev_db_buckets != next_db_buckets;
        (notify_alerts, changed)
    }

    fn bucketize_db_sizes(map: &BTreeMap<SessionId, u64>) -> BTreeMap<SessionId, u64> {
        map.iter()
            .map(|(k, v)| (k.clone(), v / DB_SIZE_BUCKET_BYTES))
            .collect()
    }
}

pub(crate) fn is_valid_agy_conv_id(conv_id: &str) -> bool {
    let t = conv_id.trim();
    !t.is_empty()
        && t.len() <= 128
        && !t.contains('/')
        && !t.contains("..")
        && t.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

pub(crate) fn agy_conv_id_for_session(s: &SessionRecord) -> Option<String> {
    if s.agent != AgentKind::Agy || s.custom_agent.is_some() {
        return None;
    }
    if let Some(rid) = s
        .resume_id
        .as_deref()
        .map(str::trim)
        .filter(|v| is_valid_agy_conv_id(v))
    {
        return Some(rid.to_string());
    }
    let raw_sid = s
        .session_id
        .as_str()
        .rsplit_once(':')
        .map(|(_, r)| r)
        .unwrap_or(s.session_id.as_str());
    if !raw_sid.starts_with("tmux-")
        && !raw_sid.starts_with("zellij-")
        && !raw_sid.contains('/')
        && is_valid_agy_conv_id(raw_sid)
    {
        return Some(raw_sid.to_string());
    }
    None
}

fn agy_session_display_label(s: &SessionRecord) -> String {
    s.tmux_label
        .as_deref()
        .or(s.tmux_target.as_deref())
        .or(s.cwd.as_deref())
        .unwrap_or(s.session_id.as_str())
        .to_string()
}

fn file_mtime_ns(meta: &std::fs::Metadata) -> u64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos().min(u128::from(u64::MAX)) as u64)
        .unwrap_or(0)
}

fn stat_local_agy_db_bytes(home: &Path, conv_id: &str) -> Option<u64> {
    if !is_valid_agy_conv_id(conv_id) {
        return None;
    }
    let dir = home.join(".gemini/antigravity-cli/conversations");
    let db = dir.join(format!("{conv_id}.db"));
    let db_len = std::fs::metadata(&db).ok()?.len();
    let wal_len = std::fs::metadata(dir.join(format!("{conv_id}.db-wal")))
        .map(|m| m.len())
        .unwrap_or(0);
    Some(db_len.saturating_add(wal_len))
}

#[derive(Debug, Clone)]
struct AgySessionScanTarget {
    session_id: SessionId,
    conv_id: String,
    label: String,
    active: bool,
}

fn scan_local_agy_disk(
    home: &Path,
    targets: &[AgySessionScanTarget],
    now_ms: u64,
) -> (Vec<TaskLogObservation>, Vec<(SessionId, u64)>) {
    let mut db_updates = Vec::new();
    let mut by_conv: HashMap<&str, &AgySessionScanTarget> = HashMap::new();
    for t in targets {
        by_conv.insert(t.conv_id.as_str(), t);
        if let Some(bytes) = stat_local_agy_db_bytes(home, &t.conv_id) {
            db_updates.push((t.session_id.clone(), bytes));
        }
    }

    let mut observations = Vec::new();
    let mut scanned_convs: std::collections::HashSet<String> = std::collections::HashSet::new();
    let brain_root = home.join(".gemini/antigravity-cli/brain");

    let inspect_conv_tasks =
        |conv_id: &str, sess: Option<&AgySessionScanTarget>, out: &mut Vec<TaskLogObservation>| {
            let tasks_dir = brain_root.join(conv_id).join(".system_generated/tasks");
            let Ok(rd) = std::fs::read_dir(&tasks_dir) else {
                return;
            };
            for entry in rd.flatten() {
                let fname = entry.file_name();
                let Some(fname_str) = fname.to_str() else {
                    continue;
                };
                if !fname_str.starts_with("task-") || !fname_str.ends_with(".log") {
                    continue;
                }
                let Ok(meta) = entry.metadata() else {
                    continue;
                };
                if !meta.is_file() || meta.len() < MIN_BURN_FILE_BYTES {
                    continue;
                }
                let mtime_ns = file_mtime_ns(&meta);
                let age_ms = now_ms.saturating_sub(mtime_ns / 1_000_000);
                if age_ms > 120_000 {
                    continue;
                }
                out.push(TaskLogObservation {
                    conv_id: conv_id.to_string(),
                    session_id: sess.map(|s| s.session_id.clone()),
                    session_label: sess
                        .map(|s| s.label.clone())
                        .unwrap_or_else(|| format!("agy-{}", &conv_id[..conv_id.len().min(8)])),
                    file_path: entry.path().to_string_lossy().into_owned(),
                    file_name: fname_str.to_string(),
                    size_bytes: meta.len(),
                    mtime_ns,
                });
            }
        };

    // 1. Direct stat of every active (non-suspended) AGY session's tasks directory.
    for t in targets.iter().filter(|t| t.active) {
        if scanned_convs.insert(t.conv_id.clone()) {
            inspect_conv_tasks(&t.conv_id, Some(t), &mut observations);
        }
    }

    // 2. Lightweight fallback: inspect recently modified brain/<conv_id> dirs (e.g. subagents or
    //    unbound AGY runs) modified within the last 2 minutes.
    if let Ok(rd) = std::fs::read_dir(&brain_root) {
        let cutoff = SystemTime::now()
            .checked_sub(Duration::from_secs(120))
            .unwrap_or(UNIX_EPOCH);
        for entry in rd.flatten() {
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if !meta.is_dir() {
                continue;
            }
            let modified_recent = meta.modified().is_ok_and(|m| m >= cutoff);
            let name = entry.file_name();
            let Some(cid) = name.to_str() else {
                continue;
            };
            if !modified_recent || !is_valid_agy_conv_id(cid) {
                continue;
            }
            if scanned_convs.insert(cid.to_string()) {
                inspect_conv_tasks(cid, by_conv.get(cid).copied(), &mut observations);
            }
        }
    }

    (observations, db_updates)
}

/// Parse stdout from `SshMuxNodeProvider::probe_agy_disk_health`:
/// - `DB\t<conv_id>\t<total_bytes>`
/// - `TASK\t<conv_id>\t<file_name>\t<size_bytes>\t<mtime_secs>\t<file_path>`
pub(crate) fn parse_remote_agy_disk_probe(stdout: &str) -> RemoteAgyDiskProbe {
    let mut out = RemoteAgyDiskProbe::default();
    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let cols: Vec<&str> = trimmed.split('\t').collect();
        match cols.first().copied() {
            Some("DB") if cols.len() >= 3 => {
                let conv_id = cols[1].trim();
                if is_valid_agy_conv_id(conv_id) {
                    if let Ok(bytes) = cols[2].trim().parse::<u64>() {
                        if bytes > 0 {
                            out.db_sizes_by_conv.insert(conv_id.to_string(), bytes);
                        }
                    }
                }
            }
            Some("TASK") if cols.len() >= 6 => {
                let conv_id = cols[1].trim();
                let file_name = cols[2].trim();
                let size_bytes = cols[3].trim().parse::<u64>().ok();
                let mtime_secs = cols[4].trim().parse::<u64>().ok();
                let file_path = cols[5].trim();
                if is_valid_agy_conv_id(conv_id)
                    && file_name.starts_with("task-")
                    && file_name.ends_with(".log")
                    && !file_path.is_empty()
                {
                    if let (Some(sz), Some(mt)) = (size_bytes, mtime_secs) {
                        out.task_logs.push(TaskLogObservation {
                            conv_id: conv_id.to_string(),
                            session_id: None,
                            session_label: format!("agy-{}", &conv_id[..conv_id.len().min(8)]),
                            file_path: file_path.to_string(),
                            file_name: file_name.to_string(),
                            size_bytes: sz,
                            mtime_ns: mt.saturating_mul(1_000_000_000),
                        });
                    }
                }
            }
            _ => {}
        }
    }
    out
}

fn fmt_mib(bytes: u64) -> String {
    format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
}

/// Result returned by `Core::compact_agy_session_db`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct CompactAgyDbResult {
    pub session_id: SessionId,
    pub host_id: String,
    pub conversation_id: String,
    pub before_bytes: u64,
    pub after_bytes: u64,
    pub saved_bytes: u64,
    pub output: String,
    #[serde(default)]
    pub resumed: bool,
}

/// Detect when `agy conversations compact` exited 0 without actually compacting because another
/// live `agy` process held `<conv_id>.db` open.
pub(crate) fn is_agy_compact_lock_skip(
    combined: &str,
    before_bytes: u64,
    saved_bytes: u64,
) -> bool {
    if combined.contains("open in another process") {
        return true;
    }
    saved_bytes == 0
        && before_bytes >= 64 * 1024 * 1024
        && (combined.contains("Skipping") || combined.contains("No conversations to compact"))
}

/// Return `true` if `~/.gemini/antigravity-cli/presence/<conv_id>.lock` is actively flock-held
/// by a live process (`agy` leaves 0-byte `.lock` files on disk after exit, releasing `flock`).
fn is_local_agy_presence_lock_held(home: &Path, conv_id: &str) -> bool {
    is_valid_agy_conv_id(conv_id) && super::metrics::has_live_agy_presence_lock(home, conv_id)
}

async fn wait_for_local_agy_lock_release(home: &Path, conv_id: &str, timeout: Duration) {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if !is_local_agy_presence_lock_held(home, conv_id) {
            return;
        }
        if tokio::time::Instant::now() >= deadline {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

impl Core {
    pub(crate) fn disk_alerts_snapshot(&self) -> (Vec<DiskBurnAlert>, BTreeMap<SessionId, u64>) {
        let g = lock(&self.inner.disk_guard);
        (g.snapshot_alerts(), g.snapshot_db_sizes())
    }

    pub fn dismiss_disk_alert(&self, alert_id: &str) -> bool {
        let now_ms = id::now_ms();
        let (removed, alerts, agy_db_sizes) = {
            let mut g = lock(&self.inner.disk_guard);
            let removed = g.dismiss(alert_id, now_ms);
            (removed, g.snapshot_alerts(), g.snapshot_db_sizes())
        };
        if removed {
            self.publish(|seq| DaemonEvent::DiskAlerts {
                seq,
                alerts: alerts.clone(),
                agy_db_sizes: agy_db_sizes.clone(),
            });
        }
        removed
    }

    /// Periodic throttled sweep of AGY `task-*.log` disk-burn hazards and conversation DB sizes
    /// across `local` and online SSH hosts. Never auto-kills sessions.
    pub async fn sweep_agy_disk_guard(&self) {
        let now_ms = id::now_ms();

        // 1. Local host sweep (throttled to every 8s).
        let run_local = {
            let mut g = lock(&self.inner.disk_guard);
            if now_ms.saturating_sub(g.last_local_sweep_ms) >= LOCAL_SWEEP_INTERVAL_MS {
                g.last_local_sweep_ms = now_ms;
                true
            } else {
                false
            }
        };
        if run_local {
            if let Some(home) = self.effective_home_dir() {
                let (targets, live_sids): (Vec<AgySessionScanTarget>, Vec<SessionId>) = {
                    let st = lock(&self.inner.state);
                    let mut tgts = Vec::new();
                    let mut sids = Vec::new();
                    for s in st.sessions.values() {
                        if s.agent != AgentKind::Agy
                            || s.is_subagent
                            || s.state == SessionState::Ended
                            || !s.is_local_host()
                        {
                            continue;
                        }
                        sids.push(s.session_id.clone());
                        if let Some(conv_id) = agy_conv_id_for_session(s) {
                            tgts.push(AgySessionScanTarget {
                                session_id: s.session_id.clone(),
                                conv_id,
                                label: agy_session_display_label(s),
                                active: s.state != SessionState::Suspended,
                            });
                        }
                    }
                    (tgts, sids)
                };
                if let Ok((obs, db_updates)) = tokio::task::spawn_blocking(move || {
                    scan_local_agy_disk(&home, &targets, now_ms)
                })
                .await
                {
                    let host_name = self.host_display_name_for(LOCAL_HOST_ID);
                    self.apply_disk_guard_results(
                        LOCAL_HOST_ID,
                        &host_name,
                        &obs,
                        &db_updates,
                        &live_sids,
                        now_ms,
                    );
                }
            }
        }

        // 2. Remote SSH hosts sweep (throttled to every 15s per host; only hosts with AGY sessions).
        let remote_hosts: Vec<HostId> = self.remote_host_ids();
        for hid in remote_hosts {
            let Some(provider) = self.remote_node(&hid) else {
                continue;
            };
            if provider.kind() != HostKind::Ssh || provider.circuit_status() == HostStatus::Offline
            {
                continue;
            }
            let due = {
                let g = lock(&self.inner.disk_guard);
                g.last_remote_sweep_ms
                    .get(&hid)
                    .is_none_or(|t| now_ms.saturating_sub(*t) >= REMOTE_SWEEP_INTERVAL_MS)
            };
            if !due {
                continue;
            }
            let (targets, live_sids): (Vec<AgySessionScanTarget>, Vec<SessionId>) = {
                let st = lock(&self.inner.state);
                let mut tgts = Vec::new();
                let mut sids = Vec::new();
                for s in st.sessions.values() {
                    if s.agent != AgentKind::Agy
                        || s.is_subagent
                        || s.state == SessionState::Ended
                        || s.effective_host_id() != hid.as_str()
                    {
                        continue;
                    }
                    sids.push(s.session_id.clone());
                    if let Some(conv_id) = agy_conv_id_for_session(s) {
                        tgts.push(AgySessionScanTarget {
                            session_id: s.session_id.clone(),
                            conv_id,
                            label: agy_session_display_label(s),
                            active: s.state != SessionState::Suspended,
                        });
                    }
                }
                (tgts, sids)
            };
            {
                let mut g = lock(&self.inner.disk_guard);
                g.last_remote_sweep_ms.insert(hid.clone(), now_ms);
            }
            if targets.is_empty() {
                continue;
            }
            let conv_ids: Vec<String> = targets.iter().map(|t| t.conv_id.clone()).collect();
            let Ok(probe) = provider.probe_agy_disk_health(&conv_ids).await else {
                continue;
            };
            let by_conv: HashMap<&str, &AgySessionScanTarget> =
                targets.iter().map(|t| (t.conv_id.as_str(), t)).collect();
            let mut db_updates = Vec::new();
            for t in &targets {
                if let Some(&bytes) = probe.db_sizes_by_conv.get(&t.conv_id) {
                    db_updates.push((t.session_id.clone(), bytes));
                }
            }
            let obs: Vec<TaskLogObservation> = probe
                .task_logs
                .into_iter()
                .map(|mut o| {
                    if let Some(t) = by_conv.get(o.conv_id.as_str()) {
                        o.session_id = Some(t.session_id.clone());
                        o.session_label = t.label.clone();
                    }
                    o
                })
                .collect();
            let host_name = self.host_display_name_for(hid.as_str());
            self.apply_disk_guard_results(
                hid.as_str(),
                &host_name,
                &obs,
                &db_updates,
                &live_sids,
                now_ms,
            );
        }
    }

    fn apply_disk_guard_results(
        &self,
        host_id: &str,
        host_display_name: &str,
        obs: &[TaskLogObservation],
        db_updates: &[(SessionId, u64)],
        live_sids: &[SessionId],
        now_ms: u64,
    ) {
        let (notify_alerts, changed, snapshot_alerts, snapshot_dbs) = {
            let mut g = lock(&self.inner.disk_guard);
            let (to_notify, changed) = g.ingest_host_observations(
                host_id,
                host_display_name,
                obs,
                db_updates,
                live_sids,
                now_ms,
            );
            (
                to_notify,
                changed,
                g.snapshot_alerts(),
                g.snapshot_db_sizes(),
            )
        };
        if changed {
            self.publish(|seq| DaemonEvent::DiskAlerts {
                seq,
                alerts: snapshot_alerts,
                agy_db_sizes: snapshot_dbs,
            });
        }
        for alert in notify_alerts {
            let body = format!(
                "检测到 AGY 后台任务日志正在触发 `LogProgress` 全量覆写写放大（仅告警，未自动强杀）：\n\
                 - **主机**：{} (`{}`)\n\
                 - **会话**：{}\n\
                 - **日志文件**：`{}`（当前 **{}**，估算写速约 **~{}/s**，已连续覆写 {} 次）\n\
                 - **建议**：在 Web 控制台点击「休眠止损」释放该会话进程，或终止对应后台大输出命令并重定向日志到 `/tmp/*.log`。",
                alert.host_display_name,
                alert.host_id,
                alert.session_label,
                alert.file_name,
                fmt_mib(alert.file_size_bytes),
                fmt_mib(alert.estimated_write_bps),
                alert.consecutive_rewrites,
            );
            let notice = Notice {
                key: format!(
                    "disk-burn:{}:{}",
                    alert.id.chars().take(28).collect::<String>(),
                    now_ms / IM_NOTIFY_COOLDOWN_MS
                ),
                kind: NoticeKind::Error,
                title: format!(
                    "AGY 磁盘写放大告警 · {} ({})",
                    alert.session_label,
                    fmt_mib(alert.file_size_bytes)
                ),
                body_md: body,
                pipeline_id: None,
                session_id: alert.session_id.clone(),
                review_id: None,
                actions: Vec::new(),
                binding_form: Vec::new(),
                reply_session: None,
                target_chat_override: None,
                interactive_prompt: None,
            };
            self.notify(notice);
        }
    }

    /// Safely run `agy conversations compact --yes <conv_id>` for an idle or suspended AGY session
    /// (local or SSH host), refreshing its tracked `.db`+`.db-wal` size immediately.
    ///
    /// For live `Idle` sessions with an open tmux pane (which still hold SQLite locks), performs
    /// an atomic `suspend -> wait lock release (up to 1.8s) -> compact -> always resume` sequence.
    pub async fn compact_agy_session_db(
        &self,
        session_id: &SessionId,
    ) -> Result<serde_json::Value, ApiError> {
        let (host_id, conv_id, before_bytes, needs_suspend_resume) = {
            let st = lock(&self.inner.state);
            let s = st
                .sessions
                .get(session_id)
                .ok_or_else(|| ApiError::not_found(format!("session {session_id}")))?;
            if s.agent != AgentKind::Agy || s.custom_agent.is_some() {
                return Err(ApiError::bad_request(
                    "only AGY sessions support conversation DB compaction",
                ));
            }
            if s.is_subagent {
                return Err(ApiError::bad_request(
                    "cannot compact a subagent session directly",
                ));
            }
            if s.state == SessionState::Ended {
                return Err(ApiError::bad_request("cannot compact an ended session"));
            }
            if matches!(s.state, SessionState::Working | SessionState::Starting) {
                return Err(ApiError::new(
                    ErrorCode::Conflict,
                    "会话正在运行，请先等待空闲或休眠后再执行压缩",
                ));
            }
            let conv_id = agy_conv_id_for_session(s).ok_or_else(|| {
                ApiError::bad_request("AGY conversation ID unavailable for this session")
            })?;
            let prev = lock(&self.inner.disk_guard)
                .agy_db_sizes
                .get(session_id)
                .copied();
            let needs_suspend_resume = s.state == SessionState::Idle && s.pane.is_some();
            (
                s.effective_host_id().to_string(),
                conv_id,
                prev,
                needs_suspend_resume,
            )
        };

        let mut did_suspend = false;
        if needs_suspend_resume {
            self.suspend_session(session_id, false).await?;
            did_suspend = true;
            if host_id == LOCAL_HOST_ID {
                if let Some(home) = self.effective_home_dir() {
                    wait_for_local_agy_lock_release(&home, &conv_id, Duration::from_millis(1_800))
                        .await;
                }
            } else {
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        }

        let compact_result: Result<(u64, u64, String), ApiError> = if host_id == LOCAL_HOST_ID {
            let agy_bin = self.inner.cfg.agent_bin(AgentKind::Agy);
            let home = self.effective_home_dir();
            let cid = conv_id.clone();
            match tokio::task::spawn_blocking(move || -> Result<(u64, u64, String), ApiError> {
                let before = home
                    .as_deref()
                    .and_then(|h| stat_local_agy_db_bytes(h, &cid))
                    .or(before_bytes)
                    .unwrap_or(0);
                let out = std::process::Command::new(&agy_bin)
                    .args(["conversations", "compact", "--yes", &cid])
                    .output()
                    .map_err(|e| {
                        ApiError::new(
                            ErrorCode::Unavailable,
                            format!("failed to launch `{agy_bin} conversations compact`: {e}"),
                        )
                    })?;
                let combined = format!(
                    "{}{}",
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                )
                .trim()
                .to_string();
                if !out.status.success() {
                    return Err(ApiError::new(
                        ErrorCode::Internal,
                        format!(
                            "agy conversations compact failed (exit {:?}): {combined}",
                            out.status.code()
                        ),
                    ));
                }
                let after = home
                    .as_deref()
                    .and_then(|h| stat_local_agy_db_bytes(h, &cid))
                    .unwrap_or(before);
                let saved = before.saturating_sub(after);
                if is_agy_compact_lock_skip(&combined, before, saved) {
                    return Err(ApiError::new(
                        ErrorCode::Conflict,
                        "AGY 数据库仍被活跃进程占用，压缩未执行",
                    ));
                }
                Ok((before, after, combined))
            })
            .await
            {
                Ok(res) => res,
                Err(e) => Err(ApiError::internal(format!("compact join: {e}"))),
            }
        } else {
            let hid = HostId::new(&host_id);
            match self.remote_node(&hid) {
                Some(provider) => match provider.compact_agy_conversation(&conv_id).await {
                    Ok((before, after, combined)) => {
                        let saved = before.saturating_sub(after);
                        if is_agy_compact_lock_skip(&combined, before, saved) {
                            Err(ApiError::new(
                                ErrorCode::Conflict,
                                "AGY 数据库仍被活跃进程占用，压缩未执行",
                            ))
                        } else {
                            Ok((before, after, combined))
                        }
                    }
                    Err(e) => Err(e),
                },
                None => Err(ApiError::not_found(format!("host {host_id}"))),
            }
        };

        // Finalizer: ALWAYS attempt to resume a session we suspended, even when compact failed.
        let resumed = if did_suspend {
            match self.resume_session(session_id).await {
                Ok(_) => true,
                Err(e) => {
                    log::warn!(
                        "compact_agy_session_db: auto-resume failed for {session_id}: {}",
                        e.message
                    );
                    false
                }
            }
        } else {
            false
        };

        let (before_actual, after_actual, output) = compact_result?;

        let (alerts, agy_db_sizes) = {
            let mut g = lock(&self.inner.disk_guard);
            if after_actual > 0 {
                g.agy_db_sizes.insert(session_id.clone(), after_actual);
            }
            (g.snapshot_alerts(), g.snapshot_db_sizes())
        };
        self.publish(|seq| DaemonEvent::DiskAlerts {
            seq,
            alerts,
            agy_db_sizes,
        });

        let result = CompactAgyDbResult {
            session_id: session_id.clone(),
            host_id,
            conversation_id: conv_id,
            before_bytes: before_actual,
            after_bytes: after_actual,
            saved_bytes: before_actual.saturating_sub(after_actual),
            output,
            resumed,
        };
        serde_json::to_value(result).map_err(|e| ApiError::internal(format!("serialize: {e}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_obs(conv: &str, file: &str, size: u64, mtime_ns: u64) -> TaskLogObservation {
        TaskLogObservation {
            conv_id: conv.into(),
            session_id: Some(SessionId::new(conv)),
            session_label: "work-agy".into(),
            file_path: format!("/tmp/{conv}/{file}"),
            file_name: file.into(),
            size_bytes: size,
            mtime_ns,
        }
    }

    #[test]
    fn disk_guard_requires_two_consecutive_rewrites_alerts_once_and_supports_snooze() {
        let mut st = DiskGuardState::default();
        let sid = SessionId::new("conv-1");
        let sz = 3 * 1024 * 1024; // 3 MiB

        // Tick 1: first observation (baseline) -> no alert yet.
        let (n1, ch1) = st.ingest_host_observations(
            "local",
            "local",
            &[mk_obs("conv-1", "task-7.log", sz, 1_000_000_000)],
            &[(sid.clone(), 120 * 1024 * 1024)],
            std::slice::from_ref(&sid),
            10_000,
        );
        assert!(n1.is_empty());
        assert!(ch1); // DB size changed
        assert!(st.snapshot_alerts().is_empty());

        // Tick 2: first rewrite (+4 B, new mtime) -> consecutive_rewrites=1, still no alert.
        let (n2, _) = st.ingest_host_observations(
            "local",
            "local",
            &[mk_obs("conv-1", "task-7.log", sz + 4, 2_000_000_000)],
            &[(sid.clone(), 120 * 1024 * 1024)],
            std::slice::from_ref(&sid),
            18_000,
        );
        assert!(n2.is_empty());
        assert!(st.snapshot_alerts().is_empty());

        // Tick 3: second consecutive rewrite (+4 B, new mtime) -> triggers alert & IM notify!
        let (n3, ch3) = st.ingest_host_observations(
            "local",
            "local",
            &[mk_obs("conv-1", "task-7.log", sz + 8, 3_000_000_000)],
            &[(sid.clone(), 120 * 1024 * 1024)],
            std::slice::from_ref(&sid),
            26_000,
        );
        assert!(ch3);
        assert_eq!(n3.len(), 1);
        assert_eq!(n3[0].file_name, "task-7.log");
        assert_eq!(n3[0].consecutive_rewrites, 2);
        assert_eq!(st.snapshot_alerts().len(), 1);

        // Tick 4: third rewrite within 5 min cooldown -> alert stays active, NO duplicate IM spam.
        let (n4, _) = st.ingest_host_observations(
            "local",
            "local",
            &[mk_obs("conv-1", "task-7.log", sz + 12, 4_000_000_000)],
            &[(sid.clone(), 120 * 1024 * 1024)],
            std::slice::from_ref(&sid),
            34_000,
        );
        assert!(n4.is_empty());
        assert_eq!(st.snapshot_alerts().len(), 1);

        // User dismisses alert -> immediately hidden & snoozed for 15 min.
        let alert_id = st.snapshot_alerts()[0].id.clone();
        assert!(st.dismiss(&alert_id, 35_000));
        assert!(st.snapshot_alerts().is_empty());

        let (n5, _) = st.ingest_host_observations(
            "local",
            "local",
            &[mk_obs("conv-1", "task-7.log", sz + 16, 5_000_000_000)],
            &[(sid.clone(), 120 * 1024 * 1024)],
            std::slice::from_ref(&sid),
            43_000,
        );
        assert!(n5.is_empty());
        assert!(st.snapshot_alerts().is_empty());
    }

    #[test]
    fn parses_remote_agy_disk_probe_lines_strictly() {
        let raw = "\
DB\t86fb4e44-53af-4234-977f-c96b9e91e3a1\t404750336
DB\t../bad\t99999
TASK\t86fb4e44-53af-4234-977f-c96b9e91e3a1\ttask-73.log\t2099269\t1797261000\t/Users/xiling/.gemini/antigravity-cli/brain/86fb4e44-53af-4234-977f-c96b9e91e3a1/.system_generated/tasks/task-73.log
TASK\t86fb4e44-53af-4234-977f-c96b9e91e3a1\tnot-a-task.txt\t9999999\t1797261000\t/tmp/x
";
        let parsed = parse_remote_agy_disk_probe(raw);
        assert_eq!(
            parsed
                .db_sizes_by_conv
                .get("86fb4e44-53af-4234-977f-c96b9e91e3a1"),
            Some(&404_750_336)
        );
        assert_eq!(parsed.db_sizes_by_conv.len(), 1);
        assert_eq!(parsed.task_logs.len(), 1);
        assert_eq!(parsed.task_logs[0].file_name, "task-73.log");
        assert_eq!(parsed.task_logs[0].size_bytes, 2_099_269);
    }

    #[test]
    fn detects_agy_compact_lock_skip_and_resumed_default() {
        assert!(is_agy_compact_lock_skip(
            "No conversations to compact. Skipping 1 conversation(s) open in another process.",
            426_737_664,
            0
        ));
        assert!(is_agy_compact_lock_skip(
            "Skipping 1 conversation(s)",
            128 * 1024 * 1024,
            0
        ));
        assert!(is_agy_compact_lock_skip(
            "No conversations to compact.",
            64 * 1024 * 1024,
            0
        ));
        assert!(!is_agy_compact_lock_skip(
            "No conversations to compact.",
            16 * 1024 * 1024,
            0
        ));
        assert!(!is_agy_compact_lock_skip(
            "Compacted 1 conversation(s).",
            426_737_664,
            200_000_000
        ));
        assert!(!is_agy_compact_lock_skip(
            "Skipping 1 conversation(s)",
            426_737_664,
            1024
        ));

        let legacy_json = r#"{
            "session_id": "conv-1",
            "host_id": "local",
            "conversation_id": "conv-1",
            "before_bytes": 100,
            "after_bytes": 80,
            "saved_bytes": 20,
            "output": "ok"
        }"#;
        let parsed: CompactAgyDbResult = serde_json::from_str(legacy_json).unwrap();
        assert!(!parsed.resumed);
    }

    #[cfg(unix)]
    #[test]
    fn presence_lock_probe_distinguishes_held_flock_from_stale_file() {
        use std::os::unix::io::AsRawFd;

        let home = std::env::temp_dir().join(format!(
            "starfane-dg-lock-{}",
            starfane_proto::id::new_id("T")
        ));
        let presence = home.join(".gemini/antigravity-cli/presence");
        std::fs::create_dir_all(&presence).unwrap();
        let cid = "11111111-2222-3333-4444-555555555555";
        let lock_file = presence.join(format!("{cid}.lock"));
        std::fs::write(&lock_file, b"").unwrap();

        // Stale 0-byte lock file without flock is NOT held.
        assert!(!is_local_agy_presence_lock_held(&home, cid));

        let held = std::fs::File::open(&lock_file).unwrap();
        let rc = unsafe { libc::flock(held.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        assert_eq!(rc, 0);
        assert!(is_local_agy_presence_lock_held(&home, cid));

        unsafe {
            libc::flock(held.as_raw_fd(), libc::LOCK_UN);
        }
        drop(held);
        assert!(!is_local_agy_presence_lock_held(&home, cid));

        let _ = std::fs::remove_dir_all(&home);
    }
}
