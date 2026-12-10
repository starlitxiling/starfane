//! Optional local Mutagen bidirectional file synchronization engine.
//!
//! Zero intrusion into Claude Code or any remote agent process: this module only
//! invokes a user-installed local `mutagen` CLI via [`tokio::process::Command`]
//! with direct argv (never via a shell), strict input validation, and bounded
//! timeouts. When `mutagen` is absent, probes and overviews degrade gracefully
//! (`available: false`, `version: None`) without panics or noisy logs.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use starfane_proto::{id, HostId, SessionId};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::ErrorKind;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::process::Command;

/// Default binary name resolved via `$PATH` when [`SyncConfig::mutagen_bin`] is empty.
pub const DEFAULT_MUTAGEN_BIN: &str = "mutagen";
/// Default Mutagen synchronization mode.
pub const DEFAULT_SYNC_MODE: &str = "two-way-resolved";
/// Default per-command CLI timeout in seconds.
pub const DEFAULT_SYNC_TIMEOUT_SECS: u64 = 20;
/// Default ignore patterns applied when creating Starfane-managed sync sessions.
pub const DEFAULT_SYNC_IGNORES: &[&str] = &[
    ".git",
    "node_modules",
    "target",
    ".venv",
    "__pycache__",
    "dist",
    ".DS_Store",
];

const MAX_SYNC_NAME_LEN: usize = 48;
const MAX_LABEL_VALUE_LEN: usize = 63;
const MAX_EXISTING_SYNC_ID_LEN: usize = 128;
const MAX_STDERR_CHARS: usize = 512;

/// Configuration for the optional local Mutagen sync engine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SyncConfig {
    /// Path or name of the local `mutagen` executable (empty falls back to `"mutagen"`).
    pub mutagen_bin: String,
    /// Mutagen `--sync-mode` value (default `"two-way-resolved"`).
    pub sync_mode: String,
    /// Default `--ignore` patterns passed on `mutagen sync create`.
    pub default_ignores: Vec<String>,
    /// Per-command execution timeout in seconds (default `20`).
    pub timeout_secs: u64,
}

impl Default for SyncConfig {
    fn default() -> Self {
        Self {
            mutagen_bin: String::new(),
            sync_mode: DEFAULT_SYNC_MODE.into(),
            default_ignores: DEFAULT_SYNC_IGNORES
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
            timeout_secs: DEFAULT_SYNC_TIMEOUT_SECS,
        }
    }
}

impl SyncConfig {
    /// Effective `mutagen` executable path/name (`"mutagen"` when `mutagen_bin` is empty).
    pub fn effective_bin(&self) -> &str {
        let trimmed = self.mutagen_bin.trim();
        if trimmed.is_empty() {
            DEFAULT_MUTAGEN_BIN
        } else {
            trimmed
        }
    }

    /// Effective Mutagen sync mode (`"two-way-resolved"` when `sync_mode` is empty).
    pub fn effective_sync_mode(&self) -> &str {
        let trimmed = self.sync_mode.trim();
        if trimmed.is_empty() {
            DEFAULT_SYNC_MODE
        } else {
            trimmed
        }
    }

    /// Effective per-command timeout (`DEFAULT_SYNC_TIMEOUT_SECS` when `timeout_secs == 0`).
    pub fn effective_timeout(&self) -> Duration {
        let secs = if self.timeout_secs == 0 {
            DEFAULT_SYNC_TIMEOUT_SECS
        } else {
            self.timeout_secs
        };
        Duration::from_secs(secs)
    }

    /// Validate configured binary, sync mode, and default ignore patterns.
    pub fn validate(&self) -> Result<(), String> {
        validate_bin_arg(self.effective_bin())?;
        validate_sync_mode(self.effective_sync_mode())?;
        for pat in &self.default_ignores {
            validate_ignore_pattern(pat)?;
        }
        Ok(())
    }
}

/// High-level runtime state of a Mutagen synchronization session.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncStateKind {
    Connecting,
    Scanning,
    Staging,
    Synced,
    Paused,
    Conflict,
    Disconnected,
    Error,
    #[default]
    Unknown,
}

/// Persisted metadata for a Starfane-managed Mutagen sync session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagedSyncRecord {
    pub id: String,
    pub session_id: SessionId,
    pub host_id: HostId,
    pub ssh_target: String,
    pub local_path: String,
    pub remote_path: String,
    pub created_ms: u64,
    #[serde(default)]
    pub paused_by_suspend: bool,
    #[serde(default)]
    pub workspace_host: Option<String>,
    #[serde(default)]
    pub workspace_group: Option<String>,
}

/// Merged runtime view of a Mutagen sync session for `/api/sync` responses.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncRuntimeSnapshot {
    pub id: String,
    pub session_id: Option<SessionId>,
    pub host_id: Option<HostId>,
    pub ssh_target: String,
    pub local_path: String,
    pub remote_path: String,
    pub status: SyncStateKind,
    pub raw_status: String,
    pub paused: bool,
    pub conflicts_count: usize,
    pub last_error: Option<String>,
    pub paused_by_suspend: bool,
    #[serde(default)]
    pub workspace_host: Option<String>,
    #[serde(default)]
    pub workspace_group: Option<String>,
    pub updated_ms: u64,
}

/// Top-level payload for `/api/sync` overview responses.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncOverview {
    pub available: bool,
    pub version: Option<String>,
    pub syncs: Vec<SyncRuntimeSnapshot>,
}

/// Request payload for creating a new Starfane-managed Mutagen sync session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateSyncRequest {
    pub session_id: SessionId,
    pub host_id: HostId,
    pub ssh_target: String,
    pub local_path: String,
    pub remote_path: String,
    #[serde(default)]
    pub extra_ignores: Vec<String>,
    #[serde(default)]
    pub workspace_host: Option<String>,
    #[serde(default)]
    pub workspace_group: Option<String>,
}

/// Parsed raw session entry returned by `mutagen sync list --template {{json .}}`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MutagenRawSession {
    pub identifier: String,
    pub name: String,
    pub labels: BTreeMap<String, String>,
    pub local_path: String,
    pub ssh_target: String,
    pub remote_path: String,
    pub raw_status: String,
    pub status: SyncStateKind,
    pub paused: bool,
    pub conflicts_count: usize,
    pub last_error: Option<String>,
}

impl MutagenRawSession {
    /// Preferred session identifier (`name` if non-empty, otherwise Mutagen `identifier`).
    pub fn effective_id(&self) -> &str {
        if !self.name.trim().is_empty() {
            self.name.trim()
        } else {
            self.identifier.trim()
        }
    }
}

type VersionCacheEntry = (std::time::Instant, Option<String>);

/// Async CLI client wrapping the local `mutagen` executable.
#[derive(Debug, Clone)]
pub struct MutagenClient {
    cfg: SyncConfig,
    version_cache: Arc<std::sync::Mutex<Option<VersionCacheEntry>>>,
}

#[derive(Debug)]
enum MutagenExecError {
    InvalidConfig(String),
    NotFound(String),
    Spawn(String),
    TimedOut(Duration),
    Io(String),
}

impl MutagenExecError {
    fn into_message(self) -> String {
        match self {
            Self::InvalidConfig(msg) => msg,
            Self::NotFound(bin) => format!("mutagen binary not found: {bin}"),
            Self::Spawn(msg) => format!("failed to spawn mutagen: {msg}"),
            Self::TimedOut(dur) => format!("mutagen command timed out after {}s", dur.as_secs()),
            Self::Io(msg) => format!("mutagen I/O error: {msg}"),
        }
    }
}

impl MutagenClient {
    /// Construct a new [`MutagenClient`] using the given [`SyncConfig`].
    pub fn new(cfg: SyncConfig) -> Self {
        Self {
            cfg,
            version_cache: Arc::new(std::sync::Mutex::new(None)),
        }
    }

    /// Borrow the underlying [`SyncConfig`].
    pub fn config(&self) -> &SyncConfig {
        &self.cfg
    }

    /// Probe whether the local `mutagen` binary is installed and return its version string.
    ///
    /// Degrades quietly to `None` when `mutagen` is missing, non-executable, fails, or times out.
    pub async fn probe_version(&self) -> Option<String> {
        {
            let guard = self.version_cache.lock().unwrap_or_else(|p| p.into_inner());
            if let Some((ts, ref cached)) = *guard {
                let ttl = if cached.is_some() {
                    Duration::from_secs(60)
                } else {
                    Duration::from_secs(15)
                };
                if ts.elapsed() < ttl {
                    return cached.clone();
                }
            }
        }
        let args = vec!["version".to_string()];
        let ver = match self.run_mutagen(&args).await {
            Ok(out) if out.status.success() => {
                let stdout = String::from_utf8_lossy(&out.stdout);
                stdout
                    .lines()
                    .map(str::trim)
                    .find(|line| !line.is_empty())
                    .map(ToString::to_string)
            }
            _ => None,
        };
        *self.version_cache.lock().unwrap_or_else(|p| p.into_inner()) =
            Some((std::time::Instant::now(), ver.clone()));
        ver
    }

