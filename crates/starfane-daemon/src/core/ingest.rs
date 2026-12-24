//! Hook ingest: normalize → pane resolution → session tree update → fan-out.

use super::state::{is_exact_pane_resolution, BindPurpose, State};
use super::{lock, util, Core};
use starfane_proto::*;
use std::collections::HashSet;
use std::path::Path;

/// Everything the async part needs after the state mutation.
struct Applied {
    updated: Vec<SessionRecord>,
    /// Session whose state the router should consider (root or folded/sub).
    route: Option<(SessionRecord, bool)>,
    /// Optional synthesized/overridden event to pass to router (e.g. parent TurnComplete on AGY idle).
    route_event: Option<NormalizedEvent>,
    stage: Option<StageRef>,
    bound_now: Option<BindPurpose>,
}

fn has_codex_memories_segment(norm: &str) -> bool {
    let mut rest = norm;
    while let Some(idx) = rest.find("/.codex/memories") {
        let after = &rest[idx + "/.codex/memories".len()..];
        if after.is_empty()
            || after.starts_with('/')
            || after.starts_with('_')
            || after.starts_with('-')
        {
            return true;
        }
        rest = &rest[idx + "/.codex/".len()..];
    }
    false
}

/// True when a Codex hook event or persisted record belongs to Codex's internal background
/// memory-consolidation worker (`~/.codex/memories*`, e.g. `memories_v2`) or ephemeral rootless probe (`cwd="/"`).
pub(crate) fn is_codex_memory_task(
    agent: AgentKind,
    cwd: Option<&str>,
    transcript_path: Option<&str>,
) -> bool {
    if agent != AgentKind::Codex {
        return false;
    }
    if cwd.map(str::trim) == Some("/") && transcript_path.is_none() {
        return true;
    }
    let cwd_hit = cwd.is_some_and(|c| {
        let norm = c.replace('\\', "/");
        has_codex_memories_segment(&norm)
    });
    if cwd_hit {
        return true;
    }
    transcript_path.is_some_and(|p| {
        let norm = p.replace('\\', "/");
        has_codex_memories_segment(&norm)
            || (norm.contains("/.codex/") && norm.contains("memory_summary"))
    })
}

impl Core {
    pub async fn ingest(&self, req: EmitRequest) {
        let custom_specs = self.inner.cfg.resolved_custom_agents();
        let ev = match starfane_adapters::normalize_request_with_custom(&req, &custom_specs) {
            Ok(ev) => ev,
            Err(e) => {
                log::warn!(
                    "dropping {} hook {:?}: {e}",
                    req.custom_agent.as_deref().unwrap_or(req.agent.as_str()),
                    req.event_name().unwrap_or("?")
                );
                return;
            }
        };
        if is_codex_memory_task(ev.agent, ev.cwd.as_deref(), ev.transcript_path.as_deref()) {
            if matches!(ev.kind, EventKind::TurnComplete | EventKind::SessionEnd) {
                self.request_local_memory_sync();
            }
            log::debug!(
                "ignoring codex internal memory task {} (cwd={:?})",
                ev.session_id,
                ev.cwd
            );
            return;
        }
        if ev.agent == AgentKind::Codex
            && ev.detail.last_message.as_deref().map(str::trim) == Some("{\"suggestions\":[]}")
        {
            log::debug!(
                "ignoring codex background suggestion probe {}",
                ev.session_id
            );
            return;
        }
        self.enqueue_event(ev.clone());

        let git_root = match ev.cwd.clone() {
            Some(cwd) => self.git_root_cached(cwd).await,
            None => None,
        };
        let (pane, resolution, pane_proc_ctx) = self.resolve_event_pane(&ev, &req.env).await;
        let agy_db_root_parent = if ev.agent == AgentKind::Agy
            && ev.subagent_id.is_none()
            && !lock(&self.inner.state)
                .sessions
                .contains_key(&ev.session_id)
        {
            let sid = ev.session_id.clone();
            let core = self.clone();
            tokio::task::spawn_blocking(move || {
                let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
                let mut tc = lock(&core.inner.telemetry);
                tc.agy_convs_cache.refresh_if_needed_in(home.as_deref());
                tc.agy_convs_cache
                    .root_parent_of(sid.as_str())
                    .map(SessionId::new)
            })
            .await
            .unwrap_or(None)
        } else {
            None
        };

        let applied = {
            let mut st = lock(&self.inner.state);
            apply_event_with_ctx(
                &mut st,
                &ev,
                git_root,
                pane,
                resolution,
                pane_proc_ctx.as_ref(),
                agy_db_root_parent,
            )
        };
        if matches!(
            ev.kind,
            EventKind::SessionStart
                | EventKind::TurnComplete
                | EventKind::NeedsInput
                | EventKind::NeedsPermission
                | EventKind::Interrupted
                | EventKind::Error
        ) {
            for s in &applied.updated {
                if s.is_local_host() {
                    if let Some(ref p) = s.pane {
                        lock(&self.inner.discovery_cache).invalidate_tail_cache(p);
                    }
                }
            }
        }
        self.mark_dirty();

        for s in &applied.updated {
            self.publish_session(s.clone());
        }
        self.publish(|seq| DaemonEvent::Event {
            seq,
            event: ev.clone(),
        });
        if matches!(
            ev.kind,
            EventKind::Working | EventKind::Interrupted | EventKind::SessionEnd
        ) {
            if ev.kind == EventKind::Working {
                if let Some(s) = applied.updated.first() {
                    self.resolve_acks(&s.session_id);
                }
                self.clear_unconfirmed(&ev.session_id);
            }
            self.clear_feishu_unread_quiet(&ev.session_id);
        }
        if let Some(purpose) = applied.bound_now {
            self.on_spawn_bound(purpose, &ev.session_id).await;
        }
        if let Some((session, is_sub)) = applied.route {
            let route_ev = applied.route_event.as_ref().unwrap_or(&ev);
            let mut handled_transient = false;
            if !is_sub && route_ev.kind == EventKind::Error && session.pane.is_some() {
                if let Some(detected) = route_ev
                    .detail
                    .error
                    .as_deref()
                    .and_then(|err| starfane_tmux::classify_error_text(route_ev.agent, err))
                {
                    handled_transient = true;
                    if let Some(stage) = &applied.stage {
                        self.on_stage_session_event(stage, &session, route_ev.kind)
                            .await;
                    }
                    self.observe_transient_error(
                        &session.session_id,
                        detected,
                        route_ev.ts_ms,
                        true,
                    )
                    .await;
                }
            }
            if !handled_transient {
                self.on_session_event(&session, route_ev, applied.stage.clone(), is_sub)
                    .await;
            }
            if !is_sub && route_ev.kind == EventKind::TurnComplete {
                self.on_session_turn_complete_recovery(&session.session_id);
            }
        }
        if ev.kind == EventKind::SessionEnd {
            self.on_session_ended_recovery(&ev.session_id);
        }
        if matches!(ev.kind, EventKind::TurnComplete | EventKind::SessionEnd) {
            self.request_local_memory_sync();
        }
        if matches!(
            ev.kind,
            EventKind::SessionStart | EventKind::TurnComplete | EventKind::Interrupted
        ) || ev.transcript_path.is_some()
        {
            self.refresh_session_metrics(&ev.session_id).await;
        }
        self.refresh_attention();
    }

    async fn git_root_cached(&self, cwd: String) -> Option<String> {
        if let Some(hit) = lock(&self.inner.state).git_roots.get(&cwd) {
            return hit.clone();
        }
        let c = cwd.clone();
        let root = tokio::task::spawn_blocking(move || util::git_root(Path::new(&c)))
            .await
            .unwrap_or(None);
        lock(&self.inner.state).git_roots.insert(cwd, root.clone());
        root
    }

