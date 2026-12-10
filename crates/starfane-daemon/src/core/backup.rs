//! Native daemon bridge for `[tmux.backup]` periodic snapshots, startup restore,
//! multi-host SSH backup/restore, reboot protection, and manual backup/restore APIs.

use super::metrics::{canonical_external_session_id, resolve_claude_transcript_by_pids};
use super::{lock, Core};
use serde::{Deserialize, Serialize};
use starfane_proto::{
    id, AgentKind, ApiError, ErrorCode, HostId, HostKind, HostStatus, PaneId, SessionState,
    LOCAL_HOST_ID,
};
use starfane_tmux::{
    build_snapshot, capture_zellij_backup_sessions, list_snapshots, load_latest_snapshot,
    load_snapshot_file, restore_zellij_sessions, validate_resume_id, BackupSaveOutcome,
    DiscoverOptions, PaneAgentHint, RestoreMode, RestoreOptions, RestoreReport, SnapshotSummary,
    TerminalMux, TmuxBackupSnapshot,
};
use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostBackupOutcome {
    pub host_id: String,
    pub display_name: String,
    pub online: bool,
    #[serde(default)]
    pub working_count: usize,
    #[serde(default)]
    pub non_resumable_sessions: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(flatten)]
    pub outcome: BackupSaveOutcome,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AllHostsBackupReport {
    pub hosts: Vec<HostBackupOutcome>,
    pub saved_count: usize,
    pub failed_count: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostBackupStatus {
    pub host_id: String,
    pub display_name: String,
    pub kind: String,
    pub online: bool,
    pub live_session_count: usize,
    pub working_count: usize,
    pub has_snapshot: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_created_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_path: Option<String>,
    pub session_count: usize,
    pub window_count: usize,
    pub pane_count: usize,
    pub resumable_agent_count: usize,
    pub suspended_agent_count: usize,
    pub active_agent_count: usize,
    pub non_resumable_agent_count: usize,
    pub zellij_session_count: usize,
    pub non_resumable_sessions: Vec<String>,
    pub working_sessions: Vec<String>,
    pub reboot_restore_recommended: bool,
    pub auto_restore_on_reboot: bool,
}

fn host_kind_str(kind: HostKind) -> &'static str {
    match kind {
        HostKind::Local => "local",
        HostKind::Ssh => "ssh",
        HostKind::Peer => "peer",
    }
}

fn validate_remote_backup_host_id(raw: &str) -> Result<&str, ApiError> {
    let hid = raw.trim();
    if hid.is_empty()
        || hid == LOCAL_HOST_ID
        || hid == "."
        || hid == ".."
        || hid == "zj"
        || hid.contains("..")
        || hid.contains(['/', '\\', ':', '\0'])
        || hid.chars().any(|c| c.is_control() || c.is_whitespace())
        || Path::new(hid).components().count() != 1
    {
        return Err(ApiError::bad_request(format!(
            "invalid backup host_id {raw:?}"
        )));
    }
    Ok(hid)
}

pub(crate) fn remote_host_backups_dir(base_dir: &Path, host_id: &str) -> Result<PathBuf, ApiError> {
    let safe_hid = validate_remote_backup_host_id(host_id)?;
    Ok(base_dir.join("hosts").join(safe_hid))
}

fn load_disk_snapshot_api(path: PathBuf) -> Result<(PathBuf, TmuxBackupSnapshot), ApiError> {
    let snap = load_snapshot_file(&path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            ApiError::not_found(format!("tmux backup not found: {}", path.display()))
        } else {
            ApiError::bad_request(format!("unreadable backup {}: {e}", path.display()))
        }
    })?;
    Ok((path, snap))
}

fn resolve_backup_file_path(dir: &Path, raw: &str) -> Result<PathBuf, ApiError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ApiError::bad_request("backup file path cannot be empty"));
    }
    let p = Path::new(trimmed);
    if p.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(ApiError::bad_request("backup path must not contain `..`"));
    }
    if p.is_absolute() {
        return Ok(p.to_path_buf());
    }
    if p.components().count() != 1 {
        return Err(ApiError::bad_request(
            "relative backup file must be a snapshot filename inside tmux-backups",
        ));
    }
    Ok(dir.join(p))
}

fn should_auto_restore_snapshot(
    snap: &TmuxBackupSnapshot,
    live_tmux_sessions: Option<&[String]>,
    live_zellij_sessions: Option<&[String]>,
) -> bool {
    let need_tmux =
        !snap.sessions.is_empty() && live_tmux_sessions.is_some_and(|sessions| sessions.is_empty());
    let need_zellij = !snap.zellij_sessions.is_empty()
        && live_zellij_sessions.is_some_and(|sessions| sessions.is_empty());
    need_tmux || need_zellij
}

fn empty_restore_report(dry_run: bool) -> RestoreReport {
    RestoreReport {
        dry_run,
        ..Default::default()
    }
}

fn snapshot_non_resumable_sessions(snap: &TmuxBackupSnapshot) -> Vec<String> {
    let mut out = Vec::new();
    for sess in &snap.sessions {
        for win in &sess.windows {
            for pane in &win.panes {
                if let Some(agent) = pane.agent.filter(|a| a.is_coding_agent()) {
                    let valid = pane
                        .resume_id
                        .as_deref()
                        .map(str::trim)
                        .is_some_and(validate_resume_id);
                    if !valid {
                        out.push(format!("{}:{} ({})", sess.name, win.name, agent));
                    }
                }
            }
        }
    }
    for zj in &snap.zellij_sessions {
        for pane in &zj.panes {
            if let Some(agent) = pane.agent.filter(|a| a.is_coding_agent()) {
                let valid = pane
                    .resume_id
                    .as_deref()
                    .map(str::trim)
                    .is_some_and(validate_resume_id);
                if !valid {
                    let label = if pane.title.trim().is_empty() {
                        pane.pane_id.as_str()
                    } else {
                        pane.title.trim()
                    };
                    out.push(format!("zj:{}:{} ({})", zj.name, label, agent));
                }
            }
        }
    }
    out
}

struct HostLiveBackupMeta {
    display_name: String,
    kind: HostKind,
    online: bool,
    live_session_count: usize,
    working_count: usize,
    working_sessions: Vec<String>,
    live_non_resumable_sessions: Vec<String>,
    hints: HashMap<PaneId, PaneAgentHint>,
}

impl Core {
    pub fn tmux_backups_dir(&self) -> PathBuf {
        self.inner.state_dir.join("tmux-backups")
    }

    pub(crate) fn normalize_backup_host_id(
        &self,
        host_id: Option<&str>,
    ) -> Result<String, ApiError> {
        let Some(raw) = host_id.map(str::trim).filter(|s| !s.is_empty()) else {
            return Ok(LOCAL_HOST_ID.to_string());
        };
        if raw == LOCAL_HOST_ID {
            return Ok(LOCAL_HOST_ID.to_string());
        }
        let safe = validate_remote_backup_host_id(raw)?;
        Ok(safe.to_string())
    }

    pub fn host_tmux_backups_dir(&self, host_id: Option<&str>) -> Result<PathBuf, ApiError> {
        let hid = self.normalize_backup_host_id(host_id)?;
        if hid == LOCAL_HOST_ID {
            Ok(self.tmux_backups_dir())
        } else {
            remote_host_backups_dir(&self.tmux_backups_dir(), &hid)
        }
    }