    /// Build a complete [`SyncOverview`] with graceful degradation if `mutagen` is unavailable.
    pub async fn overview(&self, managed: &[ManagedSyncRecord], now_ms: u64) -> SyncOverview {
        let Some(version) = self.probe_version().await else {
            return SyncOverview {
                available: false,
                version: None,
                syncs: merge_snapshots(managed, &[], now_ms),
            };
        };
        let raw = self.list_mutagen_sessions().await.unwrap_or_default();
        SyncOverview {
            available: true,
            version: Some(version),
            syncs: merge_snapshots(managed, &raw, now_ms),
        }
    }

    /// Create a new bidirectional Mutagen sync session for a Starfane session.
    pub async fn create_sync(&self, req: &CreateSyncRequest) -> Result<ManagedSyncRecord, String> {
        let sync_mode = self.cfg.effective_sync_mode();
        validate_sync_mode(sync_mode)?;
        validate_id_field("session_id", req.session_id.as_str())?;
        validate_id_field("host_id", req.host_id.as_str())?;
        validate_local_dir_path(&req.local_path)?;
        validate_ssh_target(&req.ssh_target)?;
        validate_remote_path(&req.remote_path)?;

        let mut ignores: Vec<String> = Vec::new();
        let mut seen_ignores: HashSet<String> = HashSet::new();
        for pat in self
            .cfg
            .default_ignores
            .iter()
            .chain(req.extra_ignores.iter())
        {
            validate_ignore_pattern(pat)?;
            if seen_ignores.insert(pat.clone()) {
                ignores.push(pat.clone());
            }
        }

        let sync_id = normalize_sync_name(req.session_id.as_str());
        let sanitized_sid = sanitize_label_value(req.session_id.as_str());
        let sanitized_hid = sanitize_label_value(req.host_id.as_str());
        let remote_endpoint = format!("{}:{}", req.ssh_target, req.remote_path);

        let mut args = vec![
            "sync".to_string(),
            "create".to_string(),
            "--name".to_string(),
            sync_id.clone(),
            "--sync-mode".to_string(),
            sync_mode.to_string(),
            "--label".to_string(),
            "starfane=1".to_string(),
            "--label".to_string(),
            format!("starfane_session={sanitized_sid}"),
            "--label".to_string(),
            format!("starfane_host={sanitized_hid}"),
        ];
        for pat in ignores {
            args.push("--ignore".to_string());
            args.push(pat);
        }
        args.push(req.local_path.clone());
        args.push(remote_endpoint);

        self.run_mutagen_checked("sync create", &args).await?;

        Ok(ManagedSyncRecord {
            id: sync_id,
            session_id: req.session_id.clone(),
            host_id: req.host_id.clone(),
            ssh_target: req.ssh_target.clone(),
            local_path: req.local_path.clone(),
            remote_path: req.remote_path.clone(),
            created_ms: id::now_ms(),
            paused_by_suspend: false,
            workspace_host: normalize_opt_label(req.workspace_host.as_deref()),
            workspace_group: normalize_opt_label(req.workspace_group.as_deref()),
        })
    }

    /// List live Mutagen sync sessions via `mutagen sync list --template {{json .}}`.
    pub async fn list_mutagen_sessions(&self) -> Result<Vec<MutagenRawSession>, String> {
        let args = vec![
            "sync".to_string(),
            "list".to_string(),
            "--template".to_string(),
            "{{json .}}".to_string(),
        ];
        let stdout = self.run_mutagen_checked("sync list", &args).await?;
        parse_mutagen_list_output(&stdout)
    }

    /// Pause a Mutagen sync session by name or identifier.
    pub async fn pause_sync(&self, name: &str) -> Result<(), String> {
        self.run_named_sync_action("pause", name).await
    }

    /// Resume a paused Mutagen sync session by name or identifier.
    pub async fn resume_sync(&self, name: &str) -> Result<(), String> {
        self.run_named_sync_action("resume", name).await
    }

    /// Flush a Mutagen sync session by name or identifier.
    pub async fn flush_sync(&self, name: &str) -> Result<(), String> {
        self.run_named_sync_action("flush", name).await
    }

    /// Flush pending changes with an upper wait bound so pre-spawn sync stays responsive on large repos.
    pub async fn flush_sync_bounded(&self, name: &str, max_wait: Duration) -> Result<(), String> {
        match tokio::time::timeout(max_wait, self.flush_sync(name)).await {
            Ok(res) => res,
            Err(_) => Err(format!(
                "initial sync flush exceeded {}s (continuing in background)",
                max_wait.as_secs()
            )),
        }
    }

    /// Terminate (delete) a Mutagen sync session by name or identifier.
    pub async fn terminate_sync(&self, name: &str) -> Result<(), String> {
        self.run_named_sync_action("terminate", name).await
    }

    /// Merge persisted managed sync records with live Mutagen sessions.
    pub fn merge_snapshots(
        managed: &[ManagedSyncRecord],
        raw: &[MutagenRawSession],
        now_ms: u64,
    ) -> Vec<SyncRuntimeSnapshot> {
        merge_snapshots(managed, raw, now_ms)
    }

    /// Derive a deterministic, collision-resistant Mutagen sync name for `session_id`.
    pub fn normalize_sync_name(session_id: &str) -> String {
        normalize_sync_name(session_id)
    }

    /// Return `true` when another managed sync record in `all` shares an endpoint with `target`.
    pub fn is_shared_sync_endpoint(all: &[ManagedSyncRecord], target: &ManagedSyncRecord) -> bool {
        is_shared_sync_endpoint(all, target)
    }

    async fn run_named_sync_action(&self, action: &str, name: &str) -> Result<(), String> {
        validate_sync_name_arg(name)?;
        let args = vec!["sync".to_string(), action.to_string(), name.to_string()];
        let label = format!("sync {action}");
        self.run_mutagen_checked(&label, &args).await?;
        Ok(())
    }

    async fn run_mutagen_checked(&self, op: &str, args: &[String]) -> Result<String, String> {
        let output = self
            .run_mutagen(args)
            .await
            .map_err(MutagenExecError::into_message)?;
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let detail = first_non_empty_detail(stderr.as_ref(), stdout.as_str());
            let code_str = output
                .status
                .code()
                .map(|c| c.to_string())
                .unwrap_or_else(|| "signal".to_string());
            if detail.is_empty() {
                return Err(format!("mutagen {op} failed (exit {code_str})"));
            }
            return Err(format!("mutagen {op} failed (exit {code_str}): {detail}"));
        }
        Ok(stdout)
    }

    async fn run_mutagen(&self, args: &[String]) -> Result<std::process::Output, MutagenExecError> {
        let bin = self.cfg.effective_bin();
        validate_bin_arg(bin).map_err(MutagenExecError::InvalidConfig)?;

        let mut cmd = Command::new(bin);
        cmd.args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let child = cmd.spawn().map_err(|e| {
            if e.kind() == ErrorKind::NotFound {
                MutagenExecError::NotFound(bin.to_string())
            } else {
                MutagenExecError::Spawn(e.to_string())
            }
        })?;

        let timeout = self.cfg.effective_timeout();
        match tokio::time::timeout(timeout, child.wait_with_output()).await {
            Ok(Ok(out)) => Ok(out),
            Ok(Err(e)) => Err(MutagenExecError::Io(e.to_string())),
            Err(_) => Err(MutagenExecError::TimedOut(timeout)),
        }
    }
}

/// Merge persisted [`ManagedSyncRecord`]s with live [`MutagenRawSession`]s into
/// [`SyncRuntimeSnapshot`]s for API and UI consumption.
pub fn merge_snapshots(
    managed: &[ManagedSyncRecord],
    raw: &[MutagenRawSession],
    now_ms: u64,
) -> Vec<SyncRuntimeSnapshot> {
    let mut consumed = vec![false; raw.len()];
    let mut out = Vec::with_capacity(managed.len() + raw.len());

    for record in managed {
        let matched_idx = raw.iter().position(|r| {
            (!r.name.is_empty() && r.name == record.id)
                || (!r.identifier.is_empty() && r.identifier == record.id)
        });
        if let Some(idx) = matched_idx {
            consumed[idx] = true;
            let live = &raw[idx];
            let status = resolve_raw_status(live);
            out.push(SyncRuntimeSnapshot {
                id: record.id.clone(),
                session_id: Some(record.session_id.clone()),
                host_id: Some(record.host_id.clone()),
                ssh_target: non_empty_or(&record.ssh_target, &live.ssh_target),
                local_path: non_empty_or(&record.local_path, &live.local_path),
                remote_path: non_empty_or(&record.remote_path, &live.remote_path),
                status,
                raw_status: live.raw_status.clone(),
                paused: live.paused,
                conflicts_count: live.conflicts_count,
                last_error: live.last_error.clone(),
                paused_by_suspend: record.paused_by_suspend,
                workspace_host: record.workspace_host.clone(),
                workspace_group: record.workspace_group.clone(),
                updated_ms: now_ms,
            });
        } else {
            out.push(SyncRuntimeSnapshot {
                id: record.id.clone(),
                session_id: Some(record.session_id.clone()),
                host_id: Some(record.host_id.clone()),
                ssh_target: record.ssh_target.clone(),
                local_path: record.local_path.clone(),
                remote_path: record.remote_path.clone(),
                status: SyncStateKind::Disconnected,
                raw_status: "missing".to_string(),
                paused: false,
                conflicts_count: 0,
                last_error: Some("sync session not found in mutagen".to_string()),
                paused_by_suspend: record.paused_by_suspend,
                workspace_host: record.workspace_host.clone(),
                workspace_group: record.workspace_group.clone(),
                updated_ms: now_ms,
            });
        }
    }

    for (idx, live) in raw.iter().enumerate() {
        if consumed[idx] {
            continue;
        }
        let status = resolve_raw_status(live);
        out.push(SyncRuntimeSnapshot {
            id: live.effective_id().to_string(),
            session_id: None,
            host_id: None,
            ssh_target: live.ssh_target.clone(),
            local_path: live.local_path.clone(),
            remote_path: live.remote_path.clone(),
            status,
            raw_status: live.raw_status.clone(),
            paused: live.paused,
            conflicts_count: live.conflicts_count,
            last_error: live.last_error.clone(),
            paused_by_suspend: false,
            workspace_host: None,
            workspace_group: None,
            updated_ms: now_ms,
        });
    }

    out
}