    /// Bind token -> env pane -> tmux pid-tree / cwd resolution plus lightweight OS process
    /// ownership inspection when a live occupied pane might hold a child CLI or stale `$TMUX_PANE`.
    async fn resolve_event_pane(
        &self,
        ev: &NormalizedEvent,
        env: &EnvCtx,
    ) -> (
        Option<PaneId>,
        PaneResolution,
        Option<starfane_tmux::HookPaneProcessContext>,
    ) {
        struct PrePaneCtx {
            env_pane: Option<PaneId>,
            existing_exact_pane: Option<(PaneId, PaneResolution)>,
            existing_cwd_pane: Option<PaneId>,
            is_known_session: bool,
            bind_matched: bool,
            occupied_panes: HashSet<PaneId>,
            claimed_panes: HashSet<PaneId>,
        }
        let pre: PrePaneCtx = {
            let st = lock(&self.inner.state);
            if let Some(tok) = &ev.bind_token {
                if let Some(b) = st.binds.get(tok) {
                    if b.pane.is_some() {
                        return (b.pane.clone(), PaneResolution::BindToken, None);
                    }
                }
            }
            let existing_exact_pane = st.sessions.get(&ev.session_id).and_then(|s| {
                s.pane
                    .as_ref()
                    .filter(|_| is_exact_pane_resolution(s.pane_resolution))
                    .map(|p| (p.clone(), s.pane_resolution))
            });
            let existing_cwd_pane = st
                .sessions
                .get(&ev.session_id)
                .filter(|s| !is_exact_pane_resolution(s.pane_resolution))
                .and_then(|s| s.pane.clone());
            let occupied_panes: HashSet<PaneId> = st
                .sessions
                .values()
                .filter(|s| {
                    s.session_id != ev.session_id
                        && !s.is_subagent
                        && !s.discovered_only
                        && s.state != SessionState::Ended
                })
                .filter_map(|s| s.pane.clone())
                .collect();
            let claimed_panes: HashSet<PaneId> = st
                .sessions
                .values()
                .filter(|s| {
                    if s.session_id == ev.session_id
                        || s.is_subagent
                        || !s.is_local_host()
                        || s.state == SessionState::Ended
                    {
                        return false;
                    }
                    if !s.discovered_only {
                        return true;
                    }
                    // Prevent `CwdMatch` from stealing a `discovered_only` placeholder pane that
                    // belongs to a different agent or already holds a different session's transcript.
                    s.agent != ev.agent
                        || (s.transcript_path.is_some()
                            && !super::state::transcript_matches_session(
                                ev.agent,
                                &ev.session_id,
                                ev.transcript_path.as_deref(),
                                s.transcript_path.as_deref(),
                            ))
                })
                .filter_map(|s| s.pane.clone())
                .collect();
            PrePaneCtx {
                env_pane: ev.pane.clone(),
                existing_exact_pane,
                existing_cwd_pane,
                is_known_session: st.sessions.contains_key(&ev.session_id),
                bind_matched: ev
                    .bind_token
                    .as_ref()
                    .is_some_and(|tok| st.binds.contains_key(tok)),
                occupied_panes,
                claimed_panes,
            }
        };

        // Guard existing exact-bound sessions from late SessionEnd/Ignored events carrying another
        // live session's stale `$TMUX_PANE` (e.g. shared `codex app-server` closing old rollouts).
        if let Some(ref p) = pre.env_pane {
            if let Some((ref old_p, old_res)) = pre.existing_exact_pane {
                if old_p != p && pre.occupied_panes.contains(p) {
                    if matches!(ev.kind, EventKind::SessionEnd | EventKind::Ignored) {
                        return (Some(old_p.clone()), old_res, None);
                    }
                } else {
                    return (Some(p.clone()), PaneResolution::Env, None);
                }
            } else if pre.is_known_session
                || pre.bind_matched
                || ev.subagent_id.is_some()
                || !pre.occupied_panes.contains(p)
            {
                return (Some(p.clone()), PaneResolution::Env, None);
            }
        } else if let Some((old_p, old_res)) = pre.existing_exact_pane {
            return (Some(old_p), old_res, None);
        }

        let has_mux_env = env.has_mux_env();
        let core = self.clone();
        let hint = starfane_tmux::PaneHint {
            agent: ev.agent,
            env_pane: None,
            pid_chain: Vec::new(),
            cwd: ev.cwd.clone(),
        };
        let ppid = env.ppid;
        let agent = ev.agent;
        let subagent_none = ev.subagent_id.is_none();
        let custom_matchers = core.inner.cfg.custom_process_matchers();
        tokio::task::spawn_blocking(move || {
            let panes = match core.inner.mux.list_all_panes() {
                Ok(p) => p,
                Err(e) => {
                    log::debug!("pane resolution skipped: {e}");
                    if let Some(p) = pre.env_pane {
                        return (Some(p), PaneResolution::Env, None);
                    }
                    return match pre.existing_cwd_pane {
                        Some(p) if !pre.claimed_panes.contains(&p) => {
                            (Some(p), PaneResolution::CwdMatch, None)
                        }
                        _ => (None, PaneResolution::Unknown, None),
                    };
                }
            };
            if let Some(p) = pre.env_pane {
                let proc_ctx = panes
                    .iter()
                    .find(|pi| pi.pane_id == p)
                    .map(|pi| starfane_tmux::inspect_hook_pane_process(pi, ppid, &custom_matchers));
                if let Some((old_p, old_res)) = pre.existing_exact_pane {
                    if old_p != p
                        && pre.occupied_panes.contains(&p)
                        && !proc_ctx
                            .as_ref()
                            .is_some_and(|c| c.hook_is_descendant_of_pane)
                    {
                        return (Some(old_p), old_res, None);
                    }
                }
                return (Some(p), PaneResolution::Env, proc_ctx);
            }
            let mut hint = hint;
            if ppid > 0 {
                hint.pid_chain = starfane_tmux::pid_ancestors(ppid, 16);
            }
            let (pane, res) = starfane_tmux::resolve_pane(&panes, &hint);
            if res == PaneResolution::CwdMatch {
                if matches!(agent, AgentKind::Claude | AgentKind::Agy) && !has_mux_env {
                    return (None, PaneResolution::Unknown, None);
                }
                if pane.as_ref().is_some_and(|p| pre.claimed_panes.contains(p)) {
                    return (None, PaneResolution::Unknown, None);
                }
            }
            if pane.is_none() {
                if let Some(prev) = pre.existing_cwd_pane {
                    if !pre.claimed_panes.contains(&prev)
                        && panes.iter().any(|p| !p.dead && p.pane_id == prev)
                    {
                        return (Some(prev), PaneResolution::CwdMatch, None);
                    }
                }
            }
            let proc_ctx = pane
                .as_ref()
                .filter(|p| {
                    !pre.is_known_session
                        && !pre.bind_matched
                        && subagent_none
                        && res != PaneResolution::CwdMatch
                        && pre.occupied_panes.contains(p)
                })
                .and_then(|p| panes.iter().find(|pi| &pi.pane_id == p))
                .map(|pi| starfane_tmux::inspect_hook_pane_process(pi, ppid, &custom_matchers));
            (pane, res, proc_ctx)
        })
        .await
        .unwrap_or((None, PaneResolution::Unknown, None))
    }

    fn clear_unconfirmed(&self, session: &SessionId) {
        let mut st = lock(&self.inner.state);
        let before = st.unconfirmed.len();
        st.unconfirmed
            .retain(|a| a.session_id.as_ref() != Some(session));
        if st.unconfirmed.len() != before {
            drop(st);
            self.mark_dirty();
        }
    }

    fn clear_feishu_unread_quiet(&self, session: &SessionId) {
        let mut st = lock(&self.inner.state);
        if super::remove_feishu_unread_for_session(&mut st, session) {
            drop(st);
            self.mark_dirty();
        }
    }
}

fn canonical_event_transcript_path(agent: AgentKind, raw: Option<&str>) -> Option<String> {
    let trimmed = raw.map(str::trim).filter(|s| !s.is_empty())?;
    if agent == AgentKind::Agy {
        Some(
            super::transcript::canonicalize_agy_transcript_path(Path::new(trimmed))
                .to_string_lossy()
                .into_owned(),
        )
    } else {
        Some(trimmed.to_string())
    }
}

fn new_record(
    session_id: SessionId,
    ev: &NormalizedEvent,
    pane: Option<PaneId>,
    resolution: PaneResolution,
    git_root: Option<String>,
) -> SessionRecord {
    let effort = if ev.custom_agent.is_some() {
        None
    } else {
        let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
        super::metrics::infer_session_effort(
            ev.agent,
            ev.model.as_deref(),
            None,
            None,
            home.as_deref(),
        )
    };
    let mux_kind = pane.as_ref().map(|p| {
        if p.as_str().starts_with("zj:") {
            "zellij".to_string()
        } else {
            "tmux".to_string()
        }
    });
    SessionRecord {
        session_id,
        agent: ev.agent,
        custom_agent: ev.custom_agent.clone(),
        pane,
        pane_resolution: resolution,
        cwd: ev.cwd.clone(),
        git_root,
        model: ev.model.clone(),
        effort,
        state: SessionState::Unknown,
        state_since_ms: ev.ts_ms,
        last_event_id: None,
        last_event_ms: ev.ts_ms,
        last_message: None,
        last_error: None,
        parent_session_id: None,
        is_subagent: false,
        subagent_count: 0,
        active_subagents: 0,
        stage: None,
        unread_inbox: 0,
        confidence: Confidence::Exact,
        tmux_target: None,
        tmux_label: None,
        discovered_only: false,
        transcript_path: canonical_event_transcript_path(ev.agent, ev.transcript_path.as_deref()),
        metrics: None,
        host_id: None,
        host_display_name: None,
        mux_kind,
        resume_id: None,
        suspended_at_ms: None,
        recovery: None,
        service_tier: None,
        agy_orchestrator: None,
        rollover_from: None,
        rollover_to: None,
    }
}

fn touch_parent_from_subagent(
    parent: &mut SessionRecord,
    ev: &NormalizedEvent,
    next: SessionState,
) {
    let prev = parent.state;
    if prev != next {
        parent.state = next;
        parent.state_since_ms = ev.ts_ms;
        if next != SessionState::Suspended {
            parent.suspended_at_ms = None;
        }
    }
    if ev.kind == EventKind::NeedsPermission {
        if let Some(err) = ev
            .detail
            .error
            .as_deref()
            .map(|s| util::sanitize_line(s, 500))
            .filter(|s| !s.is_empty())
        {
            parent.last_error = Some(err);
        }
    } else if prev == SessionState::NeedsPermission && next == SessionState::Working {
        parent.last_error = None;
    }
    parent.last_event_id = Some(ev.id.clone());
    parent.last_event_ms = ev.ts_ms;
}

fn has_active_agy_child_on_pane(st: &State, parent_sid: &SessionId, pane: &PaneId) -> bool {
    st.sessions.values().any(|c| {
        c.agent == AgentKind::Agy
            && c.is_subagent
            && c.parent_session_id.as_ref() == Some(parent_sid)
            && matches!(
                c.state,
                SessionState::Working | SessionState::Starting | SessionState::NeedsPermission
            )
            && c.pane.as_ref() == Some(pane)
    })
}