    pub fn restore_options_with_mode(
        &self,
        restore_agents: Option<bool>,
        restore_mode: Option<RestoreMode>,
        dry_run: bool,
    ) -> RestoreOptions {
        let cfg = &self.inner.cfg;
        RestoreOptions {
            restore_agents: restore_agents.unwrap_or(cfg.tmux.backup.restore_agents),
            restore_mode: restore_mode.unwrap_or(cfg.tmux.backup.restore_mode),
            restore_bypass_permissions: cfg.tmux.backup.restore_bypass_permissions,
            dry_run,
            claude_bin: cfg.agent_bin(AgentKind::Claude),
            codex_bin: cfg.agent_bin(AgentKind::Codex),
            agy_bin: cfg.agent_bin(AgentKind::Agy),
            dsh_bin: cfg.agent_bin(AgentKind::Dsh),
            starfane_bin: std::env::current_exe()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|_| "starfane".into()),
        }
    }

    pub fn restore_options(&self, restore_agents: Option<bool>, dry_run: bool) -> RestoreOptions {
        self.restore_options_with_mode(restore_agents, None, dry_run)
    }

    fn collect_host_live_meta_locked(
        &self,
        st: &super::state::State,
        host_id: &str,
    ) -> HostLiveBackupMeta {
        let hid = HostId::new(host_id);
        let display_name = st
            .host_display_names
            .get(&hid)
            .cloned()
            .or_else(|| st.hosts.get(&hid).map(|h| h.display_name.clone()))
            .or_else(|| {
                (host_id != LOCAL_HOST_ID)
                    .then(|| {
                        self.inner
                            .remote_nodes
                            .get(&hid)
                            .map(|p| p.default_display_name().to_string())
                    })
                    .flatten()
            })
            .unwrap_or_else(|| host_id.to_string());
        let kind = if host_id == LOCAL_HOST_ID {
            HostKind::Local
        } else {
            self.inner
                .remote_nodes
                .get(&hid)
                .map(|p| p.kind())
                .or_else(|| st.hosts.get(&hid).map(|h| h.kind))
                .unwrap_or(HostKind::Ssh)
        };
        let online = if host_id == LOCAL_HOST_ID {
            true
        } else {
            st.hosts
                .get(&hid)
                .is_some_and(|h| h.status == HostStatus::Online)
        };

        let mut live_session_count = 0usize;
        let mut working_count = 0usize;
        let mut working_sessions = Vec::new();
        let mut live_non_resumable_sessions = Vec::new();
        let mut ranked: HashMap<PaneId, (bool, u64, PaneAgentHint)> = HashMap::new();

        for s in st.sessions.values() {
            if s.is_subagent || s.state == SessionState::Ended || s.effective_host_id() != host_id {
                continue;
            }
            live_session_count += 1;
            let label = s
                .tmux_label
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .or_else(|| {
                    s.tmux_target
                        .as_deref()
                        .map(str::trim)
                        .filter(|v| !v.is_empty())
                })
                .unwrap_or_else(|| s.session_id.as_str());
            let display_sess = format!("{label} ({})", s.agent);

            if matches!(s.state, SessionState::Working | SessionState::Starting) {
                working_count += 1;
                working_sessions.push(display_sess.clone());
            }

            if s.agent.is_shell() {
                continue;
            }
            let resume_id = s
                .resume_id
                .as_deref()
                .map(str::trim)
                .filter(|id| validate_resume_id(id))
                .map(str::to_string)
                .or_else(|| {
                    canonical_external_session_id(s).and_then(|raw| {
                        let t = raw.trim();
                        let stripped = if host_id != LOCAL_HOST_ID {
                            t.strip_prefix(&format!("{host_id}:")).unwrap_or(t)
                        } else {
                            t
                        };
                        validate_resume_id(stripped).then(|| stripped.to_string())
                    })
                });
            if resume_id.is_none() {
                live_non_resumable_sessions.push(display_sess);
            }
            let Some(pane) = s.pane.as_ref() else {
                continue;
            };
            let is_real = !s.discovered_only;
            let replace = ranked
                .get(pane)
                .is_none_or(|(prev_real, prev_ms, prev_hint)| {
                    (is_real && !*prev_real)
                        || (is_real == *prev_real
                            && ((resume_id.is_some() && prev_hint.resume_id.is_none())
                                || s.last_event_ms > *prev_ms))
                });
            if replace {
                ranked.insert(
                    pane.clone(),
                    (
                        is_real,
                        s.last_event_ms,
                        PaneAgentHint {
                            agent: s.agent,
                            resume_id,
                            model: s.model.clone(),
                            effort: s.effort.clone(),
                            suspended: s.state == SessionState::Suspended,
                        },
                    ),
                );
            }
        }
        working_sessions.sort();
        live_non_resumable_sessions.sort();
        let hints = ranked.into_iter().map(|(k, (_, _, h))| (k, h)).collect();

        HostLiveBackupMeta {
            display_name,
            kind,
            online,
            live_session_count,
            working_count,
            working_sessions,
            live_non_resumable_sessions,
            hints,
        }
    }

    fn ordered_backup_host_ids(&self) -> Vec<String> {
        let mut out = vec![LOCAL_HOST_ID.to_string()];
        let mut seen: HashSet<String> = HashSet::new();
        seen.insert(LOCAL_HOST_ID.to_string());
        for node in &self.inner.cfg.nodes {
            if !node.enabled {
                continue;
            }
            let trimmed = node.id.trim();
            if trimmed.is_empty() || seen.contains(trimmed) {
                continue;
            }
            if self.inner.remote_nodes.contains_key(&HostId::new(trimmed)) {
                seen.insert(trimmed.to_string());
                out.push(trimmed.to_string());
            }
        }
        let mut extra: Vec<String> = self
            .inner
            .remote_nodes
            .keys()
            .map(|h| h.as_str().to_string())
            .filter(|id| !seen.contains(id))
            .collect();
        extra.sort();
        out.extend(extra);
        out
    }

    /// Capture the current local tmux + Zellij layouts and active coding-agent resume IDs into `<state>/tmux-backups/`.
    pub async fn backup_tmux(&self, force: bool) -> Result<BackupSaveOutcome, ApiError> {
        self.backup_tmux_inner(force, false)
            .await
            .map(|(out, _)| out)
    }

    /// Fast shutdown snapshot using in-memory daemon session hints without re-running `ps`/`lsof`.
    pub(crate) async fn backup_tmux_for_shutdown(&self) -> Result<BackupSaveOutcome, ApiError> {
        self.backup_tmux_inner(false, true)
            .await
            .map(|(out, _)| out)
    }

    pub async fn backup_host_tmux(
        &self,
        host_id: Option<&str>,
        force: bool,
    ) -> Result<HostBackupOutcome, ApiError> {
        let hid_str = self.normalize_backup_host_id(host_id)?;
        if hid_str == LOCAL_HOST_ID {
            let meta = {
                let st = lock(&self.inner.state);
                self.collect_host_live_meta_locked(&st, LOCAL_HOST_ID)
            };
            let (outcome, snap) = self.backup_tmux_inner(force, false).await?;
            let non_resumable_sessions = snapshot_non_resumable_sessions(&snap);
            return Ok(HostBackupOutcome {
                host_id: LOCAL_HOST_ID.to_string(),
                display_name: meta.display_name,
                online: true,
                working_count: meta.working_count,
                non_resumable_sessions,
                error: None,
                outcome,
            });
        }

        let _ = validate_remote_backup_host_id(&hid_str)?;
        let hid = HostId::new(&hid_str);
        let provider = self
            .inner
            .remote_nodes
            .get(&hid)
            .cloned()
            .ok_or_else(|| ApiError::not_found(format!("unknown remote host {hid_str}")))?;
        let meta = {
            let st = lock(&self.inner.state);
            self.collect_host_live_meta_locked(&st, &hid_str)
        };
        let exclude = self.inner.cfg.tmux.backup.exclude_sessions.clone();
        let now_ms = starfane_proto::id::now_ms();
        let snap = provider
            .capture_backup_snapshot(&meta.hints, &exclude, now_ms)
            .await?;
        let non_resumable_sessions = snapshot_non_resumable_sessions(&snap);
        let max_snapshots = self.inner.cfg.tmux.backup.max_snapshots;
        let store = self.inner.store.clone();
        let hid_save = hid_str.clone();
        let outcome = tokio::task::spawn_blocking(move || {
            store
                .save_tmux_snapshot_with_guard(&hid_save, &snap, max_snapshots, force)
                .map_err(|e| ApiError::internal(format!("save remote tmux backup: {e}")))
        })
        .await
        .map_err(|e| ApiError::internal(format!("remote backup save task failed: {e}")))??;

        Ok(HostBackupOutcome {
            host_id: hid_str,
            display_name: meta.display_name,
            online: true,
            working_count: meta.working_count,
            non_resumable_sessions,
            error: None,
            outcome,
        })
    }

    pub async fn backup_all_hosts_tmux(&self, force: bool) -> AllHostsBackupReport {
        let mut target_hosts = Vec::new();
        for hid in self.ordered_backup_host_ids() {
            if hid == LOCAL_HOST_ID {
                target_hosts.push(hid);
                continue;
            }
            if let Some(provider) = self.inner.remote_nodes.get(&HostId::new(&hid)) {
                if provider.kind() == HostKind::Ssh {
                    target_hosts.push(hid);
                }
            }
        }

        let mut join_set = tokio::task::JoinSet::new();
        for hid in &target_hosts {
            let core = self.clone();
            let hid_owned = hid.clone();
            join_set.spawn(async move {
                let res = core.backup_host_tmux(Some(&hid_owned), force).await;
                (hid_owned, res)
            });
        }

        let mut results: HashMap<String, Result<HostBackupOutcome, ApiError>> =
            HashMap::with_capacity(target_hosts.len());
        while let Some(joined) = join_set.join_next().await {
            match joined {
                Ok((hid, res)) => {
                    results.insert(hid, res);
                }
                Err(e) => {
                    log::warn!("backup_all_hosts_tmux task join error: {e}");
                }
            }
        }

        let mut hosts = Vec::with_capacity(target_hosts.len());
        let mut saved_count = 0usize;
        let mut failed_count = 0usize;

        for hid in target_hosts {
            match results.remove(&hid) {
                Some(Ok(h)) => {
                    if h.outcome.saved {
                        saved_count += 1;
                    }
                    hosts.push(h);
                }
                Some(Err(err)) => {
                    failed_count += 1;
                    let meta = {
                        let st = lock(&self.inner.state);
                        self.collect_host_live_meta_locked(&st, &hid)
                    };
                    let latest_path = self.latest_backup_locator_for_host(&hid);
                    hosts.push(HostBackupOutcome {
                        host_id: hid,
                        display_name: meta.display_name,
                        online: meta.online,
                        working_count: meta.working_count,
                        non_resumable_sessions: Vec::new(),
                        error: Some(err.message),
                        outcome: BackupSaveOutcome {
                            latest_path,
                            ..Default::default()
                        },
                    });
                }
                None => {
                    failed_count += 1;
                    let meta = {
                        let st = lock(&self.inner.state);
                        self.collect_host_live_meta_locked(&st, &hid)
                    };
                    let latest_path = self.latest_backup_locator_for_host(&hid);
                    hosts.push(HostBackupOutcome {
                        host_id: hid,
                        display_name: meta.display_name,
                        online: meta.online,
                        working_count: meta.working_count,
                        non_resumable_sessions: Vec::new(),
                        error: Some("backup task terminated unexpectedly".to_string()),
                        outcome: BackupSaveOutcome {
                            latest_path,
                            ..Default::default()
                        },
                    });
                }
            }
        }

        AllHostsBackupReport {
            hosts,
            saved_count,
            failed_count,
        }
    }

    fn latest_backup_locator_for_host(&self, host_id: &str) -> PathBuf {
        crate::db::format_db_snapshot_locator(&self.inner.store.db_path(), host_id, "latest.json")
    }

    fn load_host_latest_snapshot_with_fallback(
        &self,
        host_id: &str,
    ) -> std::io::Result<Option<(PathBuf, TmuxBackupSnapshot)>> {
        if let Some(found) = self.inner.store.load_latest_tmux_snapshot(host_id)? {
            return Ok(Some(found));
        }
        if let Ok(dir) = self.host_tmux_backups_dir(Some(host_id)) {
            if let Some(found) = load_latest_snapshot(&dir)? {
                return Ok(Some(found));
            }
        }
        Ok(None)
    }

    async fn backup_tmux_inner(
        &self,
        force: bool,
        fast_state_hints_only: bool,
    ) -> Result<(BackupSaveOutcome, TmuxBackupSnapshot), ApiError> {
        let hints_from_state = {
            let st = lock(&self.inner.state);
            self.collect_host_live_meta_locked(&st, LOCAL_HOST_ID).hints
        };

        let core = self.clone();
        let max_snapshots = self.inner.cfg.tmux.backup.max_snapshots;
        let exclude = self.inner.cfg.tmux.backup.exclude_sessions.clone();
        let now_ms = starfane_proto::id::now_ms();

        tokio::task::spawn_blocking(move || {
            let has_zellij = core.inner.mux.zellij.is_some();
            let tmux_res = (|| -> Result<_, ApiError> {
                let windows = core.inner.tmux.list_windows().map_err(|e| {
                    ApiError::new(ErrorCode::Unavailable, format!("tmux list-windows: {e}"))
                })?;
                let panes = core.inner.tmux.list_panes().map_err(|e| {
                    ApiError::new(ErrorCode::Unavailable, format!("tmux list-panes: {e}"))
                })?;
                let clients = core.inner.tmux.list_clients().map_err(|e| {
                    ApiError::new(ErrorCode::Unavailable, format!("tmux list-clients: {e}"))
                })?;
                Ok((windows, panes, clients))
            })();
            let (windows, panes, clients, tmux_ok) = match tmux_res {
                Ok((w, p, c)) => (w, p, c, true),
                Err(e) if has_zellij => {
                    log::warn!(
                        "tmux backup capture skipped (zellij mux active): {}",
                        e.message
                    );
                    (Vec::new(), Vec::new(), Vec::new(), false)
                }
                Err(e) => return Err(e),
            };
            let mut hints = hints_from_state;
            if !fast_state_hints_only {
                let discovered = if panes.is_empty() {
                    Vec::new()
                } else {
                    core.inner.tmux.discover_panes_from(
                        &panes,
                        DiscoverOptions {
                            include_shell_panes: false,
                        },
                    )
                };
                for dp in discovered {
                    if dp.pane_dead || dp.agent.is_shell() {
                        continue;
                    }
                    let fallback_resume = match dp.agent {
                        AgentKind::Claude => {
                            if dp.suspended_waiter {
                                dp.codex_resume_id.clone()
                            } else {
                                resolve_claude_transcript_by_pids(&dp.subtree_pids)
                                    .map(|(sid, _)| sid)
                                    .or_else(|| dp.codex_resume_id.clone())
                            }
                        }
                        AgentKind::Codex | AgentKind::Agy | AgentKind::Dsh => {
                            dp.codex_resume_id.clone()
                        }
                        AgentKind::Shell => None,
                    };
                    match hints.get_mut(&dp.pane_id) {
                        Some(existing) if existing.agent == dp.agent => {
                            if existing.resume_id.is_none() {
                                existing.resume_id = fallback_resume;
                            }
                            if existing.model.is_none() {
                                existing.model = dp.model;
                            }
                            if existing.effort.is_none() {
                                existing.effort = dp.effort;
                            }
                            if dp.suspended_waiter {
                                existing.suspended = true;
                            }
                        }
                        Some(_) if dp.suspended_waiter => {
                            hints.insert(
                                dp.pane_id,
                                PaneAgentHint {
                                    agent: dp.agent,
                                    resume_id: fallback_resume,
                                    model: dp.model,
                                    effort: dp.effort,
                                    suspended: true,
                                },
                            );
                        }
                        Some(_) => {}
                        None => {
                            hints.insert(
                                dp.pane_id,
                                PaneAgentHint {
                                    agent: dp.agent,
                                    resume_id: fallback_resume,
                                    model: dp.model,
                                    effort: dp.effort,
                                    suspended: dp.suspended_waiter,
                                },
                            );
                        }
                    }
                }

                if let Some(ref zj) = core.inner.mux.zellij {
                    if let Ok(zj_panes) = zj.list_panes() {
                        for dp in zj.discover_panes_from(
                            &zj_panes,
                            DiscoverOptions {
                                include_shell_panes: false,
                            },
                        ) {
                            if dp.pane_dead || dp.agent.is_shell() {
                                continue;
                            }
                            let fallback_resume = match dp.agent {
                                AgentKind::Codex
                                | AgentKind::Claude
                                | AgentKind::Agy
                                | AgentKind::Dsh => dp.codex_resume_id.clone(),
                                AgentKind::Shell => None,
                            };
                            match hints.get_mut(&dp.pane_id) {
                                Some(existing) if existing.agent == dp.agent => {
                                    if existing.resume_id.is_none() {
                                        existing.resume_id = fallback_resume;
                                    }
                                    if existing.model.is_none() {
                                        existing.model = dp.model;
                                    }
                                    if existing.effort.is_none() {
                                        existing.effort = dp.effort;
                                    }
                                }
                                Some(_) => {}
                                None => {
                                    hints.insert(
                                        dp.pane_id,
                                        PaneAgentHint {
                                            agent: dp.agent,
                                            resume_id: fallback_resume,
                                            model: dp.model,
                                            effort: dp.effort,
                                            suspended: false,
                                        },
                                    );
                                }
                            }
                        }
                    }
                }
            }

            let mut snap = build_snapshot(&windows, &panes, &clients, &hints, &exclude, now_ms);
            if let Some(ref zj) = core.inner.mux.zellij {
                match capture_zellij_backup_sessions(zj, &hints) {
                    Ok(mut zj_sessions) => {
                        if !exclude.is_empty() {
                            let exclude_set: HashSet<&str> =
                                exclude.iter().map(String::as_str).collect();
                            zj_sessions.retain(|s| !exclude_set.contains(s.name.as_str()));
                        }
                        snap.zellij_sessions = zj_sessions;
                    }
                    Err(e) => {
                        if !tmux_ok {
                            return Err(ApiError::new(
                                ErrorCode::Unavailable,
                                format!("zellij backup capture failed: {e}"),
                            ));
                        }
                        log::warn!("zellij backup capture skipped (tmux succeeded): {e}");
                    }
                }
            }
            let outcome = core
                .inner
                .store
                .save_tmux_snapshot_with_guard(LOCAL_HOST_ID, &snap, max_snapshots, force)
                .map_err(|e| ApiError::internal(format!("save tmux backup: {e}")))?;
            Ok((outcome, snap))
        })
        .await
        .map_err(|e| ApiError::internal(format!("backup task failed: {e}")))?
    }

    /// Restore local tmux and Zellij sessions, split layouts, and optional agents.
    pub async fn restore_tmux(
        &self,
        file: Option<String>,
        restore_agents: Option<bool>,
        dry_run: bool,
    ) -> Result<RestoreReport, ApiError> {
        self.restore_host_tmux(None, file, restore_agents, None, dry_run)
            .await
    }

    /// Restore tmux and Zellij sessions for `local` or a configured remote host (`host_id`).
    pub async fn restore_host_tmux(
        &self,
        host_id: Option<&str>,
        file: Option<String>,
        restore_agents: Option<bool>,
        restore_mode: Option<RestoreMode>,
        dry_run: bool,
    ) -> Result<RestoreReport, ApiError> {
        let hid_str = self.normalize_backup_host_id(host_id)?;
        let dir = self.host_tmux_backups_dir(Some(&hid_str))?;
        let remote_provider =
            if hid_str == LOCAL_HOST_ID {
                None
            } else {
                let hid = HostId::new(&hid_str);
                let p =
                    self.inner.remote_nodes.get(&hid).cloned().ok_or_else(|| {
                        ApiError::not_found(format!("unknown remote host {hid_str}"))
                    })?;
                Some((hid, p))
            };

        let (path, snap) = match file.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(raw) => {
                if let Some((loc_host, file_name)) = crate::db::parse_db_snapshot_locator(raw) {
                    if loc_host != hid_str {
                        return Err(ApiError::bad_request(format!(
                            "tmux backup locator belongs to host {loc_host}, not {hid_str}"
                        )));
                    }
                    self.inner
                        .store
                        .load_tmux_snapshot_by_name(&loc_host, &file_name)
                        .map_err(|e| ApiError::internal(format!("load tmux backup: {e}")))?
                        .ok_or_else(|| {
                            ApiError::not_found(format!("tmux backup not found: {raw}"))
                        })?
                } else {
                    let p = resolve_backup_file_path(&dir, raw)?;
                    let is_bare_name =
                        !Path::new(raw).is_absolute() && !raw.contains('/') && !raw.contains('\\');
                    if is_bare_name {
                        match self
                            .inner
                            .store
                            .load_tmux_snapshot_by_name(&hid_str, raw)
                            .map_err(|e| ApiError::internal(format!("load tmux backup: {e}")))?
                        {
                            Some(found) => found,
                            None => load_disk_snapshot_api(p)?,
                        }
                    } else {
                        load_disk_snapshot_api(p)?
                    }
                }
            }
            None => self
                .load_host_latest_snapshot_with_fallback(&hid_str)
                .map_err(|e| ApiError::internal(format!("load latest tmux backup: {e}")))?
                .ok_or_else(|| {
                    ApiError::not_found(format!("no tmux backup snapshot found for {hid_str}"))
                })?,
        };

        let opts = self.restore_options_with_mode(restore_agents, restore_mode, dry_run);

        if let Some((hid, provider)) = remote_provider {
            let mut report = provider.restore_backup_snapshot(&snap, &opts).await?;
            report.snapshot_path = Some(path);
            if !dry_run
                && (!report.restored_sessions.is_empty()
                    || report.restored_panes > 0
                    || !report.restored_zellij_sessions.is_empty())
            {
                self.rebind_restored_agents(hid.as_str(), &report);
                self.sync_remote_host(&hid).await;
            }
            return Ok(report);
        }

        let core = self.clone();
        let mut report = tokio::task::spawn_blocking(move || {
            let mut rep = if snap.sessions.is_empty() && !snap.zellij_sessions.is_empty() {
                match core.inner.tmux.restore_snapshot(&snap, &opts) {
                    Ok(r) => r,
                    Err(e) if core.inner.mux.zellij.is_some() => {
                        log::debug!("tmux restore skipped (no tmux sessions in snapshot): {e}");
                        empty_restore_report(opts.dry_run)
                    }
                    Err(e) => {
                        return Err(ApiError::new(
                            ErrorCode::Unavailable,
                            format!("tmux restore: {e}"),
                        ));
                    }
                }
            } else {
                core.inner
                    .tmux
                    .restore_snapshot(&snap, &opts)
                    .map_err(|e| {
                        ApiError::new(ErrorCode::Unavailable, format!("tmux restore: {e}"))
                    })?
            };

            if !snap.zellij_sessions.is_empty() {
                if let Some(ref zj) = core.inner.mux.zellij {
                    let (restored, skipped, warnings) =
                        restore_zellij_sessions(zj, &snap.zellij_sessions, &opts);
                    rep.restored_zellij_sessions = restored;
                    rep.skipped_zellij_sessions = skipped;
                    rep.zellij_warnings = warnings;
                } else {
                    rep.zellij_warnings.push(format!(
                        "skipped {} zellij session(s): local zellij mux is disabled or unavailable",
                        snap.zellij_sessions.len()
                    ));
                }
            }
            Ok::<_, ApiError>(rep)
        })
        .await
        .map_err(|e| ApiError::internal(format!("restore task failed: {e}")))??;
        report.snapshot_path = Some(path);

        if !dry_run
            && (!report.restored_sessions.is_empty()
                || report.restored_panes > 0
                || !report.restored_zellij_sessions.is_empty())
        {
            self.rebind_restored_agents(LOCAL_HOST_ID, &report);
            self.sync_discovered_panes().await;
        }
        Ok(report)
    }

    fn rebind_restored_agents(&self, host_id: &str, report: &RestoreReport) {
        if report.resumed_agents.is_empty() {
            return;
        }
        let now_ms = id::now_ms();
        let restored_tmux_set: HashSet<&str> = report
            .restored_sessions
            .iter()
            .map(String::as_str)
            .collect();
        let mut updates = Vec::new();
        {
            let mut st = lock(&self.inner.state);
            for s in st.sessions.values_mut() {
                if s.is_subagent || s.effective_host_id() != host_id {
                    continue;
                }
                let in_restored_sess = s
                    .tmux_target
                    .as_deref()
                    .and_then(|t| t.split(':').next())
                    .is_some_and(|sn| restored_tmux_set.contains(sn));
                if in_restored_sess && s.pane.is_some() {
                    s.pane = None;
                }
            }
            let hid_obj = HostId::new(host_id);
            for ra in &report.resumed_agents {
                let Some(raw_pid) = ra
                    .pane_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|p| !p.is_empty())
                else {
                    continue;
                };
                let qual_pane = if host_id == LOCAL_HOST_ID {
                    PaneId::new(raw_pid)
                } else {
                    starfane_tmux::qualify_host_pane(&hid_obj, &PaneId::new(raw_pid))
                };
                let rid = ra.resume_id.trim();
                let found_sid = st
                    .sessions
                    .values()
                    .filter(|s| {
                        !s.is_subagent
                            && s.effective_host_id() == host_id
                            && s.agent == ra.agent
                            && (s.session_id.as_str() == rid
                                || s.resume_id.as_deref() == Some(rid)
                                || canonical_external_session_id(s).as_deref() == Some(rid))
                    })
                    .max_by_key(|s| (!s.discovered_only, s.last_event_ms))
                    .map(|s| s.session_id.clone());
                if let Some(sid) = found_sid {
                    if let Some(rec) = st.sessions.get_mut(&sid) {
                        rec.pane = Some(qual_pane);
                        rec.resume_id = Some(rid.to_string());
                        rec.tmux_label = Some(format!("{}-{}", ra.session_name, ra.window_name));
                        rec.state = if ra.restored_suspended {
                            if rec.suspended_at_ms.is_none() {
                                rec.suspended_at_ms = Some(now_ms);
                            }
                            SessionState::Suspended
                        } else {
                            rec.suspended_at_ms = None;
                            SessionState::Starting
                        };
                        rec.state_since_ms = now_ms;
                        rec.last_error = None;
                        updates.push(rec.clone());
                    }
                }
            }
        }
        if !updates.is_empty() {
            self.mark_dirty();
            for u in updates {
                self.publish_session(u);
            }
        }
    }

    pub async fn list_tmux_backups(&self) -> Result<Vec<SnapshotSummary>, ApiError> {
        self.list_host_backups(None).await
    }

    pub async fn list_host_backups(
        &self,
        host_id: Option<&str>,
    ) -> Result<Vec<SnapshotSummary>, ApiError> {
        let hid_str = self.normalize_backup_host_id(host_id)?;
        let dir = self.host_tmux_backups_dir(Some(&hid_str))?;
        let known_host = hid_str == LOCAL_HOST_ID
            || self.inner.remote_nodes.contains_key(&HostId::new(&hid_str));
        let store = self.inner.store.clone();
        let hid_for_task = hid_str.clone();
        tokio::task::spawn_blocking(move || {
            let db_list = store
                .list_tmux_snapshots(&hid_for_task)
                .map_err(|e| ApiError::internal(format!("list tmux backups: {e}")))?;
            if !db_list.is_empty() {
                return Ok(db_list);
            }
            if !known_host && !dir.is_dir() {
                return Err(ApiError::not_found(format!(
                    "unknown remote host {hid_for_task}"
                )));
            }
            list_snapshots(&dir).map_err(|e| ApiError::internal(format!("list tmux backups: {e}")))
        })
        .await
        .map_err(|e| ApiError::internal(format!("list backup task failed: {e}")))?
    }

    pub async fn host_backup_statuses(&self) -> Vec<HostBackupStatus> {
        let host_ids = self.ordered_backup_host_ids();
        let entries: Vec<(String, HostLiveBackupMeta, Option<PathBuf>, bool)> = {
            let st = lock(&self.inner.state);
            host_ids
                .into_iter()
                .map(|hid| {
                    let meta = self.collect_host_live_meta_locked(&st, &hid);
                    let dir = if meta.kind == HostKind::Peer {
                        None
                    } else {
                        self.host_tmux_backups_dir(Some(&hid)).ok()
                    };
                    let auto_restore = if hid == LOCAL_HOST_ID {
                        self.inner.cfg.tmux.backup.auto_restore_on_start
                    } else {
                        self.inner
                            .remote_nodes
                            .get(&HostId::new(&hid))
                            .is_some_and(|p| p.auto_restore_on_reboot())
                    };
                    (hid, meta, dir, auto_restore)
                })
                .collect()
        };

        let store = self.inner.store.clone();
        tokio::task::spawn_blocking(move || {
            let mut out = Vec::with_capacity(entries.len());
            for (host_id, meta, dir_opt, auto_restore_on_reboot) in entries {
                let loaded = if meta.kind == HostKind::Peer {
                    None
                } else {
                    store
                        .load_latest_tmux_snapshot(&host_id)
                        .ok()
                        .flatten()
                        .or_else(|| {
                            dir_opt
                                .as_deref()
                                .and_then(|dir| load_latest_snapshot(dir).ok().flatten())
                        })
                };
                if let Some((latest_path, snap)) = loaded {
                    let session_count = snap.sessions.len();
                    let window_count = snap.window_count();
                    let pane_count = snap.pane_count();
                    let resumable_agent_count = snap.resumable_agent_count();
                    let suspended_agent_count = snap.suspended_agent_count();
                    let active_agent_count = snap.active_agent_count();
                    let non_resumable_agent_count = snap.non_resumable_agent_count();
                    let zellij_session_count = snap.zellij_sessions.len();
                    let non_resumable_sessions = snapshot_non_resumable_sessions(&snap);
                    let reboot_restore_recommended = meta.online
                        && meta.live_session_count == 0
                        && (session_count > 0 || zellij_session_count > 0);
                    out.push(HostBackupStatus {
                        host_id,
                        display_name: meta.display_name,
                        kind: host_kind_str(meta.kind).to_string(),
                        online: meta.online,
                        live_session_count: meta.live_session_count,
                        working_count: meta.working_count,
                        has_snapshot: true,
                        latest_created_ms: Some(snap.created_ms),
                        latest_path: Some(latest_path.to_string_lossy().into_owned()),
                        session_count,
                        window_count,
                        pane_count,
                        resumable_agent_count,
                        suspended_agent_count,
                        active_agent_count,
                        non_resumable_agent_count,
                        zellij_session_count,
                        non_resumable_sessions,
                        working_sessions: meta.working_sessions,
                        reboot_restore_recommended,
                        auto_restore_on_reboot,
                    });
                } else {
                    out.push(HostBackupStatus {
                        host_id,
                        display_name: meta.display_name,
                        kind: host_kind_str(meta.kind).to_string(),
                        online: meta.online,
                        live_session_count: meta.live_session_count,
                        working_count: meta.working_count,
                        has_snapshot: false,
                        latest_created_ms: None,
                        latest_path: None,
                        session_count: 0,
                        window_count: 0,
                        pane_count: 0,
                        resumable_agent_count: 0,
                        suspended_agent_count: 0,
                        active_agent_count: 0,
                        non_resumable_agent_count: 0,
                        zellij_session_count: 0,
                        non_resumable_sessions: meta.live_non_resumable_sessions,
                        working_sessions: meta.working_sessions,
                        reboot_restore_recommended: false,
                        auto_restore_on_reboot,
                    });
                }
            }
            out
        })
        .await
        .unwrap_or_default()
    }

    /// Automatically restore `latest.json` for a remote SSH host once per snapshot timestamp
    /// when `auto_restore_on_reboot` is enabled and the host comes back online with 0 live sessions.
    pub(crate) async fn maybe_auto_restore_remote_host(&self, host_id: &HostId) {
        let Some(provider) = self.inner.remote_nodes.get(host_id).cloned() else {
            return;
        };
        if provider.kind() != HostKind::Ssh || !provider.auto_restore_on_reboot() {
            return;
        }
        let Some((path, snap)) = self
            .load_host_latest_snapshot_with_fallback(host_id.as_str())
            .ok()
            .flatten()
        else {
            return;
        };
        if snap.sessions.is_empty() && snap.zellij_sessions.is_empty() {
            return;
        }
        {
            let guard = lock(&self.inner.remote_auto_restored);
            if guard.contains(&(host_id.clone(), snap.created_ms)) {
                return;
            }
        }
        if !snap.sessions.is_empty() {
            match provider.list_tmux_sessions().await {
                Ok(live) if !live.is_empty() => {
                    log::debug!(
                        "remote auto-restore skipped for {host_id}: {} live tmux session(s) already exist",
                        live.len()
                    );
                    return;
                }
                Ok(_) => {}
                Err(e) => {
                    log::warn!(
                        "remote auto-restore pre-check failed for {host_id}: {}",
                        e.message
                    );
                    return;
                }
            }
        }
        {
            let mut guard = lock(&self.inner.remote_auto_restored);
            if !guard.insert((host_id.clone(), snap.created_ms)) {
                return;
            }
        }

        let file_arg = Some(path.to_string_lossy().into_owned());
        match self
            .restore_host_tmux(Some(host_id.as_str()), file_arg, None, None, false)
            .await
        {
            Ok(r) => {
                log::info!(
                    "remote auto-restore completed for {host_id}: tmux_sessions={:?} windows={} panes={} resumed_agents={} warnings={} zellij_sessions={:?} zellij_warnings={}",
                    r.restored_sessions,
                    r.restored_windows,
                    r.restored_panes,
                    r.resumed_agents.len(),
                    r.warnings.len(),
                    r.restored_zellij_sessions,
                    r.zellij_warnings.len()
                );
            }
            Err(e) => log::warn!("remote auto-restore failed for {host_id}: {}", e.message),
        }
    }

    /// Automatically restore `latest.json` on startup when enabled and either tmux or Zellij
    /// has zero live sessions while the latest snapshot contains sessions for that multiplexer.
    pub(crate) async fn maybe_auto_restore_on_start(&self) {
        let bk = &self.inner.cfg.tmux.backup;
        if !bk.enabled || !bk.auto_restore_on_start {
            return;
        }
        let Some((_, snap)) = self
            .load_host_latest_snapshot_with_fallback(LOCAL_HOST_ID)
            .ok()
            .flatten()
        else {
            return;
        };
        let core = self.clone();
        let (live_tmux, live_zj) = match tokio::task::spawn_blocking(move || {
            let tm = match core.inner.tmux.list_sessions() {
                Ok(s) => Some(s),
                Err(e) => {
                    log::warn!("tmux auto-restore check failed (list-sessions: {e})");
                    None
                }
            };
            let zj = core
                .inner
                .mux
                .zellij
                .as_ref()
                .and_then(|z| match z.list_sessions() {
                    Ok(s) => Some(s),
                    Err(e) => {
                        log::warn!("zellij auto-restore check failed (list-sessions: {e})");
                        None
                    }
                });
            (tm, zj)
        })
        .await
        {
            Ok(res) => res,
            Err(e) => {
                log::warn!("tmux auto-restore skipped (task failed: {e})");
                return;
            }
        };

        if !should_auto_restore_snapshot(&snap, live_tmux.as_deref(), live_zj.as_deref()) {
            log::debug!(
                "auto-restore skipped: live tmux={:?}, live zellij={:?}",
                live_tmux.as_ref().map(Vec::len),
                live_zj.as_ref().map(Vec::len)
            );
            return;
        }

        match self.restore_tmux(None, None, false).await {
            Ok(r) => {
                log::info!(
                    "auto-restore completed: tmux_sessions={:?} windows={} panes={} resumed_agents={} warnings={} zellij_sessions={:?} zellij_warnings={}",
                    r.restored_sessions,
                    r.restored_windows,
                    r.restored_panes,
                    r.resumed_agents.len(),
                    r.warnings.len(),
                    r.restored_zellij_sessions,
                    r.zellij_warnings.len()
                );
            }
            Err(e) => log::warn!("auto-restore failed: {}", e.message),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::StarfaneConfig;
    use crate::DaemonConfig;
    use starfane_proto::id;
    use starfane_tmux::{SavedZellijPaneHint, SavedZellijSession};

    #[cfg(unix)]
    fn write_executable(path: &Path, body: &str) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(path, body).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn backup_path_blocks_traversal_and_nested_relatives() {
        let dir = Path::new("/tmp/sf-backups");
        assert!(resolve_backup_file_path(dir, "../secret.json").is_err());
        assert!(resolve_backup_file_path(dir, "nested/snap.json").is_err());
        assert!(resolve_backup_file_path(dir, "   ").is_err());
        assert_eq!(
            resolve_backup_file_path(dir, "snapshot-123.json").unwrap(),
            PathBuf::from("/tmp/sf-backups/snapshot-123.json")
        );
        assert_eq!(
            resolve_backup_file_path(dir, "/var/backups/snap.json").unwrap(),
            PathBuf::from("/var/backups/snap.json")
        );
    }

    #[test]
    fn zellij_snapshot_roundtrip_counts_and_auto_restore_predicates() {
        let zj_sess = SavedZellijSession {
            name: "work".into(),
            layout_kdl: "layout {\n  tab name=\"main\" {\n    pane\n  }\n}\n".into(),
            pane_count: 1,
            panes: vec![SavedZellijPaneHint {
                pane_id: "zj:work/1".into(),
                title: "cl".into(),
                cwd: Some("/srv/app".into()),
                agent: Some(AgentKind::Claude),
                resume_id: Some("cl-sess-123".into()),
                command: Some("claude".into()),
                ..Default::default()
            }],
        };
        let snap = TmuxBackupSnapshot {
            v: starfane_tmux::BACKUP_VERSION,
            created_ms: 1_760_000_000_000,
            active_session: None,
            sessions: Vec::new(),
            zellij_sessions: vec![zj_sess.clone()],
        };
        let dir = std::env::temp_dir().join(format!("starfane-bk-zj-{}", id::new_id("T")));
        std::fs::create_dir_all(&dir).unwrap();

        use starfane_tmux::save_snapshot_to_dir;
        let out1 = save_snapshot_to_dir(&dir, &snap, 5, false).unwrap();
        assert!(out1.saved);
        assert_eq!(out1.session_count, 0);
        assert_eq!(out1.zellij_session_count, 1);
        assert_eq!(out1.resumable_agent_count, 1);

        // Identical topology (including Zellij layout + pane hints) is skipped when force == false.
        let out_dup = save_snapshot_to_dir(&dir, &snap, 5, false).unwrap();
        assert!(!out_dup.saved);
        assert_eq!(out_dup.skipped_reason.as_deref(), Some("unchanged"));
        assert_eq!(out_dup.zellij_session_count, 1);

        // Changing Zellij layout invalidates topology equality and saves a new snapshot.
        let mut snap2 = snap.clone();
        snap2.created_ms += 1_000;
        snap2.zellij_sessions[0].layout_kdl = "layout { tab name=\"alt\" { pane } }\n".into();
        assert!(!snap.same_topology(&snap2));
        let out2 = save_snapshot_to_dir(&dir, &snap2, 5, false).unwrap();
        assert!(out2.saved);
        assert_eq!(out2.zellij_session_count, 1);

        let summaries = list_snapshots(&dir).unwrap();
        assert_eq!(summaries.len(), 2);
        assert_eq!(summaries[0].zellij_session_count, 1);

        // Auto-restore predicate checks tmux OR zellij empty live sessions independently.
        let non_empty = vec!["live".to_string()];
        let empty: Vec<String> = Vec::new();
        assert!(should_auto_restore_snapshot(
            &snap,
            Some(&non_empty),
            Some(&empty)
        ));
        assert!(!should_auto_restore_snapshot(
            &snap,
            Some(&empty),
            Some(&non_empty)
        ));
        assert!(!should_auto_restore_snapshot(&snap, Some(&empty), None));

        // RestoreReport preserves Zellij fields cleanly across serde roundtrip.
        let mut rep = empty_restore_report(false);
        rep.restored_zellij_sessions = vec!["work".into()];
        rep.skipped_zellij_sessions = vec!["existing".into()];
        rep.zellij_warnings = vec!["minor warning".into()];
        let rep_rt: RestoreReport =
            serde_json::from_str(&serde_json::to_string(&rep).unwrap()).unwrap();
        assert_eq!(rep_rt, rep);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn core_backup_restore_and_auto_restore_with_zellij_only_host() {
        let root = std::env::temp_dir().join(format!("starfane-core-bk-zj-{}", id::new_id("T")));
        let bin_dir = root.join("bin");
        let state_dir = root.join("state");
        std::fs::create_dir_all(&bin_dir).unwrap();
        std::fs::create_dir_all(&state_dir).unwrap();

        let fake_tmux = bin_dir.join("missing-tmux");
        let fake_zj = bin_dir.join("fake-zellij");
        let zj_sessions_file = root.join("live_zj_sessions.txt");
        std::fs::write(&zj_sessions_file, "work [Created 1m ago]\n").unwrap();

        write_executable(
            &fake_zj,
            &format!(
                r#"#!/bin/sh
SESS_FILE="{sess_file}"
case "$1" in
  --version)
    printf 'zellij 0.46.0\n'
    exit 0
    ;;
  list-sessions)
    if [ ! -s "$SESS_FILE" ]; then
      printf 'No active zellij sessions found.\n' >&2
      exit 1
    fi
    cat "$SESS_FILE"
    exit 0
    ;;
  --session)
    if [ "$3" = "action" ] && [ "$4" = "dump-layout" ]; then
      printf 'layout {{\n  tab name="dev" {{\n    pane name="cl"\n  }}\n}}\n'
      exit 0
    fi
    ;;
  --new-session-with-layout)
    if [ "$3" = "attach" ] && [ "$4" = "-b" ]; then
      printf '%s [Created 0s ago]\n' "$5" >> "$SESS_FILE"
      exit 0
    fi
    ;;
  -s)
    if [ "$3" = "action" ] && [ "$4" = "list-panes" ]; then
      printf '[{{"id":1,"is_plugin":false,"is_focused":true,"title":"cl","exited":false,"pane_command":"codex resume 019d0000-0000-7000-8000-000000000001","pane_cwd":"/srv/app","tab_id":0,"tab_position":0,"tab_name":"dev"}}]\n'
      exit 0
    fi
    if [ "$3" = "action" ] && [ "$4" = "list-tabs" ]; then
      printf '[{{"tab_id":0,"position":0,"name":"dev","active":true,"is_sync_panes_active":false}}]\n'
      exit 0
    fi
    if [ "$3" = "action" ] && [ "$4" = "list-clients" ]; then
      exit 0
    fi
    ;;
esac
exit 1
"#,
                sess_file = zj_sessions_file.display(),
            ),
        );

        let mut cfg = StarfaneConfig::default();
        cfg.paths.tmux = fake_tmux.to_string_lossy().into_owned();
        cfg.paths.zellij = fake_zj.to_string_lossy().into_owned();
        cfg.zellij.enabled = true;
        cfg.tmux.backup.enabled = true;
        cfg.tmux.backup.auto_restore_on_start = true;
        cfg.tmux.backup.exclude_sessions = vec!["scratch".into()];

        let core = Core::new(&DaemonConfig {
            state_dir: state_dir.clone(),
            socket: state_dir.join("starfaned.sock"),
            config: cfg,
            web_dir: None,
            foreground: true,
        })
        .unwrap();

        // 1. Backup succeeds even with tmux absent/failing when Zellij has active sessions.
        let outcome = core.backup_tmux(false).await.unwrap();
        assert!(outcome.saved);
        assert_eq!(outcome.session_count, 0);
        assert_eq!(outcome.zellij_session_count, 1);
        assert_eq!(outcome.resumable_agent_count, 1);

        // 2. Simulate reboot (0 live Zellij sessions) -> maybe_auto_restore_on_start restores `work`!
        std::fs::write(&zj_sessions_file, "").unwrap();
        core.maybe_auto_restore_on_start().await;
        let restored_contents = std::fs::read_to_string(&zj_sessions_file).unwrap();
        assert!(
            restored_contents.contains("work "),
            "expected auto-restore to recreate Zellij session 'work': {restored_contents:?}"
        );

        // 3. Re-running restore_tmux skips already-live Zellij session cleanly.
        let rep = core.restore_tmux(None, None, false).await.unwrap();
        assert!(rep.restored_zellij_sessions.is_empty());
        assert_eq!(rep.skipped_zellij_sessions, vec!["work".to_string()]);
        assert!(rep.zellij_warnings.is_empty());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn multi_host_backup_options_empty_guard_status_and_auto_restore() {
        use crate::core::build_core_with_mock_provider;
        use crate::nodes::{
            HostProbeOutcome, HostPushSignal, NodeProvider, NodeSnapshot, RemoteSpawnOutcome,
            RemoteSpawnReq,
        };
        use crate::notice::BoxFuture;
        use starfane_proto::{
            Confidence, DeliveryReport, HostRecord, PaneResolution, SessionId, SessionRecord,
        };
        use starfane_tmux::{SavedPane, SavedSession, SavedWindow};
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::{Arc, Mutex};
        use tokio::sync::mpsc;

        struct MockRemoteBackupProvider {
            host_id: HostId,
            auto_restore: bool,
            live_sessions: Mutex<Vec<String>>,
            captured_snap: Mutex<Option<TmuxBackupSnapshot>>,
            captured_hints: Mutex<Vec<HashMap<PaneId, PaneAgentHint>>>,
            restore_opts: Mutex<Vec<RestoreOptions>>,
            capture_calls: AtomicUsize,
            restore_calls: AtomicUsize,
            fail_capture: AtomicBool,
        }

        impl NodeProvider for MockRemoteBackupProvider {
            fn host_id(&self) -> &HostId {
                &self.host_id
            }
            fn kind(&self) -> HostKind {
                HostKind::Ssh
            }
            fn default_display_name(&self) -> &str {
                "Mac Xiling"
            }
            fn notify_ownership(&self) -> crate::config::NotifyOwnership {
                crate::config::NotifyOwnership::Hub
            }
            fn auto_restore_on_reboot(&self) -> bool {
                self.auto_restore
            }
            fn sync_with_claimed<'a>(
                &'a self,
                display_name: &'a str,
                _claimed: &'a HashSet<String>,
            ) -> BoxFuture<'a, Result<NodeSnapshot, String>> {
                let disp = display_name.to_string();
                let live_empty = self.live_sessions.lock().unwrap().is_empty();
                Box::pin(async move {
                    Ok(NodeSnapshot {
                        host: HostRecord {
                            id: self.host_id.clone(),
                            display_name: disp,
                            kind: HostKind::Ssh,
                            status: HostStatus::Online,
                            active_endpoint: Some("ssh://mock".into()),
                            last_seen_ms: Some(id::now_ms()),
                            error: None,
                            session_count: if live_empty { 0 } else { 1 },
                            rtt_ms: Some(8),
                            sync_ms: Some(12),
                            next_retry_ms: None,
                            retry_paused: false,
                            has_ssh_target: true,
                            auto_suspend_idle_mins: None,
                            available_agents: Vec::new(),
                        },
                        sessions: Vec::new(),
                        live_pane_ids: HashSet::new(),
                        events: Vec::new(),
                        output_deltas: Vec::new(),
                        handoff_statuses: std::collections::BTreeMap::new(),
                    })
                })
            }
            fn list_tmux_sessions(&self) -> BoxFuture<'_, Result<Vec<String>, ApiError>> {
                let list = self.live_sessions.lock().unwrap().clone();
                Box::pin(async move { Ok(list) })
            }
            fn spawn_session<'a>(
                &'a self,
                _: &'a str,
                _: &'a RemoteSpawnReq,
            ) -> BoxFuture<'a, Result<RemoteSpawnOutcome, ApiError>> {
                Box::pin(async { Err(ApiError::internal("unused")) })
            }
            fn stage_input_files<'a>(
                &'a self,
                _: &'a [(String, PathBuf)],
            ) -> BoxFuture<'a, Result<HashMap<PathBuf, String>, ApiError>> {
                Box::pin(async { Ok(HashMap::new()) })
            }
            fn probe_now(&self) -> BoxFuture<'_, Result<HostProbeOutcome, ApiError>> {
                Box::pin(async { Err(ApiError::internal("unused")) })
            }
            fn rtt_ms(&self) -> Option<u64> {
                Some(8)
            }
            fn next_retry_ms(&self) -> Option<u64> {
                None
            }
            fn circuit_status(&self) -> HostStatus {
                HostStatus::Online
            }
            fn spawn_push_watcher(
                &self,
                _tx: mpsc::UnboundedSender<HostPushSignal>,
            ) -> Option<tokio::task::JoinHandle<()>> {
                None
            }
            fn capture_pane<'a>(
                &'a self,
                _: &'a PaneId,
                _: &'a starfane_tmux::CaptureRequest,
            ) -> BoxFuture<'a, Result<starfane_tmux::PanePreview, ApiError>> {
                Box::pin(async { Err(ApiError::internal("unused")) })
            }
            fn fetch_transcript<'a>(
                &'a self,
                _: &'a SessionId,
                _: &'a crate::core::TranscriptQuery,
            ) -> BoxFuture<'a, Result<crate::core::transcript::TranscriptResponse, ApiError>>
            {
                Box::pin(async { Err(ApiError::internal("unused")) })
            }
            fn dispatch_interactive<'a>(
                &'a self,
                _: Option<&'a SessionId>,
                _: &'a PaneId,
                _: &'a str,
                _: u64,
            ) -> BoxFuture<'a, Result<DeliveryReport, ApiError>> {
                Box::pin(async { Err(ApiError::internal("unused")) })
            }
            fn focus_pane<'a>(
                &'a self,
                _: &'a SessionId,
                _: &'a PaneId,
            ) -> BoxFuture<'a, Result<serde_json::Value, ApiError>> {
                Box::pin(async { Err(ApiError::internal("unused")) })
            }
            fn close_pane<'a>(
                &'a self,
                _: &'a SessionId,
                _: &'a PaneId,
            ) -> BoxFuture<'a, Result<serde_json::Value, ApiError>> {
                Box::pin(async { Err(ApiError::internal("unused")) })
            }
            fn capture_backup_snapshot<'a>(
                &'a self,
                hints: &'a HashMap<PaneId, PaneAgentHint>,
                _exclude: &'a [String],
                now_ms: u64,
            ) -> BoxFuture<'a, Result<TmuxBackupSnapshot, ApiError>> {
                self.capture_calls.fetch_add(1, Ordering::SeqCst);
                self.captured_hints.lock().unwrap().push(hints.clone());
                let fail = self.fail_capture.load(Ordering::Acquire);
                let snap_opt = self.captured_snap.lock().unwrap().clone();
                Box::pin(async move {
                    if fail {
                        return Err(ApiError::new(ErrorCode::Unavailable, "ssh capture failed"));
                    }
                    let mut snap = snap_opt.unwrap_or(TmuxBackupSnapshot {
                        v: starfane_tmux::BACKUP_VERSION,
                        created_ms: now_ms,
                        active_session: None,
                        sessions: Vec::new(),
                        zellij_sessions: Vec::new(),
                    });
                    snap.created_ms = now_ms;
                    Ok(snap)
                })
            }
            fn restore_backup_snapshot<'a>(
                &'a self,
                snap: &'a TmuxBackupSnapshot,
                opts: &'a RestoreOptions,
            ) -> BoxFuture<'a, Result<RestoreReport, ApiError>> {
                self.restore_calls.fetch_add(1, Ordering::SeqCst);
                self.restore_opts.lock().unwrap().push(opts.clone());
                let dry_run = opts.dry_run;
                let mut live = self.live_sessions.lock().unwrap();
                let mut restored_sessions = Vec::new();
                for s in &snap.sessions {
                    if !live.contains(&s.name) {
                        restored_sessions.push(s.name.clone());
                        if !dry_run {
                            live.push(s.name.clone());
                        }
                    }
                }
                Box::pin(async move {
                    Ok(RestoreReport {
                        dry_run,
                        restored_sessions,
                        restored_windows: snap.window_count(),
                        restored_panes: snap.pane_count(),
                        ..Default::default()
                    })
                })
            }
        }

        let root = std::env::temp_dir().join(format!("starfane-multi-bk-{}", id::new_id("T")));
        std::fs::create_dir_all(&root).unwrap();

        let mut cfg = StarfaneConfig::default();
        cfg.paths.tmux = "/usr/bin/false".into();
        cfg.paths.agy = "/opt/bin/custom-agy".into();
        cfg.zellij.enabled = false;
        cfg.tmux.backup.restore_mode = RestoreMode::Suspended;
        cfg.tmux.backup.restore_bypass_permissions = true;

        let remote_snap = TmuxBackupSnapshot {
            v: starfane_tmux::BACKUP_VERSION,
            created_ms: 1_760_000_000_000,
            active_session: Some("work".into()),
            sessions: vec![SavedSession {
                name: "work".into(),
                active_window_index: 0,
                windows: vec![SavedWindow {
                    index: 0,
                    name: "agy-main".into(),
                    layout: String::new(),
                    active: true,
                    panes: vec![SavedPane {
                        index: 0,
                        cwd: "/srv/repo".into(),
                        command: "agy".into(),
                        active: true,
                        agent: Some(AgentKind::Agy),
                        resume_id: Some("agy-conv-1".into()),
                        model: Some("gemini-3-pro".into()),
                        effort: Some("high".into()),
                        suspended: true,
                    }],
                }],
            }],
            zellij_sessions: Vec::new(),
        };

        let provider = Arc::new(MockRemoteBackupProvider {
            host_id: HostId::new("mac-xiling"),
            auto_restore: true,
            live_sessions: Mutex::new(vec!["work".into()]),
            captured_snap: Mutex::new(Some(remote_snap)),
            captured_hints: Mutex::new(Vec::new()),
            restore_opts: Mutex::new(Vec::new()),
            capture_calls: AtomicUsize::new(0),
            restore_calls: AtomicUsize::new(0),
            fail_capture: AtomicBool::new(false),
        });

        let core = build_core_with_mock_provider(&root, cfg, provider.clone());

        // 1. Directory helper rejects empty & path traversal host_ids.
        assert!(remote_host_backups_dir(&core.tmux_backups_dir(), "").is_err());
        assert!(remote_host_backups_dir(&core.tmux_backups_dir(), "../escape").is_err());
        assert!(remote_host_backups_dir(&core.tmux_backups_dir(), "a/b").is_err());
        assert!(remote_host_backups_dir(&core.tmux_backups_dir(), "local").is_err());

        // 2. Seed remote Suspended + Working sessions & check restore_options + hints!
        let opts_def = core.restore_options(None, false);
        assert_eq!(opts_def.restore_mode, RestoreMode::Suspended);
        assert!(opts_def.restore_bypass_permissions);
        assert_eq!(opts_def.agy_bin, "/opt/bin/custom-agy");

        let opts_active = core.restore_options_with_mode(None, Some(RestoreMode::Active), true);
        assert_eq!(opts_active.restore_mode, RestoreMode::Active);
        assert!(opts_active.dry_run);

        {
            let mut st = lock(&core.inner.state);
            st.hosts.insert(
                HostId::new("mac-xiling"),
                HostRecord {
                    id: HostId::new("mac-xiling"),
                    display_name: "Mac Xiling".into(),
                    kind: HostKind::Ssh,
                    status: HostStatus::Online,
                    active_endpoint: Some("ssh://mock".into()),
                    last_seen_ms: Some(1_000),
                    error: None,
                    session_count: 2,
                    rtt_ms: Some(8),
                    sync_ms: Some(12),
                    next_retry_ms: None,
                    retry_paused: false,
                    has_ssh_target: true,
                    auto_suspend_idle_mins: None,
                    available_agents: Vec::new(),
                },
            );
            st.sessions.insert(
                SessionId::new("mac-xiling:agy-conv-1"),
                SessionRecord {
                    session_id: SessionId::new("mac-xiling:agy-conv-1"),
                    agent: AgentKind::Agy,
                    custom_agent: None,
                    pane: Some(PaneId::new("mac-xiling:%12")),
                    pane_resolution: PaneResolution::Env,
                    cwd: Some("/srv/repo".into()),
                    git_root: None,
                    model: Some("gemini-3-pro".into()),
                    effort: Some("high".into()),
                    state: SessionState::Suspended,
                    state_since_ms: 900,
                    last_event_id: None,
                    last_event_ms: 900,
                    last_message: None,
                    last_error: None,
                    parent_session_id: None,
                    is_subagent: false,
                    subagent_count: 0,
                    active_subagents: 0,
                    stage: None,
                    unread_inbox: 0,
                    confidence: Confidence::Exact,
                    tmux_target: Some("work:0.0".into()),
                    tmux_label: Some("agy-main".into()),
                    discovered_only: false,
                    transcript_path: None,
                    metrics: None,
                    host_id: Some(HostId::new("mac-xiling")),
                    host_display_name: Some("Mac Xiling".into()),
                    mux_kind: Some("tmux".into()),
                    resume_id: Some("agy-conv-1".into()),
                    suspended_at_ms: Some(900),
                    recovery: None,
                    service_tier: None,
                    agy_orchestrator: None,
                },
            );
            st.sessions.insert(
                SessionId::new("mac-xiling:tmux-%13"),
                SessionRecord {
                    session_id: SessionId::new("mac-xiling:tmux-%13"),
                    agent: AgentKind::Claude,
                    custom_agent: None,
                    pane: Some(PaneId::new("mac-xiling:%13")),
                    pane_resolution: PaneResolution::Env,
                    cwd: Some("/srv/repo".into()),
                    git_root: None,
                    model: None,
                    effort: None,
                    state: SessionState::Working,
                    state_since_ms: 950,
                    last_event_id: None,
                    last_event_ms: 950,
                    last_message: None,
                    last_error: None,
                    parent_session_id: None,
                    is_subagent: false,
                    subagent_count: 0,
                    active_subagents: 0,
                    stage: None,
                    unread_inbox: 0,
                    confidence: Confidence::Heuristic,
                    tmux_target: Some("work:0.1".into()),
                    tmux_label: Some("cl-work".into()),
                    discovered_only: true,
                    transcript_path: None,
                    metrics: None,
                    host_id: Some(HostId::new("mac-xiling")),
                    host_display_name: Some("Mac Xiling".into()),
                    mux_kind: Some("tmux".into()),
                    resume_id: None,
                    suspended_at_ms: None,
                    recovery: None,
                    service_tier: None,
                    agy_orchestrator: None,
                },
            );
        }

        // 3. Remote backup captures hints with `effort` and `suspended: true`, plus `working_count == 1`.
        let out_remote = core
            .backup_host_tmux(Some("mac-xiling"), false)
            .await
            .unwrap();
        assert!(out_remote.outcome.saved);
        assert_eq!(out_remote.host_id, "mac-xiling");
        assert_eq!(out_remote.working_count, 1);
        let hint_map = provider.captured_hints.lock().unwrap().pop().unwrap();
        let h12 = hint_map.get(&PaneId::new("mac-xiling:%12")).unwrap();
        assert_eq!(h12.effort.as_deref(), Some("high"));
        assert!(h12.suspended);

        // 4. Empty-live safety guard: rebooted remote returns 0 sessions -> force=false MUST NOT overwrite latest.json!
        *provider.captured_snap.lock().unwrap() = Some(TmuxBackupSnapshot {
            v: starfane_tmux::BACKUP_VERSION,
            created_ms: 2_000_000_000_000,
            active_session: None,
            sessions: Vec::new(),
            zellij_sessions: Vec::new(),
        });
        let guard_out = core
            .backup_host_tmux(Some("mac-xiling"), false)
            .await
            .unwrap();
        assert!(!guard_out.outcome.saved);
        assert_eq!(
            guard_out.outcome.skipped_reason.as_deref(),
            Some("empty_live_preserves_existing")
        );
        let (_, preserved) = core
            .inner
            .store
            .load_latest_tmux_snapshot("mac-xiling")
            .unwrap()
            .unwrap();
        assert_eq!(preserved.sessions.len(), 1);

        // 5. Simulate reboot (0 live sessions on remote host): status recommends restore, and apply_remote_snapshot triggers auto-restore once!
        provider.live_sessions.lock().unwrap().clear();
        {
            let mut st = lock(&core.inner.state);
            st.sessions.clear();
        }
        let statuses = core.host_backup_statuses().await;
        let mac_st = statuses.iter().find(|s| s.host_id == "mac-xiling").unwrap();
        assert!(mac_st.has_snapshot);
        assert!(mac_st.reboot_restore_recommended);
        assert!(mac_st.auto_restore_on_reboot);
        assert_eq!(mac_st.suspended_agent_count, 1);

        // First empty full sync from SSH host triggers auto-restore once.
        let empty_snap = NodeSnapshot {
            host: HostRecord {
                id: HostId::new("mac-xiling"),
                display_name: "Mac Xiling".into(),
                kind: HostKind::Ssh,
                status: HostStatus::Online,
                active_endpoint: Some("ssh://mock".into()),
                last_seen_ms: Some(2_000),
                error: None,
                session_count: 0,
                rtt_ms: Some(8),
                sync_ms: Some(12),
                next_retry_ms: None,
                retry_paused: false,
                has_ssh_target: true,
                auto_suspend_idle_mins: None,
                available_agents: Vec::new(),
            },
            sessions: Vec::new(),
            live_pane_ids: HashSet::new(),
            events: Vec::new(),
            output_deltas: Vec::new(),
            handoff_statuses: std::collections::BTreeMap::new(),
        };
        core.apply_remote_snapshot(
            &HostId::new("mac-xiling"),
            provider.as_ref(),
            empty_snap.clone(),
            false,
            false,
        )
        .await;
        assert_eq!(provider.restore_calls.load(Ordering::Acquire), 1);

        // Subsequent empty sync for the same snapshot timestamp does NOT re-trigger auto-restore.
        provider.live_sessions.lock().unwrap().clear();
        core.apply_remote_snapshot(
            &HostId::new("mac-xiling"),
            provider.as_ref(),
            empty_snap,
            false,
            false,
        )
        .await;
        assert_eq!(provider.restore_calls.load(Ordering::Acquire), 1);

        // 6. Preserve / Suspended / Active mode override propagates to restore_backup_snapshot.
        core.restore_host_tmux(
            Some("mac-xiling"),
            None,
            Some(true),
            Some(RestoreMode::Preserve),
            true,
        )
        .await
        .unwrap();
        core.restore_host_tmux(
            Some("mac-xiling"),
            None,
            Some(true),
            Some(RestoreMode::Active),
            true,
        )
        .await
        .unwrap();
        let recorded = provider.restore_opts.lock().unwrap();
        assert_eq!(recorded[0].restore_mode, RestoreMode::Suspended);
        assert_eq!(recorded[1].restore_mode, RestoreMode::Preserve);
        assert_eq!(recorded[2].restore_mode, RestoreMode::Active);

        let _ = std::fs::remove_dir_all(&root);
    }
}