fn normalize_opt_label(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Derive only the `<sanitized_basename>-<8hex_fnv_hash>` folder segment for `local_path`.
pub fn derive_remote_mirror_folder_name(local_path: &str) -> Result<String, String> {
    let lp = local_path.trim();
    if lp.is_empty() {
        return Err("local_path cannot be empty".into());
    }
    if contains_control_or_nul(lp) {
        return Err("local_path contains control characters".into());
    }
    if lp.starts_with('-') {
        return Err(format!("local_path cannot start with '-': {lp:?}"));
    }

    let canonical = fs::canonicalize(lp)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| normalize_path_for_compare(lp).to_string());
    let norm = normalize_path_for_compare(&canonical);
    let hash = fnv1a_32(norm.as_bytes());
    let base_raw = std::path::Path::new(norm)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("workspace");
    let mut slug = String::new();
    let mut prev_hyphen = true;
    for ch in base_raw.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_') {
            slug.push(ch);
            prev_hyphen = false;
        } else if !prev_hyphen {
            slug.push('-');
            prev_hyphen = true;
        }
        if slug.len() >= 40 {
            break;
        }
    }
    let slug = slug.trim_matches(|c: char| c == '-' || c == '.');
    let safe_slug = if slug.is_empty() { "workspace" } else { slug };
    Ok(format!("{safe_slug}-{hash:08x}"))
}

/// Derive a deterministic remote Mutagen mirror path for `local_path` under `remote_home`:
/// `<remote_home>/.starfane/synced/<sanitized_basename>-<8hex_fnv_hash>`.
pub fn derive_remote_mirror_dir(remote_home: &str, local_path: &str) -> Result<String, String> {
    let rh = remote_home.trim();
    if rh.is_empty() {
        return Err("remote home directory is unknown".into());
    }
    if contains_control_or_nul(rh) {
        return Err("remote home contains control characters".into());
    }
    let folder = derive_remote_mirror_folder_name(local_path)?;
    let home_trimmed = rh.trim_end_matches('/');
    let prefix = if home_trimmed.is_empty() {
        ""
    } else {
        home_trimmed
    };
    Ok(format!("{prefix}/.starfane/synced/{folder}"))
}

/// Derive a deterministic Mutagen-valid sync name matching `^[a-zA-Z][a-zA-Z0-9-]*$`
/// (at most 48 characters) from an arbitrary Starfane `session_id`.
pub fn normalize_sync_name(session_id: &str) -> String {
    const PREFIX: &str = "sf-";
    const HASH_HEX_LEN: usize = 8;
    // Budget for slug between "sf-" and "-<8hex>": 48 - 3 - 1 - 8 = 36.
    const MAX_SLUG_LEN: usize = MAX_SYNC_NAME_LEN - PREFIX.len() - 1 - HASH_HEX_LEN;

    let hash = fnv1a_32(session_id.as_bytes());
    let mut slug = String::new();
    let mut prev_hyphen = true;
    for ch in session_id.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            prev_hyphen = false;
        } else if !prev_hyphen {
            slug.push('-');
            prev_hyphen = true;
        }
        if slug.len() >= MAX_SLUG_LEN {
            break;
        }
    }
    let slug = slug.trim_matches('-');
    if slug.is_empty() {
        format!("{PREFIX}{hash:08x}")
    } else {
        format!("{PREFIX}{slug}-{hash:08x}")
    }
}

/// Sanitize a value for Mutagen `--label key=value` so it contains only `[a-zA-Z0-9._-]`,
/// begins and ends with an ASCII alphanumeric character, and never exceeds 63 characters.
pub fn sanitize_label_value(raw: &str) -> String {
    let mut mapped = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-') {
            mapped.push(ch);
        } else {
            mapped.push('_');
        }
    }

    let trimmed = mapped.trim_matches(|c: char| !c.is_ascii_alphanumeric());
    if trimmed.is_empty() {
        return format!("s_{:08x}", fnv1a_32(raw.as_bytes()));
    }

    if trimmed.len() <= MAX_LABEL_VALUE_LEN {
        return trimmed.to_string();
    }

    // Reserve "_<8hex>" (9 chars) so truncated long IDs remain collision-resistant and end with alnum.
    let hash = fnv1a_32(raw.as_bytes());
    let max_head = MAX_LABEL_VALUE_LEN - 9;
    let head = trimmed[..max_head].trim_end_matches(|c: char| !c.is_ascii_alphanumeric());
    if head.is_empty() {
        format!("s_{hash:08x}")
    } else {
        format!("{head}_{hash:08x}")
    }
}

/// Map a Mutagen status string, pause state, and conflict count to [`SyncStateKind`].
pub fn map_mutagen_status(raw_status: &str, paused: bool, conflicts_count: usize) -> SyncStateKind {
    if paused {
        return SyncStateKind::Paused;
    }
    if conflicts_count > 0 {
        return SyncStateKind::Conflict;
    }
    let norm = raw_status.trim().to_ascii_lowercase().replace('_', "-");
    match norm.as_str() {
        "watching" => SyncStateKind::Synced,
        "scanning" | "waiting-for-rescan" => SyncStateKind::Scanning,
        "transitioning" | "reconciling" | "saving" => SyncStateKind::Staging,
        s if s.starts_with("staging-") || s == "staging" => SyncStateKind::Staging,
        s if s.starts_with("connecting-") || s == "connecting" => SyncStateKind::Connecting,
        "disconnected" => SyncStateKind::Disconnected,
        s if s.starts_with("halted-") || s == "halted" || s == "error" => SyncStateKind::Error,
        "paused" => SyncStateKind::Paused,
        _ => SyncStateKind::Unknown,
    }
}

/// Return `true` if another managed sync record in `all` shares an endpoint (same sync ID,
/// same normalized local path, or same host/SSH target + normalized remote path) with `target`.
pub fn is_shared_sync_endpoint(all: &[ManagedSyncRecord], target: &ManagedSyncRecord) -> bool {
    let target_local = normalize_path_for_compare(&target.local_path);
    let target_remote = normalize_path_for_compare(&target.remote_path);
    let target_ssh = target.ssh_target.trim();

    all.iter().any(|other| {
        if other.id == target.id && other.session_id == target.session_id {
            return false;
        }
        if !other.id.is_empty() && other.id == target.id {
            return true;
        }
        let other_local = normalize_path_for_compare(&other.local_path);
        if !target_local.is_empty() && other_local == target_local {
            return true;
        }
        let other_remote = normalize_path_for_compare(&other.remote_path);
        if !target_remote.is_empty() && other_remote == target_remote {
            let same_ssh = !target_ssh.is_empty() && other.ssh_target.trim() == target_ssh;
            let same_host = !target.host_id.is_empty() && other.host_id == target.host_id;
            if same_ssh || same_host {
                return true;
            }
        }
        false
    })
}

fn resolve_raw_status(raw: &MutagenRawSession) -> SyncStateKind {
    if raw.status != SyncStateKind::Unknown {
        raw.status
    } else {
        map_mutagen_status(&raw.raw_status, raw.paused, raw.conflicts_count)
    }
}

fn non_empty_or(primary: &str, fallback: &str) -> String {
    if !primary.trim().is_empty() {
        primary.to_string()
    } else {
        fallback.to_string()
    }
}

fn normalize_path_for_compare(path: &str) -> &str {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return "";
    }
    let stripped = trimmed.trim_end_matches('/');
    if stripped.is_empty() {
        "/"
    } else {
        stripped
    }
}

fn fnv1a_32(bytes: &[u8]) -> u32 {
    const OFFSET_BASIS: u32 = 0x811c_9dc5;
    const PRIME: u32 = 0x0100_0193;
    let mut hash = OFFSET_BASIS;
    for &b in bytes {
        hash ^= u32::from(b);
        hash = hash.wrapping_mul(PRIME);
    }
    hash
}

fn contains_control_or_nul(s: &str) -> bool {
    s.chars().any(|c| c == '\0' || c.is_control())
}

fn validate_bin_arg(bin: &str) -> Result<(), String> {
    if bin.is_empty() {
        return Err("mutagen binary path cannot be empty".into());
    }
    if contains_control_or_nul(bin) {
        return Err("mutagen binary path contains control characters".into());
    }
    if bin.starts_with('-') {
        return Err(format!(
            "mutagen binary path cannot start with '-': {bin:?}"
        ));
    }
    Ok(())
}