fn touch(rec: &mut SessionRecord, ev: &NormalizedEvent, next: SessionState) {
    if rec.state != next {
        rec.state = next;
        rec.state_since_ms = ev.ts_ms;
        if next != SessionState::Suspended {
            rec.suspended_at_ms = None;
        }
    }
    if ev.kind == EventKind::Error {
        if let Some(err) = ev
            .detail
            .error
            .as_deref()
            .map(|s| util::sanitize_line(s, 500))
            .filter(|s| !s.is_empty())
        {
            rec.last_error = Some(err);
        }
    } else if matches!(
        ev.kind,
        EventKind::Working
            | EventKind::ToolStart
            | EventKind::ToolEnd
            | EventKind::TurnComplete
            | EventKind::SessionEnd
    ) {
        rec.last_error = None;
        rec.recovery = None;
    }
    rec.last_event_id = Some(ev.id.clone());
    rec.last_event_ms = ev.ts_ms;
    if ev.custom_agent.is_some() {
        rec.custom_agent = ev.custom_agent.clone();
    }
    if let Some(m) = &ev.detail.last_message {
        let cleaned = super::transcript::strip_codex_internal_tags(m);
        if !cleaned.is_empty() {
            rec.last_message = Some(cleaned);
        }
    }
    if let Some(m) = ev.model.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        let is_worker_model =
            !rec.is_subagent && rec.agent == AgentKind::Agy && m == "gemini-flash-worker-agy";
        let cur_is_orchestrator = !rec.is_subagent
            && rec.agent == AgentKind::Agy
            && rec
                .model
                .as_deref()
                .is_some_and(starfane_adapters::is_fixed_effort_agy_model);
        let incoming_is_orchestrator = m.to_ascii_lowercase().contains("orchestrator");
        let preserve_orchestrator = cur_is_orchestrator && !incoming_is_orchestrator;
        let has_existing_model = rec
            .model
            .as_deref()
            .is_some_and(|cur| !cur.trim().is_empty());
        if !(preserve_orchestrator || (is_worker_model && has_existing_model)) {
            rec.model = Some(m.to_string());
        }
        if rec.agent == AgentKind::Agy && !preserve_orchestrator {
            if let Some(eff) = rec
                .model
                .as_deref()
                .and_then(super::metrics::extract_agy_effort_from_model)
            {
                rec.effort = Some(eff);
            }
        }
    }
    if rec.cwd.is_none() {
        rec.cwd = ev.cwd.clone();
    }
    if let Some(tp) = canonical_event_transcript_path(rec.agent, ev.transcript_path.as_deref()) {
        rec.transcript_path = Some(tp);
    }
}

fn prune_unconfirmed(st: &mut State, session: &SessionId, pane: Option<&PaneId>) {
    st.unconfirmed.retain(|a| {
        a.session_id.as_ref() != Some(session)
            && pane.is_none_or(|p| a.session_id != Some(super::discover::legacy_session_id(p)))
    });
}

fn prune_feishu_unread(
    st: &mut State,
    session: &SessionId,
    pane: Option<&PaneId>,
    ev_kind: EventKind,
) {
    let leg_id = pane.map(super::discover::legacy_session_id);
    let force_clear = matches!(
        ev_kind,
        EventKind::Working | EventKind::Interrupted | EventKind::SessionEnd
    );
    st.feishu_unread_inbox.retain(|item| {
        if force_clear
            && (item.session_id == *session
                || leg_id.as_ref().is_some_and(|leg| item.session_id == *leg))
        {
            return false;
        }
        st.sessions.get(&item.session_id).is_some_and(|cur| {
            matches!(cur.state, SessionState::Idle | SessionState::Error)
                && cur.state_since_ms == item.state_since_ms
                && st
                    .web_seen_turns
                    .get(&item.session_id)
                    .copied()
                    .unwrap_or(0)
                    < item.state_since_ms
        })
    });
}

#[cfg_attr(not(test), allow(dead_code))]
fn apply_event(
    st: &mut State,
    ev: &NormalizedEvent,
    git_root: Option<String>,
    pane: Option<PaneId>,
    resolution: PaneResolution,
) -> Applied {
    apply_event_with_ctx(st, ev, git_root, pane, resolution, None, None)
}

