//! Native daemon bridge for `[tmux.backup]` periodic snapshots, startup restore,
//! and manual backup/restore APIs.

use super::metrics::{canonical_external_session_id, resolve_claude_transcript_by_pids};
use super::{lock, Core};
use starfane_proto::{AgentKind, ApiError, ErrorCode, PaneId, SessionState};
use starfane_tmux::{
    build_snapshot, capture_zellij_backup_sessions, list_snapshots, load_latest_snapshot,
    load_snapshot_file, restore_zellij_sessions, save_snapshot_to_dir, BackupSaveOutcome,
    DiscoverOptions, PaneAgentHint, RestoreOptions, RestoreReport, SnapshotSummary, TerminalMux,
    TmuxBackupSnapshot,
};
use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};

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
        snapshot_path: None,
        restored_sessions: Vec::new(),
        skipped_sessions: Vec::new(),
        restored_windows: 0,
        restored_panes: 0,
        resumed_agents: Vec::new(),
        warnings: Vec::new(),
        restored_zellij_sessions: Vec::new(),
        skipped_zellij_sessions: Vec::new(),
        zellij_warnings: Vec::new(),
    }
}

impl Core {
    pub fn tmux_backups_dir(&self) -> PathBuf {
        self.inner.state_dir.join("tmux-backups")
    }

    pub fn restore_options(&self, restore_agents: Option<bool>, dry_run: bool) -> RestoreOptions {
        let cfg = &self.inner.cfg;
        RestoreOptions {
            restore_agents: restore_agents.unwrap_or(cfg.tmux.backup.restore_agents),
            restore_bypass_permissions: cfg.tmux.backup.restore_bypass_permissions,
            dry_run,
            claude_bin: cfg.agent_bin(AgentKind::Claude),
            codex_bin: cfg.agent_bin(AgentKind::Codex),
        }
    }

    /// Capture the current tmux + Zellij layouts and active coding-agent resume IDs into `<state>/tmux-backups/`.
    pub async fn backup_tmux(&self, force: bool) -> Result<BackupSaveOutcome, ApiError> {
        self.backup_tmux_inner(force, false).await
    }

    /// Fast shutdown snapshot using in-memory daemon session hints without re-running `ps`/`lsof`.
    pub(crate) async fn backup_tmux_for_shutdown(&self) -> Result<BackupSaveOutcome, ApiError> {
        self.backup_tmux_inner(false, true).await
    }

    async fn backup_tmux_inner(
        &self,
        force: bool,
        fast_state_hints_only: bool,
    ) -> Result<BackupSaveOutcome, ApiError> {
        let hints_from_state: HashMap<PaneId, PaneAgentHint> = {
            let st = lock(&self.inner.state);
            let mut ranked: HashMap<PaneId, (bool, u64, PaneAgentHint)> = HashMap::new();
            for s in st.sessions.values() {
                if s.is_subagent || s.agent.is_shell() || s.state == SessionState::Ended {
                    continue;
                }
                let Some(pane) = s.pane.as_ref() else {
                    continue;
                };
                let is_real = !s.discovered_only;
                let resume_id = canonical_external_session_id(s);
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
                            },
                        ),
                    );
                }
            }
            ranked.into_iter().map(|(k, (_, _, h))| (k, h)).collect()
        };

        let core = self.clone();
        let dir = self.tmux_backups_dir();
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
                    log::debug!(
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
                            resolve_claude_transcript_by_pids(&dp.subtree_pids).map(|(sid, _)| sid)
                        }
                        AgentKind::Codex => dp.codex_resume_id.clone(),
                        AgentKind::Agy | AgentKind::Shell => None,
                    };
                    match hints.get_mut(&dp.pane_id) {
                        Some(existing) if existing.agent == dp.agent => {
                            if existing.resume_id.is_none() {
                                existing.resume_id = fallback_resume;
                            }
                            if existing.model.is_none() {
                                existing.model = dp.model;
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
                                AgentKind::Codex => dp.codex_resume_id.clone(),
                                AgentKind::Claude | AgentKind::Agy | AgentKind::Shell => None,
                            };
                            match hints.get_mut(&dp.pane_id) {
                                Some(existing) if existing.agent == dp.agent => {
                                    if existing.resume_id.is_none() {
                                        existing.resume_id = fallback_resume;
                                    }
                                    if existing.model.is_none() {
                                        existing.model = dp.model;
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
            save_snapshot_to_dir(&dir, &snap, max_snapshots, force)
                .map_err(|e| ApiError::internal(format!("save tmux backup: {e}")))
        })
        .await
        .map_err(|e| ApiError::internal(format!("backup task failed: {e}")))?
    }

    /// Restore tmux and Zellij sessions, split layouts, and optional `claude`/`codex` agents.
    pub async fn restore_tmux(
        &self,
        file: Option<String>,
        restore_agents: Option<bool>,
        dry_run: bool,
    ) -> Result<RestoreReport, ApiError> {
        let dir = self.tmux_backups_dir();
        let (path, snap) = match file.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(raw) => {
                let p = resolve_backup_file_path(&dir, raw)?;
                let snap = load_snapshot_file(&p).map_err(|e| {
                    if e.kind() == std::io::ErrorKind::NotFound {
                        ApiError::not_found(format!("tmux backup not found: {}", p.display()))
                    } else {
                        ApiError::bad_request(format!("unreadable backup {}: {e}", p.display()))
                    }
                })?;
                (p, snap)
            }
            None => load_latest_snapshot(&dir)
                .map_err(|e| ApiError::internal(format!("load latest tmux backup: {e}")))?
                .ok_or_else(|| ApiError::not_found("no tmux backup snapshot found"))?,
        };

        let opts = self.restore_options(restore_agents, dry_run);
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
            self.sync_discovered_panes().await;
        }
        Ok(report)
    }

    pub async fn list_tmux_backups(&self) -> Result<Vec<SnapshotSummary>, ApiError> {
        let dir = self.tmux_backups_dir();
        tokio::task::spawn_blocking(move || {
            list_snapshots(&dir).map_err(|e| ApiError::internal(format!("list tmux backups: {e}")))
        })
        .await
        .map_err(|e| ApiError::internal(format!("list backup task failed: {e}")))?
    }

    /// Automatically restore `latest.json` on startup when enabled and either tmux or Zellij
    /// has zero live sessions while the latest snapshot contains sessions for that multiplexer.
    pub(crate) async fn maybe_auto_restore_on_start(&self) {
        let bk = &self.inner.cfg.tmux.backup;
        if !bk.enabled || !bk.auto_restore_on_start {
            return;
        }
        let dir = self.tmux_backups_dir();
        let Some((_, snap)) = load_latest_snapshot(&dir).ok().flatten() else {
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
}