fn validate_sync_mode(mode: &str) -> Result<(), String> {
    if mode.is_empty() {
        return Err("sync_mode cannot be empty".into());
    }
    if contains_control_or_nul(mode) || mode.chars().any(char::is_whitespace) {
        return Err(format!("invalid sync_mode {mode:?}"));
    }
    if mode.starts_with('-') {
        return Err(format!("sync_mode cannot start with '-': {mode:?}"));
    }
    if !mode
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(format!("invalid characters in sync_mode {mode:?}"));
    }
    Ok(())
}

fn validate_id_field(field: &str, value: &str) -> Result<(), String> {
    if value.trim().is_empty() {
        return Err(format!("{field} cannot be empty"));
    }
    if contains_control_or_nul(value) {
        return Err(format!("{field} contains control characters"));
    }
    Ok(())
}

fn validate_local_dir_path(path: &str) -> Result<(), String> {
    if path.trim().is_empty() {
        return Err("local_path cannot be empty".into());
    }
    if contains_control_or_nul(path) {
        return Err("local_path contains control characters".into());
    }
    if path.starts_with('-') || path.trim_start().starts_with('-') {
        return Err(format!("local_path cannot start with '-': {path:?}"));
    }
    let meta = fs::metadata(path)
        .map_err(|e| format!("local_path {path:?} does not exist or is unreadable: {e}"))?;
    if !meta.is_dir() {
        return Err(format!("local_path {path:?} must be an existing directory"));
    }
    Ok(())
}

fn validate_ssh_target(target: &str) -> Result<(), String> {
    if target.is_empty() {
        return Err("ssh_target cannot be empty".into());
    }
    if contains_control_or_nul(target) || target.chars().any(char::is_whitespace) {
        return Err(format!(
            "ssh_target cannot contain whitespace or control characters: {target:?}"
        ));
    }
    if target.starts_with('-') {
        return Err(format!("ssh_target cannot start with '-': {target:?}"));
    }
    if target.contains('/') {
        return Err(format!("ssh_target cannot contain '/': {target:?}"));
    }
    if target.starts_with(':')
        || target.ends_with(':')
        || target.starts_with('@')
        || target.ends_with('@')
    {
        return Err(format!("invalid ssh_target format: {target:?}"));
    }
    Ok(())
}

fn validate_remote_path(path: &str) -> Result<(), String> {
    if path.trim().is_empty() {
        return Err("remote_path cannot be empty".into());
    }
    if contains_control_or_nul(path) {
        return Err("remote_path contains control characters".into());
    }
    if path.starts_with('-') || path.trim_start().starts_with('-') {
        return Err(format!("remote_path cannot start with '-': {path:?}"));
    }
    Ok(())
}

fn validate_ignore_pattern(pattern: &str) -> Result<(), String> {
    if pattern.trim().is_empty() {
        return Err("ignore pattern cannot be empty".into());
    }
    if contains_control_or_nul(pattern) {
        return Err("ignore pattern contains control characters".into());
    }
    if pattern.starts_with('-') || pattern.trim_start().starts_with('-') {
        return Err(format!("ignore pattern cannot start with '-': {pattern:?}"));
    }
    Ok(())
}

fn validate_sync_name_arg(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("sync name cannot be empty".into());
    }
    if name.len() > MAX_EXISTING_SYNC_ID_LEN {
        return Err(format!(
            "sync name exceeds max length ({MAX_EXISTING_SYNC_ID_LEN})"
        ));
    }
    if contains_control_or_nul(name) {
        return Err("sync name contains control characters".into());
    }
    if name.starts_with('-') {
        return Err(format!("sync name cannot start with '-': {name:?}"));
    }
    let mut bytes = name.bytes();
    let Some(first) = bytes.next() else {
        return Err("sync name cannot be empty".into());
    };
    if !first.is_ascii_alphanumeric()
        || !bytes.all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(format!("invalid sync name: {name:?}"));
    }
    Ok(())
}

fn first_non_empty_detail(stderr: &str, stdout: &str) -> String {
    let raw = if !stderr.trim().is_empty() {
        stderr.trim()
    } else {
        stdout.trim()
    };
    if raw.is_empty() {
        return String::new();
    }
    let compact = raw.lines().map(str::trim).collect::<Vec<_>>().join(" | ");
    if compact.chars().count() <= MAX_STDERR_CHARS {
        compact
    } else {
        let mut out: String = compact.chars().take(MAX_STDERR_CHARS).collect();
        out.push_str("...");
        out
    }
}

fn parse_mutagen_list_output(stdout: &str) -> Result<Vec<MutagenRawSession>, String> {
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }

    match serde_json::from_str::<Value>(trimmed) {
        Ok(Value::Null) => Ok(Vec::new()),
        Ok(Value::Array(items)) => items.iter().map(parse_mutagen_state_value).collect(),
        Ok(obj @ Value::Object(_)) => Ok(vec![parse_mutagen_state_value(&obj)?]),
        Ok(other) => Err(format!(
            "unexpected mutagen sync list JSON root type: {}",
            json_type_name(&other)
        )),
        Err(first_err) => {
            // Fall back to NDJSON only if every non-empty line is a valid JSON object.
            let lines: Vec<&str> = trimmed
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .collect();
            if lines.len() > 1 {
                let mut parsed = Vec::with_capacity(lines.len());
                let mut all_objects = true;
                for line in lines {
                    match serde_json::from_str::<Value>(line) {
                        Ok(val @ Value::Object(_)) => parsed.push(parse_mutagen_state_value(&val)?),
                        _ => {
                            all_objects = false;
                            break;
                        }
                    }
                }
                if all_objects {
                    return Ok(parsed);
                }
            }
            Err(format!(
                "failed to parse mutagen sync list JSON: {first_err}"
            ))
        }
    }
}

fn json_type_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "bool",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn parse_mutagen_state_value(v: &Value) -> Result<MutagenRawSession, String> {
    let Some(root) = v.as_object() else {
        return Err(format!(
            "expected JSON object for mutagen sync session, got {}",
            json_type_name(v)
        ));
    };

    let session_obj = root.get("session").and_then(Value::as_object);
    let meta = session_obj.unwrap_or(root);

    let identifier = str_field(meta, "identifier")
        .or_else(|| str_field(root, "identifier"))
        .unwrap_or_default();
    let name = str_field(meta, "name")
        .or_else(|| str_field(root, "name"))
        .unwrap_or_default();
    let paused = bool_field(meta, "paused")
        .or_else(|| bool_field(root, "paused"))
        .unwrap_or(false);
    let labels = parse_labels_map(meta.get("labels").or_else(|| root.get("labels")));

    let raw_status = extract_status_string(root.get("status").or_else(|| meta.get("status")));
    let last_error = str_field(root, "lastError")
        .or_else(|| str_field(root, "last_error"))
        .or_else(|| str_field(meta, "lastError"))
        .or_else(|| str_field(meta, "last_error"))
        .filter(|s| !s.trim().is_empty());

    let conflicts_count = extract_conflicts_count(root);

    // Real Mutagen puts URL objects under `session.alpha` / `session.beta` (while top-level
    // `alpha` / `beta` are EndpointState objects). Only fall back to top-level when it carries
    // a URL shape (string or object with `"path"`).
    let alpha_val = session_obj
        .and_then(|s| s.get("alpha"))
        .or_else(|| root.get("alpha").filter(|ep| looks_like_url_value(ep)));
    let beta_val = session_obj
        .and_then(|s| s.get("beta"))
        .or_else(|| root.get("beta").filter(|ep| looks_like_url_value(ep)));

    let alpha_ep = alpha_val.map(parse_endpoint_url).unwrap_or_default();
    let beta_ep = beta_val.map(parse_endpoint_url).unwrap_or_default();

    let (local_path, ssh_target, remote_path) =
        if !alpha_ep.ssh_target.is_empty() && beta_ep.ssh_target.is_empty() {
            (beta_ep.path, alpha_ep.ssh_target, alpha_ep.path)
        } else {
            (alpha_ep.path, beta_ep.ssh_target, beta_ep.path)
        };

    let status = map_mutagen_status(&raw_status, paused, conflicts_count);

    Ok(MutagenRawSession {
        identifier,
        name,
        labels,
        local_path,
        ssh_target,
        remote_path,
        raw_status,
        status,
        paused,
        conflicts_count,
        last_error,
    })
}

#[derive(Default)]
struct ParsedEndpoint {
    ssh_target: String,
    path: String,
}

fn looks_like_url_value(v: &Value) -> bool {
    match v {
        Value::String(_) => true,
        Value::Object(map) => map.contains_key("path") || map.contains_key("host"),
        _ => false,
    }
}