fn apply_event_with_ctx(
    st: &mut State,
    ev: &NormalizedEvent,
    git_root: Option<String>,
    pane: Option<PaneId>,
    resolution: PaneResolution,
    pane_proc_ctx: Option<&starfane_tmux::HookPaneProcessContext>,
    agy_db_root_parent: Option<SessionId>,
) -> Applied {
    let root_id = ev.session_id.clone();
    let mut applied = Applied {
        updated: Vec::new(),
        route: None,
        route_event: None,
        stage: None,
        bound_now: None,
    };

    // --- bind token: first hook of a spawned session -------------------
    if let Some(tok) = &ev.bind_token {
        if let Some(b) = st.binds.get_mut(tok) {
            if b.session_id.is_none() {
                b.session_id = Some(root_id.clone());
                applied.bound_now = Some(b.purpose.clone());
            }
        }
        if applied.bound_now.is_some() {
            st.adopt_bind_inbox(tok, &root_id);
        }
    }

    // --- subagent / nested child CLI folding (AGY internal + OS-verified sub-CLIs) ---
    // Never fold under a synthetic `discovered_only` (`tmux-%N`) record, and never fold
    // if an OS process inspection proves the previous root process exited.
    let existing_folded_parent = st
        .sessions
        .get(&root_id)
        .filter(|s| s.is_subagent)
        .and_then(|s| s.parent_session_id.clone());
    let db_folded_parent = if existing_folded_parent.is_none()
        && !st.sessions.contains_key(&root_id)
        && ev.agent == AgentKind::Agy
        && ev.subagent_id.is_none()
    {
        agy_db_root_parent.filter(|pid| {
            pid != &root_id
                && st
                    .sessions
                    .get(pid)
                    .is_some_and(|s| !s.is_subagent && !s.discovered_only)
        })
    } else {
        None
    };
    let pane_folded_parent = if existing_folded_parent.is_none()
        && db_folded_parent.is_none()
        && applied.bound_now.is_none()
        && ev.subagent_id.is_none()
        && !st.sessions.contains_key(&root_id)
    {
        pane.as_ref().and_then(|p| {
            let candidate = st
                .sessions
                .values()
                .filter(|s| {
                    !s.is_subagent
                        && !s.discovered_only
                        && s.state != SessionState::Ended
                        && s.pane.as_ref() == Some(p)
                })
                .max_by_key(|s| s.last_event_ms)?;
            let pid = &candidate.session_id;
            if let Some(ctx) = pane_proc_ctx {
                if ctx.owner_pid.is_some() {
                    let live_owner_matches = ctx.owner_agent == Some(candidate.agent)
                        && ctx.owner_custom_agent == candidate.custom_agent;
                    if !live_owner_matches {
                        return None;
                    }
                    let cross_agent_child =
                        ev.agent != candidate.agent || ev.custom_agent != candidate.custom_agent;
                    let same_agent_nested_child = (ctx.hook_agent_pid.is_some()
                        && ctx.hook_agent_pid != ctx.owner_pid)
                        || ctx.hook_is_non_interactive_subcli;
                    let agy_in_process_child = ev.agent == AgentKind::Agy
                        && (matches!(
                            candidate.state,
                            SessionState::Working | SessionState::Starting
                        ) || has_active_agy_child_on_pane(st, pid, p));
                    (cross_agent_child || same_agent_nested_child || agy_in_process_child)
                        .then(|| pid.clone())
                } else if !ctx.hook_is_descendant_of_pane
                    && ev.agent == AgentKind::Agy
                    && candidate.agent == AgentKind::Agy
                {
                    (matches!(
                        candidate.state,
                        SessionState::Working | SessionState::Starting
                    ) || has_active_agy_child_on_pane(st, pid, p))
                    .then(|| pid.clone())
                } else {
                    None
                }
            } else if ev.agent == AgentKind::Agy && candidate.agent == AgentKind::Agy {
                (matches!(
                    candidate.state,
                    SessionState::Working | SessionState::Starting
                ) || has_active_agy_child_on_pane(st, pid, p))
                .then(|| pid.clone())
            } else {
                None
            }
        })
    } else {
        None
    };
    let folded_parent = existing_folded_parent
        .or(db_folded_parent)
        .or(pane_folded_parent);

    // --- claude/codex/dsh/custom native subagent ------------------------
    if let Some(agent_id) = &ev.subagent_id {
        let sub_id = session::subagent_session_id(&root_id, agent_id);
        let sub_exists = st.sessions.contains_key(&sub_id);
        if !st.sessions.contains_key(&root_id) {
            st.sessions.insert(
                root_id.clone(),
                new_record(
                    root_id.clone(),
                    ev,
                    pane.clone(),
                    resolution,
                    git_root.clone(),
                ),
            );
        }
        let (sub_prev_active, sub_next, sub_snapshot) = {
            let sub = st.sessions.entry(sub_id.clone()).or_insert_with(|| {
                let mut r = new_record(
                    sub_id.clone(),
                    ev,
                    pane.clone(),
                    resolution,
                    git_root.clone(),
                );
                r.parent_session_id = Some(root_id.clone());
                r.is_subagent = true;
                r
            });
            let prev_active = super::state::is_subagent_active(sub.state);
            let next = match ev.kind {
                EventKind::SubagentEnd => SessionState::Ended,
                EventKind::SubagentStart => SessionState::Working,
                k => sub.state.next(k),
            };
            touch(sub, ev, next);
            (prev_active, next, sub.clone())
        };
        let sub_now_active = super::state::is_subagent_active(sub_next);
        let any_sub_needs_perm = st.sessions.values().any(|s| {
            s.is_subagent
                && s.parent_session_id.as_ref() == Some(&root_id)
                && s.state == SessionState::NeedsPermission
        });

        let parent = st.sessions.get_mut(&root_id).expect("parent ensured");
        if !sub_exists && (ev.kind == EventKind::SubagentStart || sub_now_active) {
            parent.subagent_count += 1;
        }
        if !sub_prev_active && sub_now_active {
            parent.active_subagents += 1;
        } else if sub_prev_active && !sub_now_active {
            parent.active_subagents = parent.active_subagents.saturating_sub(1);
        }
        let hold_heuristic_prompt =
            matches!(
                parent.state,
                SessionState::NeedsPermission | SessionState::NeedsInput
            ) && !matches!(ev.kind, EventKind::NeedsPermission | EventKind::NeedsInput)
                && starfane_tmux::is_heuristic_interactive_prompt_reason(
                    parent.last_error.as_deref(),
                );
        let parent_next =
            if parent.state == SessionState::Suspended && ev.kind != EventKind::SubagentStart {
                SessionState::Suspended
            } else if any_sub_needs_perm {
                SessionState::NeedsPermission
            } else if hold_heuristic_prompt {
                parent.state
            } else {
                parent.state.next_from_subagent(ev.kind)
            };
        let saved_err = hold_heuristic_prompt
            .then(|| parent.last_error.clone())
            .flatten();
        touch_parent_from_subagent(parent, ev, parent_next);
        if hold_heuristic_prompt && saved_err.is_some() {
            parent.last_error = saved_err;
        }
        let parent_snapshot = parent.clone();

        applied.updated.push(sub_snapshot.clone());
        applied.updated.push(parent_snapshot.clone());
        applied.stage = parent_snapshot.stage.clone();
        if ev.kind == EventKind::NeedsPermission {
            applied.route = Some((parent_snapshot, true));
        } else {
            applied.route = Some((sub_snapshot, true));
        }
        return applied;
    }

    // --- agy & nested-CLI folded sub-conversation -----------------------
    if let Some(parent_id) = folded_parent {
        let is_new = !st.sessions.contains_key(&root_id);
        let prev_active = st
            .sessions
            .get(&root_id)
            .is_some_and(|s| super::state::is_subagent_active(s.state));
        let next = {
            let rec = st.sessions.entry(root_id.clone()).or_insert_with(|| {
                let mut r = new_record(
                    root_id.clone(),
                    ev,
                    pane.clone(),
                    resolution,
                    git_root.clone(),
                );
                r.parent_session_id = Some(parent_id.clone());
                r.is_subagent = true;
                r.confidence = Confidence::Heuristic;
                r
            });
            let next = rec.state.next(ev.kind);
            touch(rec, ev, next);
            next
        };
        let now_active = super::state::is_subagent_active(next);
        let snapshot = st.sessions.get(&root_id).cloned().expect("sub inserted");
        applied.updated.insert(0, snapshot.clone());
        if let Some(parent) = st.sessions.get_mut(&parent_id) {
            let mut parent_changed = false;
            if is_new {
                parent.subagent_count += 1;
                parent_changed = true;
            }
            if !prev_active && now_active {
                parent.active_subagents += 1;
                parent_changed = true;
            } else if prev_active && !now_active {
                parent.active_subagents = parent.active_subagents.saturating_sub(1);
                parent_changed = true;
            }
            if parent_changed {
                applied.updated.push(parent.clone());
            }
        }
        applied.route = Some((snapshot, true));
        return applied;
    }

    // --- root session ----------------------------------------------------
    // If this pane (or transcript/rollout UUID when hook ran without `$TMUX_PANE`, e.g. Codex
    // shared app-server) previously had a synthetic `tmux-<pane_id>` discovered record,
    // upgrade/merge it seamlessly into the real hook `session_id` without duplicates.
    let mut pane = pane;
    let mut resolution = resolution;
    let mut inherited_target: Option<String> = None;
    let mut inherited_label: Option<String> = None;
    let mut inherited_model: Option<String> = None;
    let mut inherited_effort: Option<String> = None;
    let mut inherited_service_tier: Option<String> = None;
    let mut inherited_agy_orchestrator: Option<AgyOrchestratorConfig> = None;
    let mut inherited_rollover_from: Option<SessionId> = None;
    let mut inherited_rollover_to: Option<SessionId> = None;
    let mut inherited_transcript: Option<String> = None;
    let mut inherited_metrics: Option<SessionMetrics> = None;

    if !matches!(ev.kind, EventKind::SessionEnd | EventKind::Ignored) {
        if let Some(p) = pane
            .as_ref()
            .filter(|_| is_exact_pane_resolution(resolution))
        {
            let active_pipelines: HashSet<PipelineId> = st
                .pipelines
                .iter()
                .filter(|(_, pipe)| {
                    !matches!(
                        pipe.status,
                        PipelineStatus::Done | PipelineStatus::Cancelled | PipelineStatus::Failed
                    )
                })
                .map(|(pid, _)| pid.clone())
                .collect();
            for rival in st.sessions.values_mut() {
                if rival.session_id != root_id
                    && !rival.is_subagent
                    && !rival.discovered_only
                    && rival.state != SessionState::Ended
                    && rival.pane.as_ref() == Some(p)
                {
                    let has_active_stage = rival
                        .stage
                        .as_ref()
                        .is_some_and(|sr| active_pipelines.contains(&sr.pipeline_id));
                    if !has_active_stage {
                        rival.state = SessionState::Ended;
                        super::state::clear_tmux_binding(rival);
                        rival.state_since_ms = ev.ts_ms;
                        applied.updated.push(rival.clone());
                    }
                }
            }
        }
    }

    let mut matched_legacy_id: Option<SessionId> = pane
        .as_ref()
        .map(super::discover::legacy_session_id)
        .filter(|leg| {
            if leg == &root_id {
                return false;
            }
            let Some(legacy) = st.sessions.get(leg) else {
                return false;
            };
            if is_exact_pane_resolution(resolution) {
                return true;
            }
            // Under speculative `CwdMatch`, never steal a discovered-only pane that already
            // belongs to a different agent or a non-matching transcript file.
            legacy.agent == ev.agent
                && (legacy.transcript_path.is_none()
                    || super::state::transcript_matches_session(
                        ev.agent,
                        &root_id,
                        ev.transcript_path.as_deref(),
                        legacy.transcript_path.as_deref(),
                    ))
        });

    if matched_legacy_id.is_none() {
        matched_legacy_id = st
            .sessions
            .values()
            .filter(|s| {
                s.discovered_only && !s.is_subagent && s.is_local_host() && s.agent == ev.agent
            })
            .find(|s| {
                super::state::transcript_matches_session(
                    ev.agent,
                    &root_id,
                    ev.transcript_path.as_deref(),
                    s.transcript_path.as_deref(),
                )
            })
            .map(|s| s.session_id.clone());
    }

    if let Some(leg_id) = matched_legacy_id {
        let mut was_auto_legacy = st.auto_spawned_sessions.remove(&leg_id);
        if let Some(mut legacy) = st.sessions.remove(&leg_id) {
            if legacy
                .pane
                .as_ref()
                .is_some_and(|p| st.auto_spawned_panes.contains(p))
            {
                was_auto_legacy = true;
            }
            if pane.is_none() && legacy.pane.is_some() {
                pane = legacy.pane.clone();
                resolution = legacy.pane_resolution;
            }
            inherited_target = legacy.tmux_target.clone();
            inherited_label = legacy.tmux_label.clone();
            inherited_model = legacy.model.clone();
            inherited_effort = legacy.effort.clone();
            inherited_service_tier = legacy.service_tier.clone();
            inherited_agy_orchestrator = legacy.agy_orchestrator.clone();
            inherited_rollover_from = legacy.rollover_from.clone();
            inherited_rollover_to = legacy.rollover_to.clone();
            inherited_transcript = legacy.transcript_path.clone();
            inherited_metrics = legacy.metrics.clone();
            if let Some(p) = &legacy.pane {
                st.pane_watch.remove(p);
            }
            if let Some(entries) = st.inbox.remove(&leg_id) {
                st.inbox.entry(root_id.clone()).or_default().extend(entries);
            }
            // Emit Ended tombstone for the superseded legacy record so SSE clients drop it immediately.
            legacy.state = SessionState::Ended;
            legacy.state_since_ms = ev.ts_ms;
            legacy.last_event_ms = ev.ts_ms;
            applied.updated.push(legacy);
        }
        st.reparent_children(&leg_id, &root_id);
        st.migrate_session_feishu_thread(&leg_id, &root_id);
        st.migrate_session_checkpoints(&leg_id, &root_id);
        st.migrate_session_handoffs(&leg_id, &root_id);
        st.migrate_session_rollover_links(&leg_id, &root_id);
        for sync_rec in st.syncs.values_mut() {
            if sync_rec.session_id == leg_id {
                sync_rec.session_id = root_id.clone();
            }
        }
        if was_auto_legacy
            || applied.bound_now.is_some()
            || pane
                .as_ref()
                .is_some_and(|p| st.auto_spawned_panes.contains(p))
        {
            st.mark_auto_spawned(&root_id, pane.as_ref());
        }
    } else if let Some(p) = &pane {
        let leg_id = super::discover::legacy_session_id(p);
        if leg_id != root_id {
            st.migrate_session_feishu_thread(&leg_id, &root_id);
            st.migrate_session_rollover_links(&leg_id, &root_id);
            for sync_rec in st.syncs.values_mut() {
                if sync_rec.session_id == leg_id {
                    sync_rec.session_id = root_id.clone();
                }
            }
        }
        if applied.bound_now.is_some() || st.auto_spawned_panes.contains(p) {
            st.mark_auto_spawned(&root_id, Some(p));
        }
    } else if applied.bound_now.is_some() {
        st.mark_auto_spawned(&root_id, None);
    }

    if let Some(p) = &pane {
        if inherited_target.is_none() {
            inherited_target = super::discover::known_tmux_target(st, p);
        }
        if inherited_label.is_none() {
            inherited_label = super::discover::known_tmux_label(st, p);
        }
    }

    let rec = st.sessions.entry(root_id.clone()).or_insert_with(|| {
        new_record(
            root_id.clone(),
            ev,
            pane.clone(),
            resolution,
            git_root.clone(),
        )
    });
    rec.discovered_only = false;
    if rec.pane.is_none() && pane.is_none() {
        super::state::clear_tmux_binding(rec);
    } else if rec.pane.is_some()
        && pane.is_some()
        && is_exact_pane_resolution(resolution)
        && !matches!(ev.kind, EventKind::SessionEnd | EventKind::Ignored)
    {
        let pane_changed = rec.pane != pane;
        rec.pane = pane;
        rec.pane_resolution = resolution;
        if pane_changed {
            rec.tmux_target = inherited_target.take();
            rec.tmux_label = inherited_label.take();
        }
    } else if rec.pane.is_none() && pane.is_some() {
        rec.pane = pane;
        rec.pane_resolution = resolution;
    }
    if rec.tmux_target.is_none() && inherited_target.is_some() {
        rec.tmux_target = inherited_target;
    }
    if rec.tmux_label.is_none() && inherited_label.is_some() {
        rec.tmux_label = inherited_label;
    }
    let inherited_is_orch = rec.agent == AgentKind::Agy
        && inherited_model
            .as_deref()
            .is_some_and(starfane_adapters::is_fixed_effort_agy_model);
    let current_is_orch = rec
        .model
        .as_deref()
        .is_some_and(starfane_adapters::is_fixed_effort_agy_model);
    if (rec.model.is_none() && inherited_model.is_some()) || (inherited_is_orch && !current_is_orch)
    {
        rec.model = inherited_model;
        if inherited_is_orch {
            rec.effort = inherited_effort.take();
        }
    }
    if rec.effort.is_none() && inherited_effort.is_some() {
        rec.effort = inherited_effort;
    }
    if rec.service_tier.is_none() && inherited_service_tier.is_some() {
        rec.service_tier = inherited_service_tier;
    }
    if rec.agy_orchestrator.is_none() && inherited_agy_orchestrator.is_some() {
        rec.agy_orchestrator = inherited_agy_orchestrator;
    }
    if rec.rollover_from.is_none() && inherited_rollover_from.as_ref() != Some(&rec.session_id) {
        rec.rollover_from = inherited_rollover_from;
    }
    if rec.rollover_to.is_none() && inherited_rollover_to.as_ref() != Some(&rec.session_id) {
        rec.rollover_to = inherited_rollover_to;
    }
    if rec.transcript_path.is_none() && inherited_transcript.is_some() {
        rec.transcript_path = inherited_transcript;
    }
    if rec.metrics.is_none() && inherited_metrics.is_some() {
        rec.metrics = inherited_metrics;
    }
    if rec.git_root.is_none() {
        rec.git_root = git_root;
    }
    // A spawned session gets its stage from the bind purpose.
    if let Some(BindPurpose::Stage { pipeline_id, stage }) = &applied.bound_now {
        rec.stage = Some(StageRef {
            pipeline_id: pipeline_id.clone(),
            stage: *stage,
        });
    }
    // Do not let SIGHUP teardown hooks (`SessionEnd` / trailing completion/interrupt) clobber an
    // explicitly `Suspended` session back into `Ended` right after `respawn-pane -k`.
    if rec.state == SessionState::Suspended {
        const SUSPEND_TEARDOWN_GRACE_MS: u64 = 15_000;
        let in_teardown_window = rec
            .suspended_at_ms
            .is_some_and(|susp| ev.ts_ms <= susp.saturating_add(SUSPEND_TEARDOWN_GRACE_MS));
        let is_teardown_ev = matches!(
            ev.kind,
            EventKind::SessionEnd | EventKind::Interrupted | EventKind::Ignored
        ) || (in_teardown_window
            && matches!(
                ev.kind,
                EventKind::TurnComplete | EventKind::Error | EventKind::ToolEnd
            ));
        if is_teardown_ev {
            rec.last_event_id = Some(ev.id.clone());
            return applied;
        }
    }
    let is_root = !rec.is_subagent;
    let next = rec.state.next(ev.kind);
    touch(rec, ev, next);
    let snapshot = rec.clone();
    if is_root && next == SessionState::Ended {
        let ended_kids = st.cascade_end_subagents_of(&root_id, ev.ts_ms);
        applied.updated.extend(ended_kids);
    }
    if applied.bound_now.is_some()
        || matches!(ev.kind, EventKind::TurnComplete | EventKind::SessionEnd)
    {
        prune_unconfirmed(st, &root_id, snapshot.pane.as_ref());
    }
    prune_feishu_unread(st, &root_id, snapshot.pane.as_ref(), ev.kind);
    st.recount_unread(&root_id);
    let snapshot = st.sessions.get(&root_id).cloned().unwrap_or(snapshot);
    applied.stage = snapshot.stage.clone();
    applied.updated.push(snapshot.clone());
    applied.route = Some((snapshot, false));
    applied
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_agy_idle_event(session_id: &str, ts_ms: u64) -> NormalizedEvent {
        NormalizedEvent {
            v: PROTO_VERSION,
            id: EventId::new(format!("E-{ts_ms}")),
            ts_ms,
            agent: AgentKind::Agy,
            custom_agent: None,
            kind: EventKind::TurnComplete,
            confidence: Confidence::Exact,
            session_id: SessionId::new(session_id),
            subagent_id: None,
            pane: None,
            cwd: Some("/Users/demo".into()),
            model: Some("gemini-4-hydrogen-high".into()),
            native_event: "Stop".into(),
            transcript_path: None,
            bind_token: None,
            detail: EventDetail::default(),
        }
    }

    #[test]
    fn reviving_detached_session_via_non_tmux_hook_clears_stale_tmux_metadata() {
        let mut st = State::default();
        let pane = PaneId::new("%42");

        // Rival previously held CwdMatch on %42 and was evicted.
        st.sessions.insert(
            SessionId::new("767462d7-ghost"),
            SessionRecord {
                session_id: SessionId::new("767462d7-ghost"),
                agent: AgentKind::Agy,
                custom_agent: None,
                pane: Some(pane.clone()),
                pane_resolution: PaneResolution::CwdMatch,
                cwd: Some("/Users/demo".into()),
                git_root: None,
                model: Some("gemini-4-hydrogen-high".into()),
                effort: Some("high".into()),
                state: SessionState::Idle,
                state_since_ms: 100,
                last_event_id: None,
                last_event_ms: 100,
                last_message: None,
                last_error: None,
                parent_session_id: None,
                is_subagent: false,
                subagent_count: 0,
                active_subagents: 0,
                stage: None,
                unread_inbox: 0,
                confidence: Confidence::Exact,
                tmux_target: Some("learning:7.0".into()),
                tmux_label: Some("learning-cloud-server".into()),
                discovered_only: false,
                transcript_path: None,
                metrics: None,
                host_id: None,
                host_display_name: None,
                mux_kind: None,
                resume_id: None,
                suspended_at_ms: None,
                recovery: None,
                service_tier: None,
                agy_orchestrator: None,
                rollover_from: None,
                rollover_to: None,
            },
        );

        // Exact-pane owner emits a hook on %42 -> evicts rival completely (clears tmux metadata).
        let owner_ev = mk_agy_idle_event("81166b09-owner", 200);
        apply_event(
            &mut st,
            &owner_ev,
            None,
            Some(pane.clone()),
            PaneResolution::Env,
        );
        let evicted = &st.sessions[&SessionId::new("767462d7-ghost")];
        assert_eq!(evicted.state, SessionState::Ended);
        assert!(evicted.pane.is_none());
        assert_eq!(evicted.pane_resolution, PaneResolution::Unknown);
        assert!(evicted.tmux_target.is_none());
        assert!(evicted.tmux_label.is_none());

        // Later, non-tmux ghost emits a new hook (`pane: None`) -> revived as non-tmux only.
        let ghost_ev = mk_agy_idle_event("767462d7-ghost", 300);
        apply_event(&mut st, &ghost_ev, None, None, PaneResolution::Unknown);
        let revived = &st.sessions[&SessionId::new("767462d7-ghost")];
        assert_eq!(revived.state, SessionState::Idle);
        assert!(revived.pane.is_none());
        assert_eq!(revived.pane_resolution, PaneResolution::Unknown);
        assert!(revived.tmux_target.is_none());
        assert!(revived.tmux_label.is_none());
    }

    #[test]
    fn exact_resolution_on_same_pane_upgrades_cwd_match_and_protects_discovered_placeholder() {
        let mut st = State::default();
        let pane = PaneId::new("%55");

        // 1. Session initially attaches via CwdMatch on %55.
        let ev1 = mk_agy_idle_event("sess-upgrade", 100);
        apply_event(
            &mut st,
            &ev1,
            None,
            Some(pane.clone()),
            PaneResolution::CwdMatch,
        );
        assert_eq!(
            st.sessions[&SessionId::new("sess-upgrade")].pane_resolution,
            PaneResolution::CwdMatch
        );

        // 2. Subsequent hook reports exact `Env` (or `PidTree`) on the SAME pane %55 -> MUST upgrade!
        let ev2 = mk_agy_idle_event("sess-upgrade", 200);
        apply_event(&mut st, &ev2, None, Some(pane.clone()), PaneResolution::Env);
        let upgraded = &st.sessions[&SessionId::new("sess-upgrade")];
        assert_eq!(upgraded.pane.as_ref(), Some(&pane));
        assert_eq!(upgraded.pane_resolution, PaneResolution::Env);

        // 3. A `discovered_only` placeholder on %66 with another session's transcript must NOT be stolen by CwdMatch.
        let p66 = PaneId::new("%66");
        let leg66 = SessionId::new("tmux-%66");
        let mut ph = new_record(
            leg66.clone(),
            &mk_agy_idle_event("tmux-%66", 300),
            Some(p66.clone()),
            PaneResolution::Env,
            None,
        );
        ph.discovered_only = true;
        ph.transcript_path =
            Some("/home/.gemini/antigravity-cli/brain/other-conv/.system_generated/logs/transcript.jsonl".into());
        st.sessions.insert(leg66.clone(), ph);

        let rival_ev = mk_agy_idle_event("unrelated-conv", 400);
        apply_event(
            &mut st,
            &rival_ev,
            None,
            Some(p66),
            PaneResolution::CwdMatch,
        );
        assert!(
            st.sessions.contains_key(&leg66),
            "CwdMatch must not hijack discovered_only placeholder with a different transcript"
        );
    }

    #[test]
    fn apply_hook_event_never_merges_remote_discovered_session_with_same_uuid() {
        let mut st = State::default();
        let conv = "7d7da2f3-b998-4a47-a6ce-c34175f0dba7";
        let remote_sid = SessionId::new("mac-xiling:tmux-%41");
        let remote_pane = PaneId::new("mac-xiling:%41");
        let remote_tp = format!(
            "/Users/xiling/.gemini/antigravity-cli/brain/{conv}/.system_generated/logs/transcript.jsonl"
        );

        let mut remote_rec = new_record(
            remote_sid.clone(),
            &mk_agy_idle_event("mac-xiling:tmux-%41", 100),
            Some(remote_pane),
            PaneResolution::Env,
            None,
        );
        remote_rec.discovered_only = true;
        remote_rec.state = SessionState::Idle;
        remote_rec.host_id = Some(HostId::new("mac-xiling"));
        remote_rec.transcript_path = Some(remote_tp);
        st.sessions.insert(remote_sid.clone(), remote_rec);

        let mut local_ev = mk_agy_idle_event(conv, 200);
        local_ev.transcript_path = Some(format!(
            "/Users/wujie/.gemini/antigravity-cli/brain/{conv}/.system_generated/logs/transcript.jsonl"
        ));
        apply_event(&mut st, &local_ev, None, None, PaneResolution::Unknown);

        assert!(
            st.sessions.contains_key(&remote_sid),
            "local hook event sharing a migrated UUID must never merge or delete remote session"
        );
        assert_eq!(st.sessions[&remote_sid].state, SessionState::Idle);
    }

    #[test]
    fn suspended_session_ignores_teardown_session_end_and_wakes_on_session_start() {
        let mut st = State::default();
        let sid = SessionId::new("caf24c63-6741-485f-93fd-9c64ea1e0e1a");
        let pane = PaneId::new("%9");
        let mut start_ev = mk_agy_idle_event(sid.as_str(), 9_000);
        start_ev.agent = AgentKind::Claude;
        start_ev.kind = EventKind::SessionStart;
        start_ev.native_event = "SessionStart".into();

        let mut rec = new_record(
            sid.clone(),
            &start_ev,
            Some(pane.clone()),
            PaneResolution::Env,
            None,
        );
        rec.state = SessionState::Suspended;
        rec.suspended_at_ms = Some(10_000);
        st.sessions.insert(sid.clone(), rec);

        // Simulated Claude teardown `SessionEnd` arriving +132ms after `suspend_session` killed the CLI.
        let mut end_ev = start_ev.clone();
        end_ev.id = EventId::new("E-END-1");
        end_ev.ts_ms = 10_132;
        end_ev.kind = EventKind::SessionEnd;
        end_ev.native_event = "SessionEnd".into();
        let r_end = apply_event(
            &mut st,
            &end_ev,
            None,
            Some(pane.clone()),
            PaneResolution::Env,
        );
        assert!(r_end.updated.is_empty());
        assert!(r_end.route.is_none());
        assert_eq!(st.sessions[&sid].state, SessionState::Suspended);
        assert_eq!(st.sessions[&sid].suspended_at_ms, Some(10_000));

        // Late trailing `TurnComplete` inside teardown grace window also stays `Suspended`.
        let mut late_turn = start_ev.clone();
        late_turn.id = EventId::new("E-TURN-LATE");
        late_turn.ts_ms = 10_500;
        late_turn.kind = EventKind::TurnComplete;
        apply_event(
            &mut st,
            &late_turn,
            None,
            Some(pane.clone()),
            PaneResolution::Env,
        );
        assert_eq!(st.sessions[&sid].state, SessionState::Suspended);

        // Genuine wake-up via `SessionStart` clears `suspended_at_ms` and transitions out of `Suspended`.
        let mut wake_ev = start_ev;
        wake_ev.id = EventId::new("E-WAKE-1");
        wake_ev.ts_ms = 30_000;
        apply_event(&mut st, &wake_ev, None, Some(pane), PaneResolution::Env);
        assert_eq!(st.sessions[&sid].state, SessionState::Starting);
        assert_eq!(st.sessions[&sid].suspended_at_ms, None);
    }

    #[test]
    fn subagent_activity_does_not_clear_parent_heuristic_permission_or_input() {
        let mut st = State::default();
        let root_sid = SessionId::new("agy-root-perm-1");
        let pane = PaneId::new("%21");
        let mut start_ev = mk_agy_idle_event(root_sid.as_str(), 1_000);
        start_ev.kind = EventKind::Working;
        start_ev.native_event = "SessionStart".into();

        let mut parent = new_record(
            root_sid.clone(),
            &start_ev,
            Some(pane.clone()),
            PaneResolution::Env,
            None,
        );
        parent.state = SessionState::NeedsPermission;
        parent.last_error = Some("command permission awaiting approval in AGY".into());
        st.sessions.insert(root_sid.clone(), parent);

        let mut sub_ev = mk_agy_idle_event(root_sid.as_str(), 2_000);
        sub_ev.id = EventId::new("E-SUB-TOOL-1");
        sub_ev.subagent_id = Some("worker-1".into());
        sub_ev.kind = EventKind::ToolStart;
        sub_ev.native_event = "PreToolUse".into();
        apply_event(
            &mut st,
            &sub_ev,
            None,
            Some(pane.clone()),
            PaneResolution::Env,
        );
        assert_eq!(st.sessions[&root_sid].state, SessionState::NeedsPermission);
        assert_eq!(
            st.sessions[&root_sid].last_error.as_deref(),
            Some("command permission awaiting approval in AGY")
        );

        let mut sub_done = sub_ev;
        sub_done.id = EventId::new("E-SUB-DONE-1");
        sub_done.ts_ms = 3_000;
        sub_done.kind = EventKind::TurnComplete;
        sub_done.native_event = "Stop".into();
        apply_event(&mut st, &sub_done, None, Some(pane), PaneResolution::Env);
        assert_eq!(st.sessions[&root_sid].state, SessionState::NeedsPermission);
        assert_eq!(
            st.sessions[&root_sid].last_error.as_deref(),
            Some("command permission awaiting approval in AGY")
        );
    }

    #[test]
    fn feishu_unread_pruned_on_working_interrupted_session_end_and_turn_advance() {
        use super::super::state::FeishuUnreadInboxItem;

        let mk_ev = |sid: &str, kind: EventKind, ts_ms: u64| NormalizedEvent {
            v: PROTO_VERSION,
            id: EventId::new(format!("E-{ts_ms}")),
            ts_ms,
            agent: AgentKind::Codex,
            custom_agent: None,
            kind,
            confidence: Confidence::Exact,
            session_id: SessionId::new(sid),
            subagent_id: None,
            pane: Some(PaneId::new("%33")),
            cwd: Some("/tmp/demo".into()),
            model: None,
            native_event: "Hook".into(),
            transcript_path: None,
            bind_token: None,
            detail: EventDetail::default(),
        };

        let seed = |st: &mut State, sid: &SessionId, state: SessionState, since_ms: u64| {
            let ev0 = mk_ev(sid.as_str(), EventKind::TurnComplete, since_ms);
            let mut rec = new_record(
                sid.clone(),
                &ev0,
                Some(PaneId::new("%33")),
                PaneResolution::Env,
                None,
            );
            rec.state = state;
            rec.state_since_ms = since_ms;
            st.sessions.insert(sid.clone(), rec);
            st.feishu_unread_inbox.push(FeishuUnreadInboxItem {
                session_id: sid.clone(),
                state_since_ms: since_ms,
                message_id: format!("om_{since_ms}"),
                title: Some("done".into()),
                sent_ms: since_ms + 10,
                escalated_ms: since_ms + 20,
            });
        };

        // 1. Working clears feishu_unread_inbox.
        let mut st = State::default();
        let sid = SessionId::new("sess-prune-1");
        seed(&mut st, &sid, SessionState::Idle, 1_000);
        apply_event(
            &mut st,
            &mk_ev(sid.as_str(), EventKind::Working, 2_000),
            None,
            Some(PaneId::new("%33")),
            PaneResolution::Env,
        );
        assert!(st.feishu_unread_inbox.is_empty());

        // 2. Interrupted while Idle clears feishu_unread_inbox.
        let mut st2 = State::default();
        seed(&mut st2, &sid, SessionState::Idle, 1_000);
        apply_event(
            &mut st2,
            &mk_ev(sid.as_str(), EventKind::Interrupted, 2_000),
            None,
            Some(PaneId::new("%33")),
            PaneResolution::Env,
        );
        assert!(st2.feishu_unread_inbox.is_empty());

        // 3. SessionEnd clears feishu_unread_inbox.
        let mut st3 = State::default();
        seed(&mut st3, &sid, SessionState::Idle, 1_000);
        apply_event(
            &mut st3,
            &mk_ev(sid.as_str(), EventKind::SessionEnd, 2_000),
            None,
            Some(PaneId::new("%33")),
            PaneResolution::Env,
        );
        assert!(st3.feishu_unread_inbox.is_empty());

        // 4. TurnComplete advancing state_since_ms (e.g. from Error -> Idle) prunes older turn.
        let mut st4 = State::default();
        seed(&mut st4, &sid, SessionState::Error, 1_000);
        apply_event(
            &mut st4,
            &mk_ev(sid.as_str(), EventKind::TurnComplete, 2_000),
            None,
            Some(PaneId::new("%33")),
            PaneResolution::Env,
        );
        assert!(st4.feishu_unread_inbox.is_empty());
    }

    #[test]
    fn agy_subagent_fully_idle_never_unblocks_parent_or_leaks_active_count() {
        let mut st = State::default();
        let pane = PaneId::new("%12");
        let parent_sid = SessionId::new("agy-root-1");
        let mut start_ev = mk_agy_idle_event(parent_sid.as_str(), 1_000);
        start_ev.kind = EventKind::Working;
        start_ev.native_event = "PreInvocation".into();
        apply_event(
            &mut st,
            &start_ev,
            Some("/Users/demo".into()),
            Some(pane.clone()),
            PaneResolution::Env,
        );
        assert_eq!(st.sessions[&parent_sid].state, SessionState::Working);

        // First subagent turn + TurnComplete with fully_idle=true must NOT flip parent Idle or synthesize TurnComplete.
        let sub_sid = SessionId::new("sub-worker-1");
        let mut sub_work = mk_agy_idle_event(sub_sid.as_str(), 2_000);
        sub_work.kind = EventKind::Working;
        sub_work.native_event = "PreInvocation".into();
        apply_event(
            &mut st,
            &sub_work,
            Some("/Users/demo".into()),
            Some(pane.clone()),
            PaneResolution::Env,
        );
        assert_eq!(st.sessions[&parent_sid].active_subagents, 1);

        let mut sub_done = mk_agy_idle_event(sub_sid.as_str(), 3_000);
        sub_done.detail.fully_idle = Some(true);
        let applied = apply_event(
            &mut st,
            &sub_done,
            Some("/Users/demo".into()),
            Some(pane.clone()),
            PaneResolution::Env,
        );
        assert_eq!(st.sessions[&parent_sid].state, SessionState::Working);
        assert_eq!(st.sessions[&parent_sid].active_subagents, 0);
        assert!(applied.route_event.is_none());
        assert_eq!(applied.route.as_ref().map(|(_, sub)| *sub), Some(true));

        // Cron subagent waking again (Working -> Error with fully_idle=true -> Working -> TurnComplete) keeps counts balanced.
        sub_work.ts_ms = 4_000;
        apply_event(
            &mut st,
            &sub_work,
            Some("/Users/demo".into()),
            Some(pane.clone()),
            PaneResolution::Env,
        );
        assert_eq!(st.sessions[&parent_sid].active_subagents, 1);

        let mut sub_err = mk_agy_idle_event(sub_sid.as_str(), 5_000);
        sub_err.kind = EventKind::Error;
        sub_err.detail.fully_idle = Some(true);
        sub_err.detail.error = Some("EOF".into());
        let err_applied = apply_event(
            &mut st,
            &sub_err,
            Some("/Users/demo".into()),
            Some(pane.clone()),
            PaneResolution::Env,
        );
        assert_eq!(st.sessions[&parent_sid].state, SessionState::Working);
        assert_eq!(st.sessions[&parent_sid].active_subagents, 0);
        assert!(err_applied.route_event.is_none());
        assert_eq!(st.sessions[&parent_sid].subagent_count, 1);
    }

    #[test]
    fn agy_depth2_and_idle_coordinator_fold_without_evicting_root() {
        let mut st = State::default();
        let pane = PaneId::new("%12");
        let root_sid = SessionId::new("coord-root");
        let worker_sid = SessionId::new("worker-1");
        let grandchild_sid = SessionId::new("helper-2");
        let db_child_sid = SessionId::new("helper-db-3");

        // Coordinator is Idle (swarm waiting), but worker-1 is still Working on %12.
        st.sessions.insert(
            root_sid.clone(),
            SessionRecord {
                session_id: root_sid.clone(),
                agent: AgentKind::Agy,
                custom_agent: None,
                pane: Some(pane.clone()),
                pane_resolution: PaneResolution::Env,
                cwd: Some("/Users/demo".into()),
                git_root: None,
                model: Some("Orchestrator · gemini-4-neon".into()),
                effort: Some("xhigh".into()),
                state: SessionState::Idle,
                state_since_ms: 1_000,
                last_event_id: None,
                last_event_ms: 1_000,
                last_message: None,
                last_error: None,
                parent_session_id: None,
                is_subagent: false,
                subagent_count: 1,
                active_subagents: 1,
                stage: None,
                unread_inbox: 0,
                confidence: Confidence::Exact,
                tmux_target: Some("learning:6.0".into()),
                tmux_label: Some("learning".into()),
                discovered_only: false,
                transcript_path: None,
                metrics: None,
                host_id: None,
                host_display_name: None,
                mux_kind: None,
                resume_id: None,
                suspended_at_ms: None,
                recovery: None,
                service_tier: None,
                agy_orchestrator: None,
                rollover_from: None,
                rollover_to: None,
            },
        );
        st.sessions.insert(
            worker_sid.clone(),
            SessionRecord {
                session_id: worker_sid.clone(),
                agent: AgentKind::Agy,
                custom_agent: None,
                pane: Some(pane.clone()),
                pane_resolution: PaneResolution::Env,
                cwd: Some("/Users/demo".into()),
                git_root: None,
                model: Some("gemini-4-neon-high".into()),
                effort: Some("high".into()),
                state: SessionState::Working,
                state_since_ms: 2_000,
                last_event_id: None,
                last_event_ms: 2_000,
                last_message: None,
                last_error: None,
                parent_session_id: Some(root_sid.clone()),
                is_subagent: true,
                subagent_count: 0,
                active_subagents: 0,
                stage: None,
                unread_inbox: 0,
                confidence: Confidence::Heuristic,
                tmux_target: None,
                tmux_label: None,
                discovered_only: false,
                transcript_path: None,
                metrics: None,
                host_id: None,
                host_display_name: None,
                mux_kind: None,
                resume_id: None,
                suspended_at_ms: None,
                recovery: None,
                service_tier: None,
                agy_orchestrator: None,
                rollover_from: None,
                rollover_to: None,
            },
        );

        let mut g_ev = mk_agy_idle_event(grandchild_sid.as_str(), 3_000);
        g_ev.kind = EventKind::Working;
        apply_event(
            &mut st,
            &g_ev,
            Some("/Users/demo".into()),
            Some(pane.clone()),
            PaneResolution::Env,
        );
        assert!(st.sessions[&grandchild_sid].is_subagent);
        assert_eq!(
            st.sessions[&grandchild_sid].parent_session_id.as_ref(),
            Some(&root_sid)
        );
        assert_eq!(st.sessions[&root_sid].state, SessionState::Idle);

        // Even when worker is idle, SQLite root_parent folds grandchild safely under coordinator root.
        if let Some(w) = st.sessions.get_mut(&worker_sid) {
            w.state = SessionState::Idle;
        }
        let mut db_ev = mk_agy_idle_event(db_child_sid.as_str(), 4_000);
        db_ev.kind = EventKind::Working;
        apply_event_with_ctx(
            &mut st,
            &db_ev,
            Some("/Users/demo".into()),
            Some(pane),
            PaneResolution::Env,
            None,
            Some(root_sid.clone()),
        );
        assert!(st.sessions[&db_child_sid].is_subagent);
        assert_eq!(
            st.sessions[&db_child_sid].parent_session_id.as_ref(),
            Some(&root_sid)
        );
        assert_eq!(st.sessions[&root_sid].state, SessionState::Idle);
    }

    #[test]
    fn cross_pane_session_end_never_evicts_and_os_owner_pid_controls_child_folding() {
        let mut st = State::default();
        let pane12 = PaneId::new("%12");
        let pane47 = PaneId::new("%47");
        let agy_root = SessionId::new("agy-12");
        let codex_47 = SessionId::new("codex-47");

        st.sessions.insert(
            agy_root.clone(),
            SessionRecord {
                session_id: agy_root.clone(),
                agent: AgentKind::Agy,
                custom_agent: None,
                pane: Some(pane12.clone()),
                pane_resolution: PaneResolution::Env,
                cwd: Some("/Users/demo".into()),
                git_root: None,
                model: None,
                effort: None,
                state: SessionState::Working,
                state_since_ms: 1_000,
                last_event_id: None,
                last_event_ms: 1_000,
                last_message: None,
                last_error: None,
                parent_session_id: None,
                is_subagent: false,
                subagent_count: 0,
                active_subagents: 0,
                stage: None,
                unread_inbox: 0,
                confidence: Confidence::Exact,
                tmux_target: Some("learning:6.0".into()),
                tmux_label: Some("learning".into()),
                discovered_only: false,
                transcript_path: None,
                metrics: None,
                host_id: None,
                host_display_name: None,
                mux_kind: None,
                resume_id: None,
                suspended_at_ms: None,
                recovery: None,
                service_tier: None,
                agy_orchestrator: None,
                rollover_from: None,
                rollover_to: None,
            },
        );
        st.sessions.insert(
            codex_47.clone(),
            SessionRecord {
                session_id: codex_47.clone(),
                agent: AgentKind::Codex,
                custom_agent: None,
                pane: Some(pane47.clone()),
                pane_resolution: PaneResolution::Env,
                cwd: Some("/Users/demo".into()),
                git_root: None,
                model: None,
                effort: None,
                state: SessionState::Idle,
                state_since_ms: 1_000,
                last_event_id: None,
                last_event_ms: 1_000,
                last_message: None,
                last_error: None,
                parent_session_id: None,
                is_subagent: false,
                subagent_count: 0,
                active_subagents: 0,
                stage: None,
                unread_inbox: 0,
                confidence: Confidence::Exact,
                tmux_target: Some("work:1.0".into()),
                tmux_label: Some("work".into()),
                discovered_only: false,
                transcript_path: None,
                metrics: None,
                host_id: None,
                host_display_name: None,
                mux_kind: None,
                resume_id: None,
                suspended_at_ms: None,
                recovery: None,
                service_tier: None,
                agy_orchestrator: None,
                rollover_from: None,
                rollover_to: None,
            },
        );

        // SessionEnd for codex-47 arriving with polluted %12 preserves both sessions' panes and states.
        let mut end_ev = mk_agy_idle_event(codex_47.as_str(), 2_000);
        end_ev.agent = AgentKind::Codex;
        end_ev.kind = EventKind::SessionEnd;
        end_ev.native_event = "SessionEnd".into();
        apply_event(
            &mut st,
            &end_ev,
            None,
            Some(pane12.clone()),
            PaneResolution::Env,
        );
        assert_eq!(st.sessions[&agy_root].state, SessionState::Working);
        assert_eq!(st.sessions[&agy_root].pane.as_ref(), Some(&pane12));
        assert_eq!(st.sessions[&codex_47].state, SessionState::Ended);
        assert_eq!(st.sessions[&codex_47].pane.as_ref(), Some(&pane47));

        // With live AGY owner PID on %12, a nested `codex exec` child folds cleanly under agy-12.
        let mut exec_ev = mk_agy_idle_event("codex-exec-sub", 3_000);
        exec_ev.agent = AgentKind::Codex;
        exec_ev.kind = EventKind::Working;
        let child_ctx = starfane_tmux::HookPaneProcessContext {
            owner_agent: Some(AgentKind::Agy),
            owner_custom_agent: None,
            owner_pid: Some(1010),
            hook_is_descendant_of_pane: true,
            hook_agent_pid: Some(1021),
            hook_is_non_interactive_subcli: true,
        };
        apply_event_with_ctx(
            &mut st,
            &exec_ev,
            None,
            Some(pane12.clone()),
            PaneResolution::Env,
            Some(&child_ctx),
            None,
        );
        let sub_key = SessionId::new("codex-exec-sub");
        assert!(st.sessions[&sub_key].is_subagent);
        assert_eq!(
            st.sessions[&sub_key].parent_session_id.as_ref(),
            Some(&agy_root)
        );
        assert_eq!(st.sessions[&agy_root].state, SessionState::Working);

        // When old AGY crashed and user started interactive Codex (owner_agent=Codex), Codex becomes root and replaces agy-12!
        let mut real_codex = mk_agy_idle_event("codex-new-root", 4_000);
        real_codex.agent = AgentKind::Codex;
        real_codex.kind = EventKind::SessionStart;
        let takeover_ctx = starfane_tmux::HookPaneProcessContext {
            owner_agent: Some(AgentKind::Codex),
            owner_custom_agent: None,
            owner_pid: Some(2050),
            hook_is_descendant_of_pane: true,
            hook_agent_pid: Some(2050),
            hook_is_non_interactive_subcli: false,
        };
        apply_event_with_ctx(
            &mut st,
            &real_codex,
            None,
            Some(pane12),
            PaneResolution::Env,
            Some(&takeover_ctx),
            None,
        );
        let new_root = SessionId::new("codex-new-root");
        assert!(!st.sessions[&new_root].is_subagent);
        assert_eq!(st.sessions[&agy_root].state, SessionState::Ended);
    }

    #[test]
    fn parallel_subagents_hold_parent_permission_and_handoffs_migrate_on_upgrade() {
        let mut st = State::default();
        let pane = PaneId::new("%22");
        let leg = SessionId::new("tmux-%22");
        let real = SessionId::new("claude-real-1");
        let h_id = HandoffId::new("H-LEGACY-1");

        st.sessions.insert(
            leg.clone(),
            SessionRecord {
                session_id: leg.clone(),
                agent: AgentKind::Claude,
                custom_agent: None,
                pane: Some(pane.clone()),
                pane_resolution: PaneResolution::Env,
                cwd: Some("/Users/demo".into()),
                git_root: None,
                model: Some("opus".into()),
                effort: Some("high".into()),
                state: SessionState::Idle,
                state_since_ms: 500,
                last_event_id: None,
                last_event_ms: 500,
                last_message: Some("parent answer".into()),
                last_error: None,
                parent_session_id: None,
                is_subagent: false,
                subagent_count: 0,
                active_subagents: 0,
                stage: None,
                unread_inbox: 0,
                confidence: Confidence::Heuristic,
                tmux_target: Some("dev:0.0".into()),
                tmux_label: Some("dev-claude".into()),
                discovered_only: true,
                transcript_path: None,
                metrics: None,
                host_id: None,
                host_display_name: None,
                mux_kind: None,
                resume_id: None,
                suspended_at_ms: None,
                recovery: None,
                service_tier: None,
                agy_orchestrator: None,
                rollover_from: None,
                rollover_to: None,
            },
        );
        st.handoffs.insert(
            h_id.clone(),
            HandoffPacket {
                v: PROTO_VERSION,
                id: h_id.clone(),
                pipeline_id: None,
                from: AuthorRef {
                    session_id: SessionId::new("caller-1"),
                    agent: AgentKind::Agy,
                    model: None,
                },
                to: HandoffTarget {
                    session_id: Some(leg.clone()),
                    agent: Some(AgentKind::Claude),
                    pane: Some(pane.clone()),
                    stage: None,
                },
                intent: HandoffIntent::Review,
                mode: AccessMode::ReadOnly,
                repo: None,
                summary: "review".into(),
                body_md: "body".into(),
                self_test: None,
                refs: Vec::new(),
                todo: Vec::new(),
                diff: None,
                status: HandoffStatus::Pending,
                created_ms: 600,
                updated_ms: None,
            },
        );

        let mut start_ev = mk_agy_idle_event(real.as_str(), 1_000);
        start_ev.agent = AgentKind::Claude;
        start_ev.kind = EventKind::Working;
        start_ev.model = Some("opus".into());
        start_ev.detail.last_message = Some("root working".into());
        apply_event(
            &mut st,
            &start_ev,
            None,
            Some(pane.clone()),
            PaneResolution::Env,
        );
        assert_eq!(st.handoffs[&h_id].to.session_id.as_ref(), Some(&real));

        // Subagent 1 requests permission -> parent NeedsPermission.
        let mut perm_ev = start_ev.clone();
        perm_ev.id = EventId::new("E-perm");
        perm_ev.ts_ms = 2_000;
        perm_ev.subagent_id = Some("w1".into());
        perm_ev.kind = EventKind::NeedsPermission;
        perm_ev.model = Some("haiku".into());
        apply_event(
            &mut st,
            &perm_ev,
            None,
            Some(pane.clone()),
            PaneResolution::Env,
        );
        assert_eq!(st.sessions[&real].state, SessionState::NeedsPermission);

        // Parallel subagent 2 sends ToolEnd + Error + TurnComplete with model=haiku and error/last_message.
        let mut w2_ev = perm_ev.clone();
        w2_ev.id = EventId::new("E-w2");
        w2_ev.ts_ms = 3_000;
        w2_ev.subagent_id = Some("w2".into());
        w2_ev.kind = EventKind::Error;
        w2_ev.detail.error = Some("subagent rate limit".into());
        w2_ev.detail.last_message = Some("subagent text".into());
        apply_event(
            &mut st,
            &w2_ev,
            None,
            Some(pane.clone()),
            PaneResolution::Env,
        );
        assert_eq!(st.sessions[&real].state, SessionState::NeedsPermission);
        assert_eq!(st.sessions[&real].model.as_deref(), Some("opus"));
        assert_eq!(st.sessions[&real].last_error, None);
        assert_eq!(
            st.sessions[&real].last_message.as_deref(),
            Some("root working")
        );

        let mut w2_end = w2_ev;
        w2_end.id = EventId::new("E-w2-end");
        w2_end.ts_ms = 4_000;
        w2_end.kind = EventKind::TurnComplete;
        apply_event(&mut st, &w2_end, None, Some(pane), PaneResolution::Env);
        // Must STILL be NeedsPermission because w1 has not resumed yet!
        assert_eq!(st.sessions[&real].state, SessionState::NeedsPermission);
    }

    #[test]
    fn canonical_agy_orchestrator_preserved_across_worker_and_step_model_hooks() {
        let mut st = State::default();
        let pane = PaneId::new("%91");
        let leg = SessionId::new("tmux-%91");
        let real = SessionId::new("agy-orch-uuid-91");
        let orch = AgyOrchestratorConfig {
            planner_model: "gemini-4-neon".into(),
            planner_effort: Some("xhigh".into()),
            planner_label: Some("Gemini 4 Neon (XHigh)".into()),
            executor_model: "gemini-4-hydrogen".into(),
            executor_effort: Some("high".into()),
            executor_label: Some("Gemini 4 Hydrogen (High)".into()),
        };
        st.sessions.insert(
            leg.clone(),
            SessionRecord {
                session_id: leg,
                agent: AgentKind::Agy,
                custom_agent: None,
                pane: Some(pane.clone()),
                pane_resolution: PaneResolution::Env,
                cwd: Some("/tmp".into()),
                git_root: None,
                model: Some("gemini-pro-orchestrator-neon".into()),
                effort: Some("fixed".into()),
                state: SessionState::Starting,
                state_since_ms: 500,
                last_event_id: None,
                last_event_ms: 500,
                last_message: None,
                last_error: None,
                parent_session_id: None,
                is_subagent: false,
                subagent_count: 0,
                active_subagents: 0,
                stage: None,
                unread_inbox: 0,
                confidence: Confidence::Heuristic,
                tmux_target: Some("dev:1.0".into()),
                tmux_label: Some("dev-win".into()),
                discovered_only: true,
                transcript_path: None,
                metrics: None,
                host_id: None,
                host_display_name: None,
                mux_kind: Some("tmux".into()),
                resume_id: None,
                suspended_at_ms: None,
                recovery: None,
                service_tier: None,
                agy_orchestrator: Some(orch.clone()),
                rollover_from: None,
                rollover_to: None,
            },
        );

        let mut ev = mk_agy_idle_event(real.as_str(), 1_000);
        ev.kind = EventKind::Working;
        ev.model = Some("gemini-4-hydrogen-high".into());
        apply_event(&mut st, &ev, None, Some(pane), PaneResolution::Env);

        assert_eq!(
            st.sessions[&real].model.as_deref(),
            Some("gemini-pro-orchestrator-neon")
        );
        assert_eq!(st.sessions[&real].effort.as_deref(), Some("fixed"));
        assert_eq!(st.sessions[&real].agy_orchestrator, Some(orch));
    }

    #[test]
    fn codex_memory_task_matches_memories_and_memories_v2_variants() {
        assert!(is_codex_memory_task(
            AgentKind::Codex,
            Some("/Users/wujie/.codex/memories"),
            None
        ));
        assert!(is_codex_memory_task(
            AgentKind::Codex,
            Some("/Users/wujie/.codex/memories_v2"),
            None
        ));
        assert!(is_codex_memory_task(
            AgentKind::Codex,
            Some("/Users/wujie/.codex/memories_v2/stage"),
            None
        ));
        assert!(is_codex_memory_task(
            AgentKind::Codex,
            Some("/Users/wujie/Work/app"),
            Some("/Users/wujie/.codex/memories_v2/rollout-1.jsonl")
        ));
        assert!(!is_codex_memory_task(
            AgentKind::Codex,
            Some("/Users/wujie/Documents/Codex/2026-12-24/memories_project"),
            None
        ));
        assert!(!is_codex_memory_task(
            AgentKind::Claude,
            Some("/Users/wujie/.codex/memories_v2"),
            None
        ));
    }
}