fn parse_endpoint_url(v: &Value) -> ParsedEndpoint {
    match v {
        Value::String(s) => {
            let (ssh_target, path) = split_endpoint_string(s);
            ParsedEndpoint { ssh_target, path }
        }
        Value::Object(map) => {
            let path = str_field(map, "path").unwrap_or_default();
            let host = str_field(map, "host").unwrap_or_default();
            let user = str_field(map, "user").unwrap_or_default();
            let port = map
                .get("port")
                .and_then(Value::as_u64)
                .filter(|&p| p > 0 && p <= u64::from(u16::MAX));

            let ssh_target = if host.is_empty() {
                String::new()
            } else {
                let host_part = if host.contains(':') && !host.starts_with('[') && port.is_some() {
                    format!("[{host}]")
                } else {
                    host
                };
                let user_host = if user.is_empty() {
                    host_part
                } else {
                    format!("{user}@{host_part}")
                };
                match port {
                    Some(p) => format!("{user_host}:{p}"),
                    None => user_host,
                }
            };
            ParsedEndpoint { ssh_target, path }
        }
        _ => ParsedEndpoint::default(),
    }
}

fn split_endpoint_string(s: &str) -> (String, String) {
    let trimmed = s.trim();
    if trimmed.is_empty() || trimmed.starts_with('/') {
        return (String::new(), trimmed.to_string());
    }

    // Handle bracketed IPv6 host `[::1]:/path` or `[::1]:2222:/path`.
    if let Some(rest_after_open) = trimmed.strip_prefix('[') {
        if let Some(close_idx) = rest_after_open.find(']') {
            let host_end = 1 + close_idx + 1;
            let remainder = &trimmed[host_end..];
            if let Some(after_colon) = remainder.strip_prefix(':') {
                if let Some((maybe_port, rest_path)) = after_colon.split_once(':') {
                    if !maybe_port.is_empty() && maybe_port.bytes().all(|b| b.is_ascii_digit()) {
                        return (
                            format!("{}:{maybe_port}", &trimmed[..host_end]),
                            rest_path.to_string(),
                        );
                    }
                }
                return (trimmed[..host_end].to_string(), after_colon.to_string());
            }
        }
    }

    if let Some((head, tail)) = trimmed.split_once(':') {
        if let Some((maybe_port, rest_path)) = tail.split_once(':') {
            if !maybe_port.is_empty() && maybe_port.bytes().all(|b| b.is_ascii_digit()) {
                return (format!("{head}:{maybe_port}"), rest_path.to_string());
            }
        }
        return (head.to_string(), tail.to_string());
    }

    (String::new(), trimmed.to_string())
}

fn str_field(map: &serde_json::Map<String, Value>, key: &str) -> Option<String> {
    map.get(key)
        .and_then(Value::as_str)
        .map(ToString::to_string)
}

fn bool_field(map: &serde_json::Map<String, Value>, key: &str) -> Option<bool> {
    map.get(key).and_then(Value::as_bool)
}

fn parse_labels_map(v: Option<&Value>) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    if let Some(Value::Object(map)) = v {
        for (k, val) in map {
            if let Some(s) = val.as_str() {
                out.insert(k.clone(), s.to_string());
            }
        }
    }
    out
}

fn extract_status_string(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

fn extract_conflicts_count(root: &serde_json::Map<String, Value>) -> usize {
    if let Some(Value::Array(items)) = root.get("conflicts") {
        return items.len();
    }
    root.get("conflictsCount")
        .or_else(|| root.get("conflicts_count"))
        .and_then(Value::as_u64)
        .map(|n| n as usize)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TempTestDir {
        path: PathBuf,
    }

    impl TempTestDir {
        fn new(label: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "starfane-sync-test-{label}-{}-{seq}",
                std::process::id()
            ));
            fs::create_dir_all(&dir).expect("create temp test dir");
            Self { path: dir }
        }

        fn write_mock_script(&self, name: &str, body: &str) -> PathBuf {
            let script_path = self.path.join(name);
            fs::write(&script_path, body).expect("write mock script");
            let mut perms = fs::metadata(&script_path)
                .expect("stat mock script")
                .permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&script_path, perms).expect("chmod mock script");
            script_path
        }
    }

    impl Drop for TempTestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn client_for(bin: PathBuf) -> MutagenClient {
        MutagenClient::new(SyncConfig {
            mutagen_bin: bin.to_string_lossy().into_owned(),
            ..SyncConfig::default()
        })
    }

    #[test]
    fn sync_config_defaults_and_partial_deserialization() {
        let cfg: SyncConfig = serde_json::from_str("{}").expect("deserialize empty SyncConfig");
        assert_eq!(cfg.mutagen_bin, "");
        assert_eq!(cfg.effective_bin(), "mutagen");
        assert_eq!(cfg.sync_mode, "two-way-resolved");
        assert_eq!(cfg.effective_sync_mode(), "two-way-resolved");
        assert_eq!(cfg.timeout_secs, 20);
        assert_eq!(cfg.effective_timeout(), Duration::from_secs(20));
        assert_eq!(
            cfg.default_ignores,
            vec![
                ".git",
                "node_modules",
                "target",
                ".venv",
                "__pycache__",
                "dist",
                ".DS_Store"
            ]
        );
        assert!(cfg.validate().is_ok());

        let custom: SyncConfig = toml::from_str(
            r#"
mutagen_bin = "/opt/homebrew/bin/mutagen"
timeout_secs = 0
"#,
        )
        .expect("deserialize partial toml SyncConfig");
        assert_eq!(custom.effective_bin(), "/opt/homebrew/bin/mutagen");
        assert_eq!(custom.effective_sync_mode(), "two-way-resolved");
        assert_eq!(custom.effective_timeout(), Duration::from_secs(20));
    }

    #[test]
    fn sync_state_kind_serializes_snake_case() {
        assert_eq!(
            serde_json::to_string(&SyncStateKind::Connecting).unwrap(),
            "\"connecting\""
        );
        assert_eq!(
            serde_json::to_string(&SyncStateKind::Scanning).unwrap(),
            "\"scanning\""
        );
        assert_eq!(
            serde_json::to_string(&SyncStateKind::Staging).unwrap(),
            "\"staging\""
        );
        assert_eq!(
            serde_json::to_string(&SyncStateKind::Synced).unwrap(),
            "\"synced\""
        );
        assert_eq!(
            serde_json::to_string(&SyncStateKind::Paused).unwrap(),
            "\"paused\""
        );
        assert_eq!(
            serde_json::to_string(&SyncStateKind::Conflict).unwrap(),
            "\"conflict\""
        );
        assert_eq!(
            serde_json::to_string(&SyncStateKind::Disconnected).unwrap(),
            "\"disconnected\""
        );
        assert_eq!(
            serde_json::to_string(&SyncStateKind::Error).unwrap(),
            "\"error\""
        );
        assert_eq!(
            serde_json::to_string(&SyncStateKind::Unknown).unwrap(),
            "\"unknown\""
        );
    }

    #[test]
    fn normalize_sync_name_is_valid_deterministic_and_collision_resistant() {
        let samples = [
            "tencent:550e8400-e29b-41d4-a716-446655440000",
            "12345-leading-digit",
            "---punctuation:::only///",
            "",
            "gpu-a:very-long-session-identifier-that-exceeds-forty-eight-characters-easily-0001",
            "gpu-a:very-long-session-identifier-that-exceeds-forty-eight-characters-easily-0002",
            "host_a:sess",
            "host-a:sess",
        ];

        let mut seen = HashSet::new();
        for s in samples {
            let name = normalize_sync_name(s);
            assert_eq!(name, normalize_sync_name(s), "must be deterministic");
            assert_eq!(name, MutagenClient::normalize_sync_name(s));
            assert!(!name.is_empty() && name.len() <= MAX_SYNC_NAME_LEN);
            let mut chars = name.chars();
            let first = chars.next().expect("non-empty name");
            assert!(
                first.is_ascii_alphabetic(),
                "must start with ASCII letter: {name}"
            );
            assert!(
                chars.all(|c| c.is_ascii_alphanumeric() || c == '-'),
                "must match ^[a-zA-Z][a-zA-Z0-9-]*$: {name}"
            );
            assert!(seen.insert(name), "collision for input {s:?}");
        }
    }

    #[test]
    fn sanitize_label_value_strips_colons_and_caps_length() {
        let sid = "tencent:claude-550e8400-e29b-41d4-a716-446655440000";
        let sanitized = sanitize_label_value(sid);
        assert!(!sanitized.contains(':'));
        assert!(sanitized.len() <= MAX_LABEL_VALUE_LEN);
        assert!(sanitized
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')));
        assert!(sanitized.chars().next().unwrap().is_ascii_alphanumeric());
        assert!(sanitized.chars().last().unwrap().is_ascii_alphanumeric());

        let long_a = format!("host:{}-alpha", "x".repeat(80));
        let long_b = format!("host:{}-beta", "x".repeat(80));
        let sa = sanitize_label_value(&long_a);
        let sb = sanitize_label_value(&long_b);
        assert!(sa.len() <= MAX_LABEL_VALUE_LEN);
        assert!(sb.len() <= MAX_LABEL_VALUE_LEN);
        assert_ne!(sa, sb);

        let punct = sanitize_label_value(":::///");
        assert!(punct.chars().next().unwrap().is_ascii_alphanumeric());
        assert!(punct.chars().last().unwrap().is_ascii_alphanumeric());
    }

    #[tokio::test]
    async fn missing_binary_degrades_gracefully() {
        let tmp = TempTestDir::new("missing");
        let missing_bin = tmp.path.join("definitely-not-installed-mutagen");
        let client = client_for(missing_bin);

        assert_eq!(client.probe_version().await, None);

        let overview = client.overview(&[], 1_700_000_000_000).await;
        assert!(!overview.available);
        assert_eq!(overview.version, None);
        assert!(overview.syncs.is_empty());

        let list_err = client.list_mutagen_sessions().await.unwrap_err();
        assert!(
            list_err.contains("not found"),
            "unexpected error: {list_err}"
        );

        let pause_err = client.pause_sync("sf-demo-12345678").await.unwrap_err();
        assert!(
            pause_err.contains("not found"),
            "unexpected error: {pause_err}"
        );
    }

    #[tokio::test]
    async fn probe_version_reads_mock_binary() {
        let tmp = TempTestDir::new("version");
        let mock = tmp.write_mock_script(
            "mutagen",
            "#!/bin/sh\nif [ \"$1\" = \"version\" ]; then\n  echo \"0.18.1\"\n  exit 0\nfi\nexit 1\n",
        );
        let client = client_for(mock);
        assert_eq!(client.probe_version().await, Some("0.18.1".to_string()));
    }

    #[tokio::test]
    async fn timeout_protection_cancels_hung_mutagen_process() {
        let tmp = TempTestDir::new("timeout");
        let mock = tmp.write_mock_script("mutagen", "#!/bin/sh\nsleep 5\necho \"0.18.1\"\n");
        let client = MutagenClient::new(SyncConfig {
            mutagen_bin: mock.to_string_lossy().into_owned(),
            timeout_secs: 1,
            ..SyncConfig::default()
        });

        let start = std::time::Instant::now();
        assert_eq!(client.probe_version().await, None);
        assert!(
            start.elapsed() < Duration::from_secs(4),
            "timeout should fire quickly"
        );

        let err = client.flush_sync("sf-demo-12345678").await.unwrap_err();
        assert!(err.contains("timed out"), "unexpected error: {err}");
    }

    #[tokio::test]
    async fn create_sync_passes_exact_argv_and_sanitized_labels() {
        let tmp = TempTestDir::new("create");
        let local_repo = tmp.path.join("my repo");
        fs::create_dir_all(&local_repo).expect("create local repo dir");
        let argv_log = tmp.path.join("argv.log");

        let script = format!(
            "#!/bin/sh\n: > \"{}\"\nfor arg in \"$@\"; do\n  printf '%s\\n' \"$arg\" >> \"{}\"\ndone\n",
            argv_log.display(),
            argv_log.display()
        );
        let mock = tmp.write_mock_script("mutagen", &script);
        let client = MutagenClient::new(SyncConfig {
            mutagen_bin: mock.to_string_lossy().into_owned(),
            sync_mode: "two-way-resolved".into(),
            default_ignores: vec![".git".into(), "target".into()],
            timeout_secs: 10,
        });

        let req = CreateSyncRequest {
            session_id: SessionId::new("tencent:claude-abc:42"),
            host_id: HostId::new("tencent:gpu-1"),
            ssh_target: "ubuntu@gpu-1".into(),
            local_path: local_repo.to_string_lossy().into_owned(),
            remote_path: "/home/ubuntu/work/my repo".into(),
            extra_ignores: vec!["target".into(), "*.log".into()],
            workspace_host: None,
            workspace_group: None,
        };

        let record = client
            .create_sync(&req)
            .await
            .expect("create_sync should succeed");
        let expected_id = normalize_sync_name("tencent:claude-abc:42");
        assert_eq!(record.id, expected_id);
        assert_eq!(record.session_id, req.session_id);
        assert_eq!(record.host_id, req.host_id);
        assert_eq!(record.ssh_target, "ubuntu@gpu-1");
        assert_eq!(record.local_path, req.local_path);
        assert_eq!(record.remote_path, req.remote_path);
        assert!(!record.paused_by_suspend);
        assert!(record.created_ms > 0);

        let logged: Vec<String> = fs::read_to_string(&argv_log)
            .expect("read argv log")
            .lines()
            .map(ToString::to_string)
            .collect();

        let expected_argv = vec![
            "sync".to_string(),
            "create".to_string(),
            "--name".to_string(),
            expected_id,
            "--sync-mode".to_string(),
            "two-way-resolved".to_string(),
            "--label".to_string(),
            "starfane=1".to_string(),
            "--label".to_string(),
            format!(
                "starfane_session={}",
                sanitize_label_value("tencent:claude-abc:42")
            ),
            "--label".to_string(),
            format!("starfane_host={}", sanitize_label_value("tencent:gpu-1")),
            "--ignore".to_string(),
            ".git".to_string(),
            "--ignore".to_string(),
            "target".to_string(),
            "--ignore".to_string(),
            "*.log".to_string(),
            local_repo.to_string_lossy().into_owned(),
            "ubuntu@gpu-1:/home/ubuntu/work/my repo".to_string(),
        ];
        assert_eq!(logged, expected_argv);
        assert!(
            logged[9].starts_with("starfane_session=") && !logged[9].contains(':'),
            "session label must not contain colons: {}",
            logged[9]
        );
        assert!(
            logged[11].starts_with("starfane_host=") && !logged[11].contains(':'),
            "host label must not contain colons: {}",
            logged[11]
        );
    }

    #[tokio::test]
    async fn create_sync_rejects_invalid_paths_flags_and_control_chars() {
        let tmp = TempTestDir::new("validate");
        let valid_dir = tmp.path.join("valid-dir");
        fs::create_dir_all(&valid_dir).expect("create valid dir");
        let regular_file = tmp.path.join("plain.txt");
        fs::write(&regular_file, "hello").expect("create regular file");

        let invoked_marker = tmp.path.join("should-not-run");
        let script = format!("#!/bin/sh\ntouch \"{}\"\n", invoked_marker.display());
        let mock = tmp.write_mock_script("mutagen", &script);
        let client = client_for(mock);

        let base_req = || CreateSyncRequest {
            session_id: SessionId::new("gpu:sess-1"),
            host_id: HostId::new("gpu"),
            ssh_target: "ubuntu@gpu".into(),
            local_path: valid_dir.to_string_lossy().into_owned(),
            remote_path: "/srv/app".into(),
            extra_ignores: vec![],
            workspace_host: None,
            workspace_group: None,
        };

        // Non-existent local path.
        let mut r = base_req();
        r.local_path = tmp.path.join("does-not-exist").to_string_lossy().into();
        assert!(client.create_sync(&r).await.is_err());

        // Local path is a file, not a directory.
        let mut r = base_req();
        r.local_path = regular_file.to_string_lossy().into();
        assert!(client.create_sync(&r).await.is_err());

        // Leading '-' flag injection on local_path.
        let mut r = base_req();
        r.local_path = "-flag".into();
        assert!(client.create_sync(&r).await.is_err());

        // Leading '-' flag injection on ssh_target.
        let mut r = base_req();
        r.ssh_target = "-oProxyCommand=evil".into();
        assert!(client.create_sync(&r).await.is_err());

        // Whitespace / slash / control chars on ssh_target.
        for bad_target in ["", "ubuntu@gpu /etc", "ubuntu@gpu/path", "ubuntu@gpu\n"] {
            let mut r = base_req();
            r.ssh_target = bad_target.into();
            assert!(
                client.create_sync(&r).await.is_err(),
                "expected reject for ssh_target {bad_target:?}"
            );
        }

        // Leading '-' / empty / NUL / control chars on remote_path.
        for bad_remote in ["", "   ", "--evil", " -f", "/srv/app\0bad", "/srv/app\nbad"] {
            let mut r = base_req();
            r.remote_path = bad_remote.into();
            assert!(
                client.create_sync(&r).await.is_err(),
                "expected reject for remote_path {bad_remote:?}"
            );
        }

        // Leading '-' / control chars on extra_ignores.
        for bad_ignore in ["", "--all", "ok\n--all", "bad\0pat"] {
            let mut r = base_req();
            r.extra_ignores = vec![bad_ignore.into()];
            assert!(
                client.create_sync(&r).await.is_err(),
                "expected reject for ignore {bad_ignore:?}"
            );
        }

        // Empty or control char session_id / host_id.
        let mut r = base_req();
        r.session_id = SessionId::new("sess\n1");
        assert!(client.create_sync(&r).await.is_err());

        let mut r = base_req();
        r.host_id = HostId::new("");
        assert!(client.create_sync(&r).await.is_err());

        // Lifecycle flag injection rejected before spawning binary.
        assert!(client.terminate_sync("--all").await.is_err());
        assert!(client.pause_sync("-a").await.is_err());
        assert!(client.resume_sync("").await.is_err());
        assert!(client.flush_sync("bad name").await.is_err());

        assert!(
            !invoked_marker.exists(),
            "mutagen binary must never be spawned on validation failure"
        );
    }

    #[tokio::test]
    async fn list_mutagen_sessions_parses_empty_array_single_and_all_states() {
        let tmp = TempTestDir::new("list");
        let payload_file = tmp.path.join("payload.json");
        let script = format!(
            "#!/bin/sh\nif [ \"$1\" = \"sync\" ] && [ \"$2\" = \"list\" ] && [ \"$3\" = \"--template\" ] && [ \"$4\" = \"{{{{json .}}}}\" ]; then\n  cat \"{}\"\n  exit 0\nfi\necho \"unexpected args: $*\" >&2\nexit 2\n",
            payload_file.display()
        );
        let mock = tmp.write_mock_script("mutagen", &script);
        let client = client_for(mock);

        // 1. Empty stdout -> empty list.
        fs::write(&payload_file, "   \n").unwrap();
        assert!(client.list_mutagen_sessions().await.unwrap().is_empty());

        // 2. JSON null -> empty list.
        fs::write(&payload_file, "null\n").unwrap();
        assert!(client.list_mutagen_sessions().await.unwrap().is_empty());

        // 3. Single JSON object.
        fs::write(
            &payload_file,
            r#"{
  "session": {
    "identifier": "sync_single_1",
    "name": "sf-single-11112222",
    "alpha": { "protocol": "local", "path": "/Users/dev/app" },
    "beta": { "protocol": "ssh", "user": "ubuntu", "host": "gpu-1", "port": 2222, "path": "/srv/app" },
    "labels": { "starfane": "1" },
    "paused": false
  },
  "status": "watching",
  "lastError": ""
}"#,
        )
        .unwrap();
        let single = client.list_mutagen_sessions().await.unwrap();
        assert_eq!(single.len(), 1);
        assert_eq!(single[0].identifier, "sync_single_1");
        assert_eq!(single[0].name, "sf-single-11112222");
        assert_eq!(single[0].local_path, "/Users/dev/app");
        assert_eq!(single[0].ssh_target, "ubuntu@gpu-1:2222");
        assert_eq!(single[0].remote_path, "/srv/app");
        assert_eq!(single[0].status, SyncStateKind::Synced);
        assert_eq!(single[0].raw_status, "watching");
        assert_eq!(single[0].last_error, None);

        // 4. JSON array covering every SyncStateKind mapping.
        fs::write(
            &payload_file,
            r#"[
  {
    "session": { "identifier": "id1", "name": "s-watching", "paused": false,
      "alpha": { "path": "/a" }, "beta": { "host": "h1", "path": "/r" } },
    "status": "watching"
  },
  {
    "session": { "identifier": "id2", "name": "s-scanning", "paused": false },
    "status": "scanning"
  },
  {
    "session": { "identifier": "id3", "name": "s-staging-a", "paused": false },
    "status": "staging-alpha"
  },
  {
    "session": { "identifier": "id4", "name": "s-transitioning", "paused": false },
    "status": "transitioning"
  },
  {
    "session": { "identifier": "id5", "name": "s-connecting", "paused": false },
    "status": "connecting-beta"
  },
  {
    "session": { "identifier": "id6", "name": "s-disconnected", "paused": false },
    "status": "disconnected"
  },
  {
    "session": { "identifier": "id7", "name": "s-halted", "paused": false },
    "status": "halted-on-root-emptied",
    "lastError": "alpha root emptied"
  },
  {
    "session": { "identifier": "id8", "name": "s-conflict", "paused": false },
    "status": "watching",
    "conflicts": [{ "root": "README.md" }, { "root": "Cargo.toml" }]
  },
  {
    "session": { "identifier": "id9", "name": "s-paused", "paused": true },
    "status": "disconnected",
    "conflicts": [{ "root": "ignored-while-paused.txt" }]
  },
  {
    "session": { "identifier": "id10", "name": "s-unknown", "paused": false },
    "status": "future-exotic-state"
  }
]"#,
        )
        .unwrap();

        let all = client.list_mutagen_sessions().await.unwrap();
        let by_name: BTreeMap<_, _> = all.iter().map(|s| (s.name.as_str(), s)).collect();
        assert_eq!(by_name["s-watching"].status, SyncStateKind::Synced);
        assert_eq!(by_name["s-scanning"].status, SyncStateKind::Scanning);
        assert_eq!(by_name["s-staging-a"].status, SyncStateKind::Staging);
        assert_eq!(by_name["s-transitioning"].status, SyncStateKind::Staging);
        assert_eq!(by_name["s-connecting"].status, SyncStateKind::Connecting);
        assert_eq!(
            by_name["s-disconnected"].status,
            SyncStateKind::Disconnected
        );
        assert_eq!(by_name["s-halted"].status, SyncStateKind::Error);
        assert_eq!(
            by_name["s-halted"].last_error.as_deref(),
            Some("alpha root emptied")
        );
        assert_eq!(by_name["s-conflict"].status, SyncStateKind::Conflict);
        assert_eq!(by_name["s-conflict"].conflicts_count, 2);
        assert_eq!(by_name["s-paused"].status, SyncStateKind::Paused);
        assert!(by_name["s-paused"].paused);
        assert_eq!(by_name["s-unknown"].status, SyncStateKind::Unknown);

        // 5. Malformed JSON returns an explicit error.
        fs::write(&payload_file, "{not-valid-json").unwrap();
        assert!(client.list_mutagen_sessions().await.is_err());
    }

    #[test]
    fn merge_snapshots_combines_managed_missing_and_external_sessions() {
        let managed = vec![
            ManagedSyncRecord {
                id: "sf-live-11112222".into(),
                session_id: SessionId::new("gpu:s1"),
                host_id: HostId::new("gpu"),
                ssh_target: "ubuntu@gpu".into(),
                local_path: "/Users/dev/p1".into(),
                remote_path: "/srv/p1".into(),
                created_ms: 1000,
                paused_by_suspend: true,
                workspace_host: Some("local".into()),
                workspace_group: Some("learning".into()),
            },
            ManagedSyncRecord {
                id: "sf-missing-33334444".into(),
                session_id: SessionId::new("gpu:s2"),
                host_id: HostId::new("gpu"),
                ssh_target: "ubuntu@gpu".into(),
                local_path: "/Users/dev/p2".into(),
                remote_path: "/srv/p2".into(),
                created_ms: 2000,
                paused_by_suspend: false,
                workspace_host: None,
                workspace_group: None,
            },
        ];

        let raw = vec![
            MutagenRawSession {
                identifier: "sync_aaa".into(),
                name: "sf-live-11112222".into(),
                labels: BTreeMap::new(),
                local_path: "/Users/dev/p1".into(),
                ssh_target: "ubuntu@gpu".into(),
                remote_path: "/srv/p1".into(),
                raw_status: "disconnected".into(),
                status: SyncStateKind::Paused,
                paused: true,
                conflicts_count: 0,
                last_error: None,
            },
            MutagenRawSession {
                identifier: "sync_ext_999".into(),
                name: "".into(),
                labels: BTreeMap::new(),
                local_path: "/Users/dev/external".into(),
                ssh_target: "dev@box".into(),
                remote_path: "/home/dev/external".into(),
                raw_status: "watching".into(),
                status: SyncStateKind::Synced,
                paused: false,
                conflicts_count: 0,
                last_error: None,
            },
        ];

        let snaps = merge_snapshots(&managed, &raw, 99_999);
        assert_eq!(
            snaps,
            MutagenClient::merge_snapshots(&managed, &raw, 99_999)
        );
        assert_eq!(snaps.len(), 3);

        // Matched managed sync.
        assert_eq!(snaps[0].id, "sf-live-11112222");
        assert_eq!(snaps[0].session_id, Some(SessionId::new("gpu:s1")));
        assert_eq!(snaps[0].host_id, Some(HostId::new("gpu")));
        assert_eq!(snaps[0].status, SyncStateKind::Paused);
        assert!(snaps[0].paused);
        assert!(snaps[0].paused_by_suspend);
        assert_eq!(snaps[0].updated_ms, 99_999);

        // Managed sync missing from live Mutagen daemon.
        assert_eq!(snaps[1].id, "sf-missing-33334444");
        assert_eq!(snaps[1].session_id, Some(SessionId::new("gpu:s2")));
        assert_eq!(snaps[1].status, SyncStateKind::Disconnected);
        assert_eq!(snaps[1].raw_status, "missing");
        assert!(snaps[1].last_error.is_some());
        assert_eq!(snaps[1].updated_ms, 99_999);

        // External unmanaged Mutagen session.
        assert_eq!(snaps[2].id, "sync_ext_999");
        assert_eq!(snaps[2].session_id, None);
        assert_eq!(snaps[2].host_id, None);
        assert_eq!(snaps[2].status, SyncStateKind::Synced);
        assert!(!snaps[2].paused_by_suspend);
        assert_eq!(snaps[2].updated_ms, 99_999);
    }

    #[tokio::test]
    async fn lifecycle_commands_pause_resume_flush_terminate() {
        let tmp = TempTestDir::new("lifecycle");
        let log_file = tmp.path.join("calls.log");
        let script = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"{}\"\nif [ \"$2\" = \"flush\" ] && [ \"$3\" = \"sf-fail\" ]; then\n  echo \"flush failed\" >&2\n  exit 1\nfi\nexit 0\n",
            log_file.display()
        );
        let mock = tmp.write_mock_script("mutagen", &script);
        let client = client_for(mock);

        client.pause_sync("sf-demo-a1b2c3d4").await.unwrap();
        client.resume_sync("sf-demo-a1b2c3d4").await.unwrap();
        client.flush_sync("sf-demo-a1b2c3d4").await.unwrap();
        client.terminate_sync("sf-demo-a1b2c3d4").await.unwrap();

        let err = client.flush_sync("sf-fail").await.unwrap_err();
        assert!(err.contains("flush failed"), "unexpected error: {err}");

        let lines: Vec<String> = fs::read_to_string(&log_file)
            .unwrap()
            .lines()
            .map(ToString::to_string)
            .collect();
        assert_eq!(
            lines,
            vec![
                "sync pause sf-demo-a1b2c3d4",
                "sync resume sf-demo-a1b2c3d4",
                "sync flush sf-demo-a1b2c3d4",
                "sync terminate sf-demo-a1b2c3d4",
                "sync flush sf-fail",
            ]
        );
    }

    #[test]
    fn is_shared_sync_endpoint_detects_local_remote_and_id_sharing() {
        let rec_a = ManagedSyncRecord {
            id: "sf-a-11111111".into(),
            session_id: SessionId::new("gpu-a:s1"),
            host_id: HostId::new("gpu-a"),
            ssh_target: "ubuntu@gpu-a".into(),
            local_path: "/Users/dev/repo-a".into(),
            remote_path: "/srv/repo-a".into(),
            created_ms: 1,
            paused_by_suspend: false,
            workspace_host: None,
            workspace_group: None,
        };
        let rec_other_dir = ManagedSyncRecord {
            id: "sf-b-22222222".into(),
            session_id: SessionId::new("gpu-a:s2"),
            host_id: HostId::new("gpu-a"),
            ssh_target: "ubuntu@gpu-a".into(),
            local_path: "/Users/dev/repo-b".into(),
            remote_path: "/srv/repo-b".into(),
            created_ms: 2,
            paused_by_suspend: false,
            workspace_host: None,
            workspace_group: None,
        };
        let rec_other_host_same_remote_path = ManagedSyncRecord {
            id: "sf-c-33333333".into(),
            session_id: SessionId::new("gpu-b:s3"),
            host_id: HostId::new("gpu-b"),
            ssh_target: "ubuntu@gpu-b".into(),
            local_path: "/Users/dev/repo-c".into(),
            remote_path: "/srv/repo-a".into(),
            created_ms: 3,
            paused_by_suspend: false,
            workspace_host: None,
            workspace_group: None,
        };
        let rec_same_remote_trailing_slash = ManagedSyncRecord {
            id: "sf-d-44444444".into(),
            session_id: SessionId::new("gpu-a:s4"),
            host_id: HostId::new("gpu-a"),
            ssh_target: "ubuntu@gpu-a".into(),
            local_path: "/Users/dev/repo-d".into(),
            remote_path: "/srv/repo-a/".into(),
            created_ms: 4,
            paused_by_suspend: false,
            workspace_host: None,
            workspace_group: None,
        };
        let rec_same_local = ManagedSyncRecord {
            id: "sf-e-55555555".into(),
            session_id: SessionId::new("gpu-b:s5"),
            host_id: HostId::new("gpu-b"),
            ssh_target: "ubuntu@gpu-b".into(),
            local_path: "/Users/dev/repo-a/".into(),
            remote_path: "/srv/other".into(),
            created_ms: 5,
            paused_by_suspend: false,
            workspace_host: None,
            workspace_group: None,
        };

        // Only self or disjoint peers -> not shared.
        assert!(!is_shared_sync_endpoint(
            std::slice::from_ref(&rec_a),
            &rec_a
        ));
        assert!(!is_shared_sync_endpoint(
            &[
                rec_a.clone(),
                rec_other_dir.clone(),
                rec_other_host_same_remote_path.clone()
            ],
            &rec_a
        ));

        // Same host + remote path (ignoring trailing slash) -> shared.
        assert!(is_shared_sync_endpoint(
            &[rec_a.clone(), rec_same_remote_trailing_slash],
            &rec_a
        ));

        // Same local path (ignoring trailing slash) -> shared.
        assert!(MutagenClient::is_shared_sync_endpoint(
            &[rec_a.clone(), rec_same_local],
            &rec_a
        ));

        // Same Mutagen sync ID attached to a different session -> shared.
        let rec_same_id_other_session = ManagedSyncRecord {
            id: rec_a.id.clone(),
            session_id: SessionId::new("gpu-a:s9"),
            host_id: HostId::new("gpu-b"),
            ssh_target: "ubuntu@gpu-b".into(),
            local_path: "/Users/dev/different".into(),
            remote_path: "/srv/different".into(),
            created_ms: 6,
            paused_by_suspend: false,
            workspace_host: None,
            workspace_group: None,
        };
        assert!(is_shared_sync_endpoint(
            &[rec_a.clone(), rec_same_id_other_session],
            &rec_a
        ));
    }

    #[tokio::test]
    async fn overview_when_available_merges_version_and_live_sessions() {
        let tmp = TempTestDir::new("overview-ok");
        let mock = tmp.write_mock_script(
            "mutagen",
            r#"#!/bin/sh
if [ "$1" = "version" ]; then
  echo "0.18.1"
  exit 0
fi
if [ "$1" = "sync" ] && [ "$2" = "list" ]; then
  cat <<'EOF'
[{"session":{"identifier":"sync_1","name":"sf-one-a1b2c3d4","alpha":{"path":"/tmp/a"},"beta":{"user":"ubuntu","host":"gpu-1","path":"/srv/a"},"paused":false},"status":"watching"}]
EOF
  exit 0
fi
exit 1
"#,
        );
        let client = client_for(mock);
        let managed = vec![ManagedSyncRecord {
            id: "sf-one-a1b2c3d4".into(),
            session_id: SessionId::new("gpu-1:one"),
            host_id: HostId::new("gpu-1"),
            ssh_target: "ubuntu@gpu-1".into(),
            local_path: "/tmp/a".into(),
            remote_path: "/srv/a".into(),
            created_ms: 100,
            paused_by_suspend: false,
            workspace_host: Some("local".into()),
            workspace_group: Some("learning".into()),
        }];
        let ov = client.overview(&managed, 55_000).await;
        assert!(ov.available);
        assert_eq!(ov.version.as_deref(), Some("0.18.1"));
        assert_eq!(ov.syncs.len(), 1);
        assert_eq!(ov.syncs[0].status, SyncStateKind::Synced);
        assert_eq!(ov.syncs[0].updated_ms, 55_000);
        assert_eq!(ov.syncs[0].workspace_host.as_deref(), Some("local"));
        assert_eq!(ov.syncs[0].workspace_group.as_deref(), Some("learning"));
    }

    #[test]
    fn derive_remote_mirror_dir_is_deterministic_and_sanitized() {
        let p1 = derive_remote_mirror_dir("/Users/alice/", "/Users/bob/Work/My Repo/")
            .expect("valid mirror dir");
        let p2 = derive_remote_mirror_dir("/Users/alice", "/Users/bob/Work/My Repo")
            .expect("valid mirror dir normalized");
        assert_eq!(p1, p2);
        assert!(p1.starts_with("/Users/alice/.starfane/synced/My-Repo-"));
        assert_eq!(p1.rsplit('-').next().unwrap().len(), 8);
        assert!(derive_remote_mirror_dir("", "/tmp").is_err());
        assert!(derive_remote_mirror_dir("/home/u", "-flag").is_err());
    }

    #[test]
    fn parse_mutagen_list_handles_string_endpoints_ipv6_and_reversed_endpoints() {
        let json = r#"[
  {
    "identifier": "sync_str",
    "name": "str-ep",
    "alpha": "/Users/dev/local",
    "beta": "ubuntu@gpu-1:2222:/srv/app",
    "status": "staging-beta",
    "paused": false
  },
  {
    "identifier": "sync_v6",
    "name": "v6-ep",
    "alpha": "[::1]:2200:/srv/v6",
    "beta": "/Users/dev/v6-local",
    "status": "connecting-alpha",
    "paused": false
  }
]"#;
        let parsed = parse_mutagen_list_output(json).expect("parse string endpoints");
        assert_eq!(parsed.len(), 2);

        assert_eq!(parsed[0].local_path, "/Users/dev/local");
        assert_eq!(parsed[0].ssh_target, "ubuntu@gpu-1:2222");
        assert_eq!(parsed[0].remote_path, "/srv/app");
        assert_eq!(parsed[0].status, SyncStateKind::Staging);

        // Reversed alpha=ssh / beta=local normalized cleanly.
        assert_eq!(parsed[1].local_path, "/Users/dev/v6-local");
        assert_eq!(parsed[1].ssh_target, "[::1]:2200");
        assert_eq!(parsed[1].remote_path, "/srv/v6");
        assert_eq!(parsed[1].status, SyncStateKind::Connecting);
    }

    #[test]
    fn sync_config_validate_rejects_flag_and_control_injection() {
        let bad_bin = SyncConfig {
            mutagen_bin: "--evil".into(),
            ..SyncConfig::default()
        };
        assert!(bad_bin.validate().is_err());

        let bad_mode = SyncConfig {
            sync_mode: "--bad-mode".into(),
            ..SyncConfig::default()
        };
        assert!(bad_mode.validate().is_err());

        let bad_ignore = SyncConfig {
            default_ignores: vec![".git".into(), "-bad".into()],
            ..SyncConfig::default()
        };
        assert!(bad_ignore.validate().is_err());
    }
}
