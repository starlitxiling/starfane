//! Playbook engine: pipelines, stage lifecycle, inbox, handoffs and
//! plan / triage / rca / report artifacts. Reviews live in `review.rs`.

use super::delivery::SpawnPlan;
use super::state::{BindPurpose, StoredArtifact, WorktreeInfo};
use super::tasks::{self, StageCtx};
use super::{lock, to_json, util, Core};
use crate::config::TeamConfig;
use crate::notice::{ActionStyle, Notice, NoticeAction, NoticeKind};
use starfane_proto::*;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

fn action(op: &str, label: &str, style: ActionStyle) -> NoticeAction {
    NoticeAction {
        op: op.into(),
        label: label.into(),
        style,
        finding_id: None,
    }
}

fn is_write_stage(stage: StageKind) -> bool {
    matches!(stage, StageKind::Implement | StageKind::Deep)
}

pub(crate) fn g2_config() -> starfane_evidence::G2Config {
    starfane_evidence::G2Config::default()
}

impl Core {
    // ------------------------------------------------------------------
    // Queries
    // ------------------------------------------------------------------

    pub(crate) fn list_sessions(
        &self,
        project: Option<&str>,
        host_id: Option<&HostId>,
        subs: bool,
        include_ended: bool,
    ) -> Vec<SessionRecord> {
        let want_host = host_id.map(|h| h.as_str().trim()).filter(|h| !h.is_empty());
        let want_project = project.map(str::trim).filter(|s| !s.is_empty());
        let resolved_root = want_project.and_then(|p| self.find_project(p).ok());
        let st = lock(&self.inner.state);
        let matcher = want_project
            .map(|needle| ProjectSessionMatcher::new(&st, needle, resolved_root.as_deref()));
        st.sessions
            .values()
            .filter(|s| subs || !s.is_subagent)
            .filter(|s| include_ended || s.state != SessionState::Ended)
            .filter(|s| want_host.is_none_or(|hid| s.effective_host_id() == hid))
            .filter(|s| matcher.as_ref().is_none_or(|m| m.matches_session(s)))
            .cloned()
            .collect()
    }

    pub(crate) fn ack_session(&self, sid: &SessionId) -> Result<SessionRecord, ApiError> {
        let updated = {
            let mut st = lock(&self.inner.state);
            let pane = {
                let s = st
                    .sessions
                    .get_mut(sid)
                    .ok_or_else(|| ApiError::not_found(format!("session {sid}")))?;
                s.last_error = None;
                s.recovery = None;
                if matches!(
                    s.state,
                    SessionState::Error | SessionState::NeedsPermission | SessionState::NeedsInput
                ) {
                    s.state = SessionState::Idle;
                    s.state_since_ms = id::now_ms();
                }
                s.pane.clone()
            };
            st.unconfirmed.retain(|a| {
                a.session_id.as_ref() != Some(sid)
                    && pane
                        .as_ref()
                        .is_none_or(|p| a.session_id != Some(super::discover::legacy_session_id(p)))
            });
            st.sessions
                .get(sid)
                .cloned()
                .ok_or_else(|| ApiError::not_found(format!("session {sid}")))?
        };
        self.on_session_ack_recovery(sid);
        self.mark_dirty();
        self.publish_session(updated.clone());
        self.mirror_tmux_status(&updated);
        self.refresh_attention();
        Ok(updated)
    }

    pub(crate) fn list_pipelines(
        &self,
        project: Option<&str>,
        include_done: bool,
    ) -> Vec<PipelineSpec> {
        let root = project.and_then(|p| self.find_project(p).ok());
        lock(&self.inner.state)
            .pipelines
            .values()
            .filter(|p| {
                include_done
                    || !matches!(
                        p.status,
                        PipelineStatus::Done | PipelineStatus::Cancelled | PipelineStatus::Failed
                    )
            })
            .filter(|p| root.as_ref().is_none_or(|r| &p.project.root == r))
            .cloned()
            .collect()
    }

    pub(crate) fn list_handoffs(
        &self,
        session: Option<&SessionId>,
        pipeline: Option<&PipelineId>,
    ) -> Vec<HandoffPacket> {
        let (mut list, cold_ids) = {
            let st = lock(&self.inner.state);
            let list: Vec<HandoffPacket> = st
                .handoffs
                .values()
                .filter(|h| {
                    session.is_none_or(|s| {
                        &h.from.session_id == s || h.to.session_id.as_ref() == Some(s)
                    })
                })
                .filter(|h| pipeline.is_none_or(|p| h.pipeline_id.as_ref() == Some(p)))
                .cloned()
                .collect();
            (list, st.cold_handoff_ids.clone())
        };
        if !cold_ids.is_empty() {
            if let Ok(db) = self.inner.store.db() {
                for h in &mut list {
                    if cold_ids.contains(&h.id) && h.body_md.is_empty() {
                        if let Ok(Some(full)) = db.load_handoff_packet(&h.id) {
                            *h = full;
                        }
                    }
                }
            }
        }
        list
    }

    pub(crate) async fn resolve_identity_with_pid_tree(
        &self,
        agent: AgentKind,
        cwd: Option<String>,
        mut pane: Option<PaneId>,
        bind_token: Option<BindToken>,
        hint: Option<SessionId>,
        pid_chain: Vec<u32>,
    ) -> IdentityResolution {
        if let Some(ref p) = pane {
            if !pid_chain.is_empty() {
                let core = self.clone();
                let pane_c = p.clone();
                let pid_chain_c = pid_chain.clone();
                let pane_matches_pid = tokio::task::spawn_blocking(move || {
                    let Ok(panes) = core.inner.mux.list_all_panes() else {
                        return true;
                    };
                    match panes.into_iter().find(|info| info.pane_id == pane_c) {
                        Some(info) if info.pane_pid > 0 => pid_chain_c.contains(&info.pane_pid),
                        _ => true,
                    }
                })
                .await
                .unwrap_or(true);
                if !pane_matches_pid {
                    log::info!(
                        "resolve_identity: dropping stale inherited pane {p} not in caller pid_chain"
                    );
                    pane = None;
                }
            }
        }
        if let Some(exact) =
            self.resolve_identity_exact(agent, pane.as_ref(), bind_token.as_ref(), hint.as_ref())
        {
            return exact;
        }
        // When an agent CLI (e.g. Codex) strips TMUX_PANE / ZELLIJ_PANE_ID from MCP subprocesses,
        // walk the caller's ancestor PID chain against live mux panes before falling back to CWD.
        if pane.is_none() && !pid_chain.is_empty() {
            let core = self.clone();
            let resolved_pane = tokio::task::spawn_blocking(move || {
                let panes = core.inner.mux.list_all_panes().ok()?;
                let hint = starfane_tmux::PaneHint {
                    agent,
                    env_pane: None,
                    pid_chain,
                    cwd: None,
                };
                match starfane_tmux::resolve_pane(&panes, &hint) {
                    (Some(p), PaneResolution::PidTree) => Some(p),
                    _ => None,
                }
            })
            .await
            .ok()
            .flatten();
            if let Some(p) = resolved_pane {
                let st = lock(&self.inner.state);
                if let Some(s) = st.session_for_pane(&p).filter(|s| s.agent == agent) {
                    return IdentityResolution::Resolved {
                        session_id: s.session_id.clone(),
                        via: PaneResolution::PidTree,
                    };
                }
            }
        }
        self.resolve_identity(agent, cwd, pane, bind_token, hint)
    }

    fn resolve_identity_exact(
        &self,
        agent: AgentKind,
        pane: Option<&PaneId>,
        bind_token: Option<&BindToken>,
        hint: Option<&SessionId>,
    ) -> Option<IdentityResolution> {
        let st = lock(&self.inner.state);
        if let Some(tok) = bind_token {
            if let Some(sid) = st.binds.get(tok).and_then(|b| b.session_id.clone()) {
                return Some(IdentityResolution::Resolved {
                    session_id: sid,
                    via: PaneResolution::BindToken,
                });
            }
        }
        if let Some(h) = hint.filter(|h| st.sessions.contains_key(*h)) {
            return Some(IdentityResolution::Resolved {
                session_id: h.clone(),
                via: PaneResolution::Env,
            });
        }
        if let Some(p) = pane {
            if let Some(s) = st.session_for_pane(p).filter(|s| s.agent == agent) {
                return Some(IdentityResolution::Resolved {
                    session_id: s.session_id.clone(),
                    via: PaneResolution::Env,
                });
            }
        }
        None
    }

    pub(crate) fn resolve_identity(
        &self,
        agent: AgentKind,
        cwd: Option<String>,
        pane: Option<PaneId>,
        bind_token: Option<BindToken>,
        hint: Option<SessionId>,
    ) -> IdentityResolution {
        let st = lock(&self.inner.state);
        if let Some(tok) = &bind_token {
            if let Some(sid) = st.binds.get(tok).and_then(|b| b.session_id.clone()) {
                return IdentityResolution::Resolved {
                    session_id: sid,
                    via: PaneResolution::BindToken,
                };
            }
        }
        if let Some(h) = hint.filter(|h| st.sessions.contains_key(h)) {
            return IdentityResolution::Resolved {
                session_id: h,
                via: PaneResolution::Env,
            };
        }
        if let Some(p) = &pane {
            if let Some(s) = st.session_for_pane(p).filter(|s| s.agent == agent) {
                return IdentityResolution::Resolved {
                    session_id: s.session_id.clone(),
                    via: PaneResolution::Env,
                };
            }
        }
        let Some(cwd) = cwd else {
            return IdentityResolution::Unknown;
        };
        let cwd_root = st.git_roots.get(&cwd).cloned().flatten();
        let candidates: Vec<SessionRecord> = st
            .sessions
            .values()
            .filter(|s| !s.is_subagent && s.agent == agent && s.state != SessionState::Ended)
            .filter(|s| {
                s.cwd.as_deref() == Some(cwd.as_str())
                    || (cwd_root.is_some() && s.git_root == cwd_root)
                    || s.git_root
                        .as_deref()
                        .is_some_and(|r| util::path_starts_with(&cwd, r))
            })
            .cloned()
            .collect();
        match candidates.len() {
            0 => IdentityResolution::Unknown,
            1 => IdentityResolution::Resolved {
                session_id: candidates[0].session_id.clone(),
                via: PaneResolution::CwdMatch,
            },
            _ => IdentityResolution::Ambiguous { candidates },
        }
    }

    pub(crate) fn reject_superseded_ended_caller(&self, sid: &SessionId) -> Result<(), ApiError> {
        let st = lock(&self.inner.state);
        let Some(cur) = st.sessions.get(sid) else {
            return Ok(());
        };
        if cur.state == SessionState::Ended {
            if let Some(ref pane) = cur.pane {
                let replaced = st.sessions.values().any(|other| {
                    !other.is_subagent
                        && other.session_id != *sid
                        && other.state != SessionState::Ended
                        && other.pane.as_ref() == Some(pane)
                });
                if replaced {
                    return Err(ApiError::new(
                        ErrorCode::Conflict,
                        format!("session {sid} has ended and been superseded on pane {pane}"),
                    ));
                }
            }
        }
        Ok(())
    }

    pub(crate) fn read_inbox(
        &self,
        sid: &SessionId,
        mark: bool,
    ) -> Result<Vec<InboxItem>, ApiError> {
        self.reject_superseded_ended_caller(sid)?;
        let mut st = lock(&self.inner.state);
        if !st.sessions.contains_key(sid) {
            return Err(ApiError::not_found(format!("unknown session {sid}")));
        }
        let items: Vec<InboxItem> = match st.inbox.get_mut(sid) {
            Some(entries) => {
                let out: Vec<InboxItem> = entries
                    .iter_mut()
                    .filter(|e| !e.delivered)
                    .map(|e| {
                        if mark {
                            e.delivered = true;
                            e.poke_pending = false;
                        }
                        e.item.clone()
                    })
                    .collect();
                if mark {
                    entries.retain(|e| !e.delivered);
                }
                out
            }
            None => Vec::new(),
        };
        if st.inbox.get(sid).is_some_and(Vec::is_empty) {
            st.inbox.remove(sid);
        }
        st.recount_unread(sid);
        let snapshot = st.sessions.get(sid).cloned();
        drop(st);
        self.mark_dirty();
        if let Some(s) = snapshot {
            self.publish_session(s);
        }
        Ok(items)
    }

    pub(crate) fn report_progress(
        &self,
        sid: &SessionId,
        text: &str,
        notify_human: bool,
    ) -> Result<serde_json::Value, ApiError> {
        let session = lock(&self.inner.state)
            .sessions
            .get(sid)
            .cloned()
            .ok_or_else(|| ApiError::not_found(format!("unknown session {sid}")))?;
        if text.trim().is_empty() {
            return Err(ApiError::bad_request("text is empty"));
        }
        self.audit(
            "progress",
            serde_json::json!({"session": sid, "text": text}),
        );
        if notify_human {
            self.notify(Notice {
                key: format!(
                    "prog-{}-{}",
                    util::short_id(sid.as_str()),
                    id::now_ms() / 1000
                ),
                kind: NoticeKind::Progress,
                title: format!(
                    "📣 {}@{} 进展",
                    session.agent,
                    session.pane.as_ref().map(|p| p.as_str()).unwrap_or("?")
                ),
                body_md: text.to_string(),
                pipeline_id: session.stage.as_ref().map(|s| s.pipeline_id.clone()),
                session_id: Some(sid.clone()),
                review_id: None,
                actions: Vec::new(),
                binding_form: Vec::new(),
                reply_session: None,
                target_chat_override: None,
                interactive_prompt: None,
            });
        }
        Ok(serde_json::json!({}))
    }

    // ------------------------------------------------------------------
    // Utterance parsing & pipeline creation
    // ------------------------------------------------------------------

    fn team_for(&self, project_root: Option<&str>) -> TeamConfig {
        match project_root {
            Some(r) => TeamConfig::load(Path::new(r)).unwrap_or_else(|e| {
                log::warn!("team.toml: {e}; using defaults");
                TeamConfig::builtin()
            }),
            None => TeamConfig::builtin(),
        }
    }

    pub(crate) fn parse_utterance(
        &self,
        text: &str,
        playbook: Option<PlaybookKind>,
        project: Option<&str>,
    ) -> Result<serde_json::Value, ApiError> {
        if text.trim().is_empty() {
            return Err(ApiError::bad_request("text is empty"));
        }
        let root = match project {
            Some(p) => Some(self.find_project(p)?),
            None => None,
        };
        let team = self.team_for(root.as_deref());
        let ctx = starfane_binding::BindingContext {
            aliases: team.aliases.clone(),
            known_models: BTreeMap::new(),
        };
        let defaults = starfane_binding::PlaybookDefaults {
            feature: team.feature.clone(),
            debug: team.debug.clone(),
        };
        let mut parsed = starfane_binding::parse_binding_utterance(text, playbook, &ctx);
        starfane_binding::apply_defaults(&mut parsed, &defaults);
        let mut seen: Vec<String> = parsed
            .warnings
            .iter()
            .filter_map(|w| serde_json::to_string(w).ok())
            .collect();
        for w in starfane_binding::validate(&parsed, &ctx) {
            let key = serde_json::to_string(&w).unwrap_or_default();
            if !seen.contains(&key) {
                seen.push(key);
                parsed.warnings.push(w);
            }
        }
        to_json(parsed)
    }

    pub(crate) async fn create_pipeline(
        &self,
        req: CreatePipelineReq,
    ) -> Result<serde_json::Value, ApiError> {
        let root = req.project_root.trim().to_string();
        if root.is_empty() || !Path::new(&root).is_dir() {
            return Err(ApiError::bad_request(format!(
                "project_root {root:?} is not a directory"
            )));
        }
        let root = {
            let r = root.clone();
            tokio::task::spawn_blocking(move || util::git_root(Path::new(&r)).unwrap_or(r))
                .await
                .map_err(|e| ApiError::internal(e.to_string()))?
        };
        if req.goal.trim().is_empty() {
            return Err(ApiError::bad_request("goal is empty"));
        }
        let team = self.team_for(Some(&root));
        let options = req.options.clone().unwrap_or_else(|| team.options.clone());
        let mut bindings = team.defaults_for(req.playbook).clone();
        for (stage, b) in &req.bindings {
            if stage.playbook() != req.playbook {
                return Err(ApiError::bad_request(format!(
                    "stage {stage} is not part of the {} playbook",
                    req.playbook.as_str()
                )));
            }
            bindings.insert(*stage, b.clone());
        }
        let stages: Vec<StageSpec> = req
            .playbook
            .stages()
            .iter()
            .map(|s| {
                let mut b = bindings.get(s).cloned().unwrap_or_default();
                if *s == StageKind::TestReview && b.depth.is_none() {
                    b.depth = Some(options.review_depth);
                }
                StageSpec::template(*s, b, options.max_review_rounds)
            })
            .collect();
        let now = id::now_ms();
        let spec = PipelineSpec {
            v: PROTO_VERSION,
            id: PipelineId(id::new_id(id::prefix::PIPELINE)),
            playbook: req.playbook,
            goal: req.goal.trim().to_string(),
            status: PipelineStatus::AwaitingBindingConfirm,
            created_ms: now,
            updated_ms: now,
            project: ProjectRef {
                root: root.clone(),
                base_branch: None,
                worktree: WorktreeMode::Auto,
            },
            source: req.source.clone(),
            options,
            feishu_thread: None,
            stages,
        };
        lock(&self.inner.state)
            .pipelines
            .insert(spec.id.clone(), spec.clone());
        self.mark_dirty();
        self.publish_pipeline(spec.clone());
        if matches!(spec.source.via, Via::Feishu | Via::Mcp) {
            self.notify(binding_notice(&spec));
        }
        to_json(spec)
    }

    pub(crate) async fn confirm_pipeline(
        &self,
        pid: &PipelineId,
        overrides: Option<BTreeMap<StageKind, StageBinding>>,
    ) -> Result<serde_json::Value, ApiError> {
        let first = {
            let mut st = lock(&self.inner.state);
            let p = st
                .pipelines
                .get_mut(pid)
                .ok_or_else(|| ApiError::not_found(format!("pipeline {pid}")))?;
            if p.status != PipelineStatus::AwaitingBindingConfirm {
                return Err(ApiError::new(
                    ErrorCode::Conflict,
                    format!(
                        "pipeline {pid} is {:?}, not awaiting confirmation",
                        p.status
                    ),
                ));
            }
            if let Some(ov) = overrides {
                for (stage, b) in ov {
                    match p.stage_mut(stage) {
                        Some(s) => {
                            let depth = s.binding.depth;
                            s.binding = b;
                            if s.binding.depth.is_none() {
                                s.binding.depth = depth;
                            }
                        }
                        None => {
                            return Err(ApiError::bad_request(format!(
                                "stage {stage} is not part of this pipeline"
                            )))
                        }
                    }
                }
            }
            p.status = PipelineStatus::Running;
            p.updated_ms = id::now_ms();
            p.playbook.stages()[0]
        };
        self.mark_dirty();
        self.start_stage(pid, first).await?;
        self.pipeline_json(pid)
    }

    fn pipeline_json(&self, pid: &PipelineId) -> Result<serde_json::Value, ApiError> {
        lock(&self.inner.state)
            .pipelines
            .get(pid)
            .cloned()
            .ok_or_else(|| ApiError::not_found(format!("pipeline {pid}")))
            .and_then(to_json)
    }

    /// Mutate a pipeline under the lock, bump `updated_ms`, publish it.
    pub(crate) fn update_pipeline<R>(
        &self,
        pid: &PipelineId,
        f: impl FnOnce(&mut PipelineSpec) -> R,
    ) -> Result<R, ApiError> {
        let (r, snapshot) = {
            let mut st = lock(&self.inner.state);
            let p = st
                .pipelines
                .get_mut(pid)
                .ok_or_else(|| ApiError::not_found(format!("pipeline {pid}")))?;
            let r = f(p);
            p.updated_ms = id::now_ms();
            (r, p.clone())
        };
        self.mark_dirty();
        self.publish_pipeline(snapshot);
        Ok(r)
    }

    // ------------------------------------------------------------------
    // Stage lifecycle
    // ------------------------------------------------------------------

    /// Working directory for a stage (creates the worktree for write stages).
    async fn stage_cwd(&self, p: &PipelineSpec, stage: StageKind) -> String {
        let root = p.project.root.clone();
        let existing = lock(&self.inner.state).worktrees.get(&p.id).cloned();
        match &p.project.worktree {
            WorktreeMode::None => root,
            WorktreeMode::Path(path) => path.clone(),
            WorktreeMode::Auto => {
                if let Some(w) = existing {
                    return w.path;
                }
                if !is_write_stage(stage) {
                    return root;
                }
                let pid = p.id.0.clone();
                let r = root.clone();
                match tokio::task::spawn_blocking(move || util::worktree_add(Path::new(&r), &pid))
                    .await
                {
                    Ok(Ok((path, branch, base))) => {
                        lock(&self.inner.state).worktrees.insert(
                            p.id.clone(),
                            WorktreeInfo {
                                path: path.clone(),
                                branch,
                                base,
                            },
                        );
                        self.mark_dirty();
                        path
                    }
                    Ok(Err(e)) => {
                        log::warn!("worktree for {}: {e}; using project root", p.id);
                        root
                    }
                    Err(e) => {
                        log::error!("worktree task: {e}");
                        root
                    }
                }
            }
        }
    }

    pub(crate) fn worktree_base(&self, pid: &PipelineId) -> Option<String> {
        lock(&self.inner.state)
            .worktrees
            .get(pid)
            .map(|w| w.base.clone())
    }

    /// Bind a stage to a session (adopt or L4 spawn) and deliver its task.
    pub(crate) async fn start_stage(
        &self,
        pid: &PipelineId,
        stage: StageKind,
    ) -> Result<(), ApiError> {
        let p = lock(&self.inner.state)
            .pipelines
            .get(pid)
            .cloned()
            .ok_or_else(|| ApiError::not_found(format!("pipeline {pid}")))?;
        let spec = p
            .stage(stage)
            .cloned()
            .ok_or_else(|| ApiError::bad_request(format!("stage {stage} not in pipeline")))?;

        // Resolve `same_as` chain (up to 6 hops) into a concrete binding / session.
        let mut binding = spec.binding.clone();
        for _ in 0..6 {
            let Some(src) = binding.same_as else {
                break;
            };
            let Some(src_stage) = p.stage(src).cloned() else {
                binding.same_as = None;
                break;
            };
            if src_stage.binding.same_as.is_some() {
                binding = src_stage.binding;
                continue;
            }
            let alive = src_stage.session_id.filter(|sid| {
                lock(&self.inner.state)
                    .sessions
                    .get(sid)
                    .is_some_and(|s| s.state != SessionState::Ended)
            });
            let mut b = src_stage.binding;
            b.same_as = None;
            b.session = alive.map(SessionTarget::Session).unwrap_or_default();
            binding = b;
            break;
        }
        binding.same_as = None;
        let agent = binding
            .agent
            .ok_or_else(|| ApiError::bad_request(format!("stage {stage} has no agent binding")))?;
        let cwd = self.stage_cwd(&p, stage).await;
        let (title, body) = self.render_task(&p, stage, &cwd);
        let item = InboxItem {
            id: id::new_id("T"),
            kind: InboxKind::Task,
            from: None,
            created_ms: id::now_ms(),
            title,
            body_md: body,
            stage: Some(StageRef {
                pipeline_id: pid.clone(),
                stage,
            }),
            artifact: None,
            handoff_id: None,
            review_id: None,
        };
        let mut pointer = tasks::pointer(pid, stage, &p.goal);
        if agent == AgentKind::Agy {
            if let Some(slash) = binding.native.and_then(|n| n.slash()) {
                pointer = format!("{slash} {pointer}");
            }
        }

        let adopt = self.pick_session(&p, stage, &binding, agent, &cwd)?;
        match adopt {
            Some(session_id) => {
                let pane = {
                    let mut st = lock(&self.inner.state);
                    if let Some(s) = st.sessions.get_mut(&session_id) {
                        s.stage = Some(StageRef {
                            pipeline_id: pid.clone(),
                            stage,
                        });
                    }
                    st.sessions.get(&session_id).and_then(|s| s.pane.clone())
                };
                self.push_session_inbox(&session_id, item);
                self.update_pipeline(pid, |p| {
                    if let Some(s) = p.stage_mut(stage) {
                        s.status = StageStatus::Running;
                        s.session_id = Some(session_id.clone());
                        s.pane = pane.clone();
                        s.started_ms.get_or_insert(id::now_ms());
                    }
                })?;
                if let Some(s) = lock(&self.inner.state).sessions.get(&session_id).cloned() {
                    self.publish_session(s);
                }
                let allow = vec![DeliveryLevel::L1CodexQueue, DeliveryLevel::L2Inject];
                let core = self.clone();
                tokio::spawn(async move {
                    let r = core.deliver_line(&session_id, &pointer, &allow).await;
                    log::info!(
                        "stage task delivery to {session_id}: {:?} via {:?}",
                        r.status,
                        r.level
                    );
                });
            }
            None => {
                if !self.inner.cfg.agents.is_host_allowed(agent, LOCAL_HOST_ID) {
                    let msg = format!(
                        "spawning {agent} on local host for pipeline stage {stage} is disabled by [agents.{agent}].allowed_hosts"
                    );
                    self.update_pipeline(pid, |p| {
                        p.status = PipelineStatus::Blocked;
                        if let Some(s) = p.stage_mut(stage) {
                            s.status = StageStatus::Blocked;
                        }
                    })?;
                    return Err(ApiError::bad_request(msg));
                }
                let plan = SpawnPlan {
                    purpose: BindPurpose::Stage {
                        pipeline_id: pid.clone(),
                        stage,
                    },
                    agent,
                    model: binding.model.clone(),
                    effort: binding.effort,
                    cwd: cwd.clone(),
                    name: format!("{}-{}", util::short_id(pid.as_str()), stage.as_str()),
                    prompt: pointer,
                    project_root: p.project.root.clone(),
                };
                match self.spawn_session(plan).await {
                    Ok((token, pane)) => {
                        let key = {
                            let st = lock(&self.inner.state);
                            st.binds
                                .get(&token)
                                .and_then(|b| b.session_id.clone())
                                .unwrap_or_else(|| Core::inbox_key_for_bind(&token))
                        };
                        self.push_session_inbox(&key, item);
                        self.update_pipeline(pid, |p| {
                            if let Some(s) = p.stage_mut(stage) {
                                s.status = StageStatus::Running;
                                s.pane = Some(pane.clone());
                                s.started_ms.get_or_insert(id::now_ms());
                            }
                        })?;
                    }
                    Err(e) => {
                        self.update_pipeline(pid, |p| {
                            p.status = PipelineStatus::Blocked;
                            if let Some(s) = p.stage_mut(stage) {
                                s.status = StageStatus::Blocked;
                            }
                        })?;
                        self.notify(Notice {
                            key: format!(
                                "spawnfail-{}-{}",
                                util::short_id(pid.as_str()),
                                stage.as_str()
                            ),
                            kind: NoticeKind::Error,
                            title: format!("❌ 无法为 {stage} 拉起 {agent} 会话"),
                            body_md: e.message.clone(),
                            pipeline_id: Some(pid.clone()),
                            session_id: None,
                            review_id: None,
                            actions: Vec::new(),
                            binding_form: Vec::new(),
                            reply_session: None,
                            target_chat_override: None,
                            interactive_prompt: None,
                        });
                        return Err(e);
                    }
                }
            }
        }
        if stage == StageKind::Triage {
            self.start_triage_timer(pid.clone(), p.options.triage_timebox_secs);
        }
        Ok(())
    }

    fn render_task(&self, p: &PipelineSpec, stage: StageKind, cwd: &str) -> (String, String) {
        let st = lock(&self.inner.state);
        let artifact_of = |kind: StageKind| -> Option<&ArtifactPayload> {
            p.stage(kind)
                .and_then(|s| s.artifacts.last())
                .and_then(|a| st.artifacts.get(a))
                .map(|a| &a.payload)
        };
        let plan = match artifact_of(StageKind::Plan) {
            Some(ArtifactPayload::Plan(d)) => Some(d.clone()),
            _ => None,
        };
        let triage = match artifact_of(StageKind::Triage) {
            Some(ArtifactPayload::Triage(t)) => Some(t.clone()),
            _ => None,
        };
        let handoff = st
            .handoffs
            .values()
            .filter(|h| h.pipeline_id.as_ref() == Some(&p.id) && h.intent == HandoffIntent::Review)
            .max_by_key(|h| h.created_ms)
            .cloned();
        let base = st.worktrees.get(&p.id).map(|w| w.base.clone());
        // Confirmed findings from the latest completed review (fix loop).
        let findings: Option<Vec<AdjudicatedFinding>> = if stage == StageKind::Implement {
            st.reviews
                .values()
                .filter(|r| r.pipeline_id.as_ref() == Some(&p.id) && r.record.complete)
                .max_by_key(|r| r.record.report.header.created_ms)
                .map(|r| {
                    r.record
                        .findings
                        .iter()
                        .filter(|f| f.disposition == Disposition::Delivered)
                        .cloned()
                        .collect()
                })
                .filter(|v: &Vec<AdjudicatedFinding>| !v.is_empty())
        } else {
            None
        };
        drop(st);
        tasks::render_stage_task(&StageCtx {
            pipeline: p,
            stage,
            cwd,
            plan: plan.as_ref(),
            handoff: handoff.as_ref(),
            triage: triage.as_ref(),
            base: base.as_deref(),
            review_findings: findings.as_deref(),
        })
    }

    /// Choose an existing idle session to adopt, or None → spawn.
    fn pick_session(
        &self,
        p: &PipelineSpec,
        stage: StageKind,
        binding: &StageBinding,
        agent: AgentKind,
        cwd: &str,
    ) -> Result<Option<SessionId>, ApiError> {
        let st = lock(&self.inner.state);
        match &binding.session {
            SessionTarget::Spawn => Ok(None),
            SessionTarget::Session(id) => match st.sessions.get(id) {
                Some(s) if s.state != SessionState::Ended => Ok(Some(id.clone())),
                _ => Err(ApiError::not_found(format!(
                    "bound session {id} is not alive"
                ))),
            },
            SessionTarget::Pane(pane) => st
                .session_for_pane(pane)
                .map(|s| Some(s.session_id.clone()))
                .ok_or_else(|| ApiError::not_found(format!("no live session in pane {pane}"))),
            SessionTarget::Auto => {
                let busy: Vec<SessionId> = st
                    .pipelines
                    .values()
                    .filter(|q| {
                        matches!(
                            q.status,
                            PipelineStatus::Running
                                | PipelineStatus::Blocked
                                | PipelineStatus::AwaitingHuman
                        )
                    })
                    .flat_map(|q| {
                        q.stages
                            .iter()
                            .filter(|s| {
                                matches!(
                                    s.status,
                                    StageStatus::Running
                                        | StageStatus::Blocked
                                        | StageStatus::AwaitingHuman
                                )
                            })
                            .filter_map(|s| s.session_id.clone())
                    })
                    .collect();
                let want_model = binding.model.as_ref().map(|m| m.to_lowercase());
                let found = st
                    .sessions
                    .values()
                    .filter(|s| {
                        !s.is_subagent && s.is_local_host() && s.agent == agent && s.pane.is_some()
                    })
                    .filter(|s| matches!(s.state, SessionState::Idle))
                    .filter(|s| !busy.contains(&s.session_id))
                    .filter(|s| {
                        if is_write_stage(stage) && cwd != p.project.root {
                            s.cwd
                                .as_deref()
                                .is_some_and(|c| util::path_starts_with(c, cwd))
                        } else {
                            s.git_root.as_deref() == Some(p.project.root.as_str())
                                || s.cwd
                                    .as_deref()
                                    .is_some_and(|c| util::path_starts_with(c, &p.project.root))
                        }
                    })
                    .filter(|s| match (&want_model, &s.model) {
                        (None, _) => true,
                        (Some(w), Some(m)) => m.to_lowercase().contains(w.as_str()),
                        (Some(_), None) => false,
                    })
                    .max_by_key(|s| s.last_event_ms)
                    .map(|s| s.session_id.clone());
                Ok(found)
            }
        }
    }

    fn start_triage_timer(&self, pid: PipelineId, secs: u64) {
        if secs == 0 {
            return;
        }
        let core = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(secs)).await;
            let session = {
                let st = lock(&core.inner.state);
                st.pipelines
                    .get(&pid)
                    .and_then(|p| p.stage(StageKind::Triage))
                    .filter(|s| s.status == StageStatus::Running)
                    .and_then(|s| s.session_id.clone())
            };
            if let Some(sid) = session {
                let line = "starfane: 快筛软时限已到，请立即调用 submit_triage 提交当前最佳假设（可以不确定，但要有证据）";
                let r = core
                    .deliver_line(&sid, line, &[DeliveryLevel::L2Inject])
                    .await;
                log::info!("triage timebox poke {sid}: {:?}", r.status);
            }
        });
    }

    /// Called when a spawned session's first hook arrives.
    pub(crate) async fn on_spawn_bound(&self, purpose: BindPurpose, session_id: &SessionId) {
        match purpose {
            BindPurpose::Stage { pipeline_id, stage } => {
                let r = self.update_pipeline(&pipeline_id, |p| {
                    if let Some(s) = p.stage_mut(stage) {
                        s.session_id = Some(session_id.clone());
                    }
                });
                if let Err(e) = r {
                    log::warn!("bind {session_id} to {pipeline_id}/{stage}: {}", e.message);
                }
            }
            BindPurpose::Falsifier { review_id } => {
                if let Some(r) = lock(&self.inner.state).reviews.get_mut(&review_id) {
                    r.falsifier_session = Some(session_id.clone());
                }
                self.mark_dirty();
            }
        }
    }

    /// Stage session became blocked / resumed.
    pub(crate) async fn on_stage_session_event(
        &self,
        stage: &StageRef,
        _session: &SessionRecord,
        kind: EventKind,
    ) {
        let r = self.update_pipeline(&stage.pipeline_id, |p| {
            let Some(s) = p.stage_mut(stage.stage) else {
                return;
            };
            match kind {
                EventKind::NeedsPermission | EventKind::NeedsInput | EventKind::Error
                    if s.status == StageStatus::Running =>
                {
                    s.status = StageStatus::Blocked;
                    p.status = PipelineStatus::Blocked;
                }
                EventKind::Working
                | EventKind::ToolStart
                | EventKind::ToolEnd
                | EventKind::TurnComplete
                | EventKind::SubagentEnd
                    if s.status == StageStatus::Blocked =>
                {
                    s.status = StageStatus::Running;
                    if !p.stages.iter().any(|x| x.status == StageStatus::Blocked) {
                        p.status = PipelineStatus::Running;
                    }
                }
                _ => {}
            }
        });
        if let Err(e) = r {
            log::debug!("stage event for missing pipeline: {}", e.message);
        }
    }

    /// Mark `stage` Done and start the next pending stage (or finish).
    pub(crate) async fn advance(&self, pid: &PipelineId, done: StageKind) -> Result<(), ApiError> {
        let next = self.update_pipeline(pid, |p| {
            if let Some(s) = p.stage_mut(done) {
                s.status = StageStatus::Done;
                s.ended_ms = Some(id::now_ms());
            }
            let next = p
                .stages
                .iter()
                .find(|s| s.status == StageStatus::Pending)
                .map(|s| s.id);
            match next {
                Some(_) => p.status = PipelineStatus::Running,
                None => p.status = PipelineStatus::Done,
            }
            next
        })?;
        self.release_stage_sessions_if_done(pid);
        match next {
            Some(stage) => self.start_stage(pid, stage).await,
            None => Ok(()),
        }
    }

    fn release_stage_sessions_if_done(&self, pid: &PipelineId) {
        let mut st = lock(&self.inner.state);
        let done = st.pipelines.get(pid).is_some_and(|p| {
            matches!(
                p.status,
                PipelineStatus::Done | PipelineStatus::Cancelled | PipelineStatus::Failed
            )
        });
        if !done {
            return;
        }
        for s in st.sessions.values_mut() {
            if s.stage.as_ref().is_some_and(|r| &r.pipeline_id == pid) {
                s.stage = None;
            }
        }
        drop(st);
        self.mark_dirty();
    }

    pub(crate) async fn pipeline_action(
        &self,
        pid: &PipelineId,
        action: PipelineAction,
    ) -> Result<serde_json::Value, ApiError> {
        let p = lock(&self.inner.state)
            .pipelines
            .get(pid)
            .cloned()
            .ok_or_else(|| ApiError::not_found(format!("pipeline {pid}")))?;
        let conflict = |m: String| ApiError::new(ErrorCode::Conflict, m);
        match action {
            PipelineAction::ApprovePlan => {
                let plan = p
                    .stage(StageKind::Plan)
                    .ok_or_else(|| conflict("no plan stage".into()))?;
                if plan.status != StageStatus::AwaitingHuman {
                    return Err(conflict(format!("plan stage is {:?}", plan.status)));
                }
                self.advance(pid, StageKind::Plan).await?;
            }
            PipelineAction::RequestChanges { note } => {
                let note = note.trim().to_string();
                if note.is_empty() {
                    return Err(ApiError::bad_request("note is empty"));
                }
                let plan = p
                    .stage(StageKind::Plan)
                    .ok_or_else(|| conflict("no plan stage".into()))?;
                if plan.status != StageStatus::AwaitingHuman {
                    return Err(conflict(format!("plan stage is {:?}", plan.status)));
                }
                let sid = plan
                    .session_id
                    .clone()
                    .ok_or_else(|| conflict("plan stage has no session".into()))?;
                self.update_pipeline(pid, |p| {
                    p.status = PipelineStatus::Running;
                    if let Some(s) = p.stage_mut(StageKind::Plan) {
                        s.status = StageStatus::Running;
                        s.round += 1;
                    }
                })?;
                self.dispatch(
                    DispatchTarget::Session { id: sid },
                    format!(
                        "计划需要修改：{note}。请修正后重新调用 report_milestone(kind=plan) 提交。"
                    ),
                    vec![],
                    vec![],
                    false,
                )
                .await?;
            }
            PipelineAction::Cancel => {
                self.update_pipeline(pid, |p| {
                    p.status = PipelineStatus::Cancelled;
                    for s in p.stages.iter_mut() {
                        if s.status != StageStatus::Done {
                            s.status = StageStatus::Skipped;
                        }
                    }
                })?;
                self.release_stage_sessions_if_done(pid);
            }
            PipelineAction::ContinueDeep => {
                let deep = p
                    .stage(StageKind::Deep)
                    .ok_or_else(|| conflict("not a debug pipeline".into()))?;
                if !matches!(
                    deep.status,
                    StageStatus::Pending | StageStatus::AwaitingHuman
                ) {
                    return Err(conflict(format!("deep stage is {:?}", deep.status)));
                }
                self.update_pipeline(pid, |p| {
                    p.status = PipelineStatus::Running;
                    if let Some(s) = p.stage_mut(StageKind::Deep) {
                        s.status = StageStatus::Pending;
                    }
                })?;
                self.start_stage(pid, StageKind::Deep).await?;
            }
            PipelineAction::StopDeep => {
                p.stage(StageKind::Deep)
                    .ok_or_else(|| conflict("not a debug pipeline".into()))?;
                self.update_pipeline(pid, |p| {
                    if let Some(s) = p.stage_mut(StageKind::Deep) {
                        if s.status != StageStatus::Done {
                            s.status = StageStatus::Skipped;
                        }
                    }
                    p.status = PipelineStatus::Done;
                })?;
                self.release_stage_sessions_if_done(pid);
            }
            PipelineAction::AdoptMitigation => {
                self.audit(
                    "pipeline",
                    serde_json::json!({"pipeline": pid, "action": "adopt_mitigation"}),
                );
                if let Some(sid) = p
                    .stage(StageKind::Triage)
                    .and_then(|s| s.session_id.clone())
                {
                    let r = self
                        .dispatch(
                            DispatchTarget::Session { id: sid },
                            "用户决定采用快筛给出的止血方案，请执行并在完成后用 report_milestone(kind=progress) 汇报。".into(),
                            vec![],
                            vec![],
                            false,
                        )
                        .await;
                    if let Err(e) = r {
                        log::warn!("adopt mitigation dispatch: {}", e.message);
                    }
                }
            }
            PipelineAction::RetryStage { stage } => {
                p.stage(stage)
                    .ok_or_else(|| ApiError::bad_request(format!("no stage {stage}")))?;
                self.update_pipeline(pid, |p| {
                    p.status = PipelineStatus::Running;
                    if let Some(s) = p.stage_mut(stage) {
                        s.status = StageStatus::Pending;
                        s.session_id = None;
                        s.pane = None;
                    }
                })?;
                self.start_stage(pid, stage).await?;
            }
            PipelineAction::SkipStage { stage } => {
                p.stage(stage)
                    .ok_or_else(|| ApiError::bad_request(format!("no stage {stage}")))?;
                let was_current = p.current_stage().map(|s| s.id) == Some(stage);
                self.update_pipeline(pid, |p| {
                    if let Some(s) = p.stage_mut(stage) {
                        s.status = StageStatus::Skipped;
                    }
                })?;
                if was_current {
                    let next = lock(&self.inner.state).pipelines.get(pid).and_then(|p| {
                        p.stages
                            .iter()
                            .find(|s| s.status == StageStatus::Pending)
                            .map(|s| s.id)
                    });
                    match next {
                        Some(n) => self.start_stage(pid, n).await?,
                        None => {
                            self.update_pipeline(pid, |p| p.status = PipelineStatus::Done)?;
                            self.release_stage_sessions_if_done(pid);
                        }
                    }
                }
            }
        }
        self.pipeline_json(pid)
    }

    // ------------------------------------------------------------------
    // Handoffs
    // ------------------------------------------------------------------

    pub(crate) async fn create_handoff(
        &self,
        draft: HandoffDraft,
    ) -> Result<serde_json::Value, ApiError> {
        self.reject_superseded_ended_caller(&draft.from_session)?;
        let from = lock(&self.inner.state)
            .sessions
            .get(&draft.from_session)
            .cloned()
            .ok_or_else(|| {
                ApiError::not_found(format!("unknown session {}", draft.from_session))
            })?;
        let include_diff = draft.include_diff.unwrap_or(false);
        let (repo, diff) = self
            .collect_handoff_repo_and_diff(&from, include_diff)
            .await?;
        let pipeline_stage = from.stage.clone();
        let now_ms = id::now_ms();
        let mut packet = HandoffPacket {
            v: PROTO_VERSION,
            id: HandoffId(id::new_id(id::prefix::HANDOFF)),
            pipeline_id: pipeline_stage.as_ref().map(|s| s.pipeline_id.clone()),
            from: AuthorRef {
                agent: from.agent,
                session_id: from.session_id.clone(),
                model: from.model.clone(),
            },
            to: draft.to.clone(),
            intent: draft.intent,
            mode: draft.mode,
            repo,
            summary: draft.summary.clone(),
            body_md: draft.body_md.clone(),
            self_test: draft.self_test.clone(),
            todo: draft.todo.clone(),
            refs: draft.refs.clone(),
            diff,
            status: HandoffStatus::Pending,
            created_ms: now_ms,
            updated_ms: Some(now_ms),
        };
        if let (Some(r), Some(stage)) = (packet.repo.as_mut(), pipeline_stage.as_ref()) {
            r.base = self.worktree_base(&stage.pipeline_id);
        }
        let g1 = starfane_evidence::validate_g1_handoff(&packet);
        if !g1.ok() {
            return Err(ApiError::bad_request(format!(
                "handoff rejected by G1: {}",
                g1.report
                    .iter()
                    .map(|i| format!("{}: {}", i.path, i.reason))
                    .collect::<Vec<_>>()
                    .join("; ")
            )));
        }

        // Pipeline flow: Builder → Reviewer.
        let builder_stage = pipeline_stage
            .clone()
            .filter(|s| s.stage == StageKind::Implement && draft.intent == HandoffIntent::Review);
        if let Some(stage) = builder_stage {
            packet.status = HandoffStatus::Delivered;
            packet.updated_ms = Some(id::now_ms());
            self.store_handoff(&packet, &from);
            self.update_pipeline(&stage.pipeline_id, |p| {
                if let Some(s) = p.stage_mut(StageKind::TestReview) {
                    s.status = StageStatus::Pending;
                }
            })?;
            // The handoff itself succeeded; a failure to start the reviewer is
            // surfaced on the pipeline (Blocked + notice), not as a handoff error.
            if let Err(e) = self.advance(&stage.pipeline_id, StageKind::Implement).await {
                log::warn!(
                    "start review stage for {}: {}",
                    stage.pipeline_id,
                    e.message
                );
            }
            return to_json(CreateHandoffResult {
                handoff_id: packet.id.clone(),
                delivery: DeliveryReport {
                    level: DeliveryLevel::L0Inbox,
                    status: DeliveryStatus::Queued,
                    gate: None,
                    pane: None,
                    ack: None,
                },
            });
        }

        // Ad-hoc handoff (local, Tier 1 Peer deposit, or Tier 2 SSH/Bridge bounded inline).
        let target = self.resolve_handoff_target(&packet.to, &from)?;
        packet.to.session_id = Some(target.clone());
        let target_session = lock(&self.inner.state)
            .sessions
            .get(&target)
            .cloned()
            .ok_or_else(|| ApiError::not_found(format!("session {target}")))?;
        self.ensure_handoff_target_isolation(&from, &target_session, &draft)?;
        self.store_handoff(&packet, &from);

        let inbox_item = InboxItem {
            id: packet.id.0.clone(),
            kind: InboxKind::Handoff,
            from: Some(packet.from.clone()),
            created_ms: packet.created_ms,
            title: util::sanitize_line(&packet.summary, 80),
            body_md: render_handoff(&packet),
            stage: None,
            artifact: None,
            handoff_id: Some(packet.id.clone()),
            review_id: None,
        };
        let wake_line = super::delivery::format_wake_pointer(
            &packet.summary,
            &format!(
                "来自 {} 的交接（{}），请调用 read_inbox 获取",
                from.agent, packet.id
            ),
        );

        if target_session.is_local_host() {
            self.push_session_inbox(&target, inbox_item);
            let report = self
                .deliver_line(
                    &target,
                    &wake_line,
                    &[DeliveryLevel::L1CodexQueue, DeliveryLevel::L2Inject],
                )
                .await;
            if report.status == DeliveryStatus::Delivered {
                self.mark_handoff_delivered(&packet.id);
            }
            return to_json(CreateHandoffResult {
                handoff_id: packet.id,
                delivery: report,
            });
        }

        let target_host = HostId::new(target_session.effective_host_id());
        let provider = self
            .remote_node(&target_host)
            .ok_or_else(|| ApiError::not_found(format!("unknown remote host {target_host}")))?;

        if provider.kind() == HostKind::Peer {
            let unqualified_target = SessionId::new(super::strip_host_colon_prefix(
                target.as_str(),
                target_host.as_str(),
            ));
            let req = PeerHandoffDeliverRequest {
                target_session_id: unqualified_target,
                packet: packet.clone(),
                inbox_item: inbox_item.clone(),
                wake_line: Some(wake_line),
            };
            match provider.deliver_handoff(&req).await {
                Ok(resp) => {
                    if resp.delivery.status == DeliveryStatus::Delivered {
                        self.mark_handoff_delivered(&packet.id);
                    }
                    return to_json(CreateHandoffResult {
                        handoff_id: resp.handoff_id,
                        delivery: resp.delivery,
                    });
                }
                Err(e) if is_peer_handoff_route_unsupported(&e) => {
                    log::info!(
                        "peer {target_host} does not support /api/peer/handoffs/deliver ({}); falling back to Tier 2 inline delivery",
                        e.message
                    );
                }
                Err(e) => return Err(e),
            }
        }

        let report = self
            .deliver_handoff_tier2_inline(
                &target_session,
                &target_host,
                provider.as_ref(),
                &packet,
                inbox_item,
            )
            .await;
        if report.status == DeliveryStatus::Delivered {
            self.mark_handoff_delivered(&packet.id);
        }
        to_json(CreateHandoffResult {
            handoff_id: packet.id,
            delivery: report,
        })
    }

    async fn collect_handoff_repo_and_diff(
        &self,
        from: &SessionRecord,
        include_diff: bool,
    ) -> Result<(Option<RepoState>, Option<HandoffDiffAttachment>), ApiError> {
        if from.is_local_host() {
            let cwd = from.cwd.clone().or_else(|| from.git_root.clone());
            let repo = match cwd {
                Some(dir) => tokio::task::spawn_blocking(move || {
                    let d = PathBuf::from(&dir);
                    util::git_root(&d).map(|root| RepoState {
                        root,
                        branch: util::git_branch(&d),
                        base: None,
                        head: util::git_head(&d),
                        dirty: util::git_dirty(&d),
                    })
                })
                .await
                .map_err(|e| ApiError::internal(e.to_string()))?,
                None => None,
            };
            let diff = if include_diff && repo.is_some() {
                match self
                    .session_git_diff(&from.session_id, super::git_diff::GitDiffQuery::default())
                    .await
                {
                    Ok(resp) if resp.is_git_repo => build_handoff_diff_attachment(&resp),
                    Ok(_) => None,
                    Err(e) => {
                        log::warn!(
                            "include_diff for local handoff from {} failed: {}",
                            from.session_id,
                            e.message
                        );
                        None
                    }
                }
            } else {
                None
            };
            return Ok((repo, diff));
        }

        let mut query = super::git_diff::GitDiffQuery::default();
        if !include_diff {
            query.context = 0;
        }
        match self.session_git_diff(&from.session_id, query).await {
            Ok(resp) if resp.is_git_repo => {
                let root = resp
                    .repo_root
                    .clone()
                    .or_else(|| from.git_root.clone())
                    .or_else(|| from.cwd.clone())
                    .unwrap_or_default();
                let dirty: Vec<String> = resp
                    .files
                    .iter()
                    .map(|f| f.path.clone())
                    .take(200)
                    .collect();
                let repo = (!root.is_empty()).then_some(RepoState {
                    root,
                    branch: resp.branch.clone(),
                    base: None,
                    head: None,
                    dirty,
                });
                let diff = if include_diff {
                    build_handoff_diff_attachment(&resp)
                } else {
                    None
                };
                Ok((repo, diff))
            }
            Ok(_) => Ok((None, None)),
            Err(e) => {
                log::warn!(
                    "remote git inspection for handoff from {} failed: {}",
                    from.session_id,
                    e.message
                );
                let fallback_repo = from.git_root.as_ref().map(|root| RepoState {
                    root: root.clone(),
                    branch: None,
                    base: None,
                    head: None,
                    dirty: Vec::new(),
                });
                Ok((fallback_repo, None))
            }
        }
    }

    async fn deliver_handoff_tier2_inline(
        &self,
        target_session: &SessionRecord,
        target_host: &HostId,
        provider: &dyn crate::nodes::NodeProvider,
        packet: &HandoffPacket,
        inbox_item: InboxItem,
    ) -> DeliveryReport {
        let Some(pane) = target_session.pane.clone() else {
            return DeliveryReport {
                level: DeliveryLevel::L0Inbox,
                status: DeliveryStatus::Failed,
                gate: None,
                pane: None,
                ack: Some("remote_no_pane".into()),
            };
        };
        if target_session.state == SessionState::Ended {
            return DeliveryReport {
                level: DeliveryLevel::L0Inbox,
                status: DeliveryStatus::Failed,
                gate: None,
                pane: Some(pane),
                ack: Some(format!("remote:{target_host}:ended")),
            };
        }
        let (_, local_pane_str) = starfane_tmux::split_host_prefix(pane.as_str());
        let local_pane = PaneId::new(local_pane_str);
        let user_watching = if target_session.state == SessionState::Idle {
            provider
                .is_pane_user_watching(&local_pane, self.inner.cfg.gate.user_inactive_secs)
                .await
        } else {
            false
        };
        if target_session.state != SessionState::Idle || user_watching {
            self.push_session_inbox(&target_session.session_id, inbox_item);
            let reason = if target_session.state == SessionState::Suspended {
                format!("remote:{target_host}:not_awake")
            } else if user_watching {
                format!("remote:{target_host}:user_watching")
            } else {
                format!("remote:{target_host}:state_{:?}", target_session.state)
            };
            return DeliveryReport {
                level: DeliveryLevel::L0Inbox,
                status: DeliveryStatus::Queued,
                gate: None,
                pane: Some(pane),
                ack: Some(reason),
            };
        }
        let report = self
            .deliver_handoff_tier2_inline_now(target_session, target_host, provider, packet)
            .await;
        if report.status == DeliveryStatus::Queued {
            self.push_session_inbox(&target_session.session_id, inbox_item);
        } else if report.status == DeliveryStatus::Delivered {
            lock(&self.inner.idle_poke).reset(&target_session.session_id);
        }
        report
    }

    pub(crate) async fn deliver_handoff_tier2_inline_now(
        &self,
        target_session: &SessionRecord,
        target_host: &HostId,
        provider: &dyn crate::nodes::NodeProvider,
        packet: &HandoffPacket,
    ) -> DeliveryReport {
        let Some(pane) = target_session.pane.clone() else {
            return DeliveryReport {
                level: DeliveryLevel::L0Inbox,
                status: DeliveryStatus::Failed,
                gate: None,
                pane: None,
                ack: Some("remote_no_pane".into()),
            };
        };
        if target_session.state != SessionState::Idle {
            return DeliveryReport {
                level: DeliveryLevel::L0Inbox,
                status: DeliveryStatus::Queued,
                gate: None,
                pane: Some(pane),
                ack: Some(format!("remote:{target_host}:not_idle")),
            };
        }
        let core_key = Arc::as_ptr(&self.inner) as usize;
        let pane_lock = super::delivery::acquire_pane_inject_lock(core_key, &pane);
        let _pane_guard = pane_lock.lock().await;
        let (_, local_pane_str) = starfane_tmux::split_host_prefix(pane.as_str());
        let local_pane = PaneId::new(local_pane_str);
        let remote_sid = SessionId::new(super::strip_host_colon_prefix(
            target_session.session_id.as_str(),
            target_host.as_str(),
        ));
        let settle_ms = self.gate_config().paste_settle_ms;
        let inline_block = render_handoff_inline(packet);

        let payload = if inline_block.chars().count() <= 4000 {
            inline_block
        } else {
            let file_id = id::new_id("H");
            let file_name = format!("handoff-{file_id}.md");
            let local_path = self.inner.state_dir.join("inputs").join(&file_name);
            let path_for_write = local_path.clone();
            let bytes_for_write = inline_block.as_bytes().to_vec();
            let write_res = tokio::task::spawn_blocking(move || {
                crate::store::write_private(&path_for_write, &bytes_for_write)
            })
            .await
            .map_err(|e| std::io::Error::other(e.to_string()))
            .and_then(|r| r);
            let staged_path = match write_res {
                Ok(()) => provider
                    .stage_input_files(&[(file_name, local_path.clone())])
                    .await
                    .ok()
                    .and_then(|map| map.get(&local_path).cloned()),
                Err(e) => {
                    log::warn!("write tier2 handoff paste {}: {e}", local_path.display());
                    None
                }
            };
            if let Some(remote_path) = staged_path {
                format!(
                    "starfane handoff {} ({} -> {}): {} — 完整交接已写入 {}，请直接读取该文件处理",
                    packet.id,
                    packet.from.agent,
                    target_session.session_id,
                    util::sanitize_line(&packet.summary, 80),
                    remote_path
                )
            } else {
                truncate_chars_with_suffix(&inline_block, 4000, "\n... [truncated]")
            }
        };

        match provider
            .dispatch_interactive(Some(&remote_sid), &local_pane, &payload, settle_ms)
            .await
        {
            Ok(mut rep) => {
                if rep.pane.is_none() {
                    rep.pane = Some(pane);
                }
                if rep.ack.is_none() {
                    rep.ack = Some(format!("remote:{target_host}"));
                }
                rep
            }
            Err(e) => {
                log::warn!(
                    "tier2 remote handoff deliver to {target_host}/{local_pane} failed: {}",
                    e.message
                );
                DeliveryReport {
                    level: DeliveryLevel::L0Inbox,
                    status: DeliveryStatus::Queued,
                    gate: None,
                    pane: Some(pane),
                    ack: Some(format!("remote_err:{}", e.message)),
                }
            }
        }
    }

    pub(crate) fn mark_handoff_delivered(&self, handoff_id: &HandoffId) {
        let updated = {
            let mut st = lock(&self.inner.state);
            if let Some(h) = st.handoffs.get_mut(handoff_id) {
                if h.status == HandoffStatus::Pending {
                    h.status = HandoffStatus::Delivered;
                    h.updated_ms = Some(id::now_ms());
                    Some(h.clone())
                } else {
                    None
                }
            } else {
                None
            }
        };
        if let Some(pkt) = updated {
            self.persist_handoff_to_disk(&pkt, None);
            self.mark_dirty();
        }
    }

    /// Receive a Hub->Peer handoff deposit (`POST /api/peer/handoffs/deliver`), atomically
    /// storing the `HandoffPacket` + `InboxItem` for the local `target_session_id` and
    /// waking it via local `deliver_line`.
    pub(crate) async fn deliver_peer_handoff(
        &self,
        req: PeerHandoffDeliverRequest,
    ) -> Result<PeerHandoffDeliverResponse, ApiError> {
        let target_session = {
            let st = lock(&self.inner.state);
            st.sessions
                .get(&req.target_session_id)
                .cloned()
                .ok_or_else(|| {
                    ApiError::not_found(format!("unknown session {}", req.target_session_id))
                })?
        };
        if !target_session.is_local_host() {
            return Err(ApiError::bad_request(format!(
                "target session {} is not local to this peer",
                req.target_session_id
            )));
        }

        let mut packet = req.packet;
        packet.to.session_id = Some(req.target_session_id.clone());
        if packet.updated_ms.is_none() {
            packet.updated_ms = Some(id::now_ms());
        }
        let g1 = starfane_evidence::validate_g1_handoff(&packet);
        if !g1.ok() {
            return Err(ApiError::bad_request(format!(
                "handoff rejected by G1: {}",
                g1.report
                    .iter()
                    .map(|i| format!("{}: {}", i.path, i.reason))
                    .collect::<Vec<_>>()
                    .join("; ")
            )));
        }

        let mut inbox_item = req.inbox_item;
        inbox_item.handoff_id = Some(packet.id.clone());

        let (already_queued, existing_target) = {
            let mut st = lock(&self.inner.state);
            st.handoffs
                .entry(packet.id.clone())
                .or_insert_with(|| packet.clone());
            let already = st
                .inbox
                .get(&req.target_session_id)
                .is_some_and(|entries| entries.iter().any(|e| e.item.id == inbox_item.id));
            let sess = st.sessions.get(&req.target_session_id).cloned();
            (already, sess)
        };
        if !already_queued {
            self.push_session_inbox(&req.target_session_id, inbox_item);
        } else {
            self.mark_dirty();
            if let Some(s) = existing_target {
                self.publish_session(s);
            }
        }

        let wake_line = req
            .wake_line
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                super::delivery::format_wake_pointer(
                    &packet.summary,
                    &format!(
                        "来自 {} 的交接（{}），请调用 read_inbox 获取",
                        packet.from.agent, packet.id
                    ),
                )
            });
        let report = self
            .deliver_line(
                &req.target_session_id,
                &wake_line,
                &[DeliveryLevel::L1CodexQueue, DeliveryLevel::L2Inject],
            )
            .await;

        if report.status == DeliveryStatus::Delivered {
            self.mark_handoff_delivered(&packet.id);
        }

        Ok(PeerHandoffDeliverResponse {
            handoff_id: packet.id,
            delivery: report,
        })
    }

    /// Snapshot active (and recently completed) handoff statuses for `StateSnapshot.handoff_statuses`.
    #[allow(dead_code)]
    pub(crate) fn collect_handoff_statuses(&self) -> BTreeMap<HandoffId, HandoffStatusEntry> {
        let st = lock(&self.inner.state);
        Self::collect_handoff_statuses_from_state(&st)
    }

    pub(crate) fn collect_handoff_statuses_from_state(
        st: &super::state::State,
    ) -> BTreeMap<HandoffId, HandoffStatusEntry> {
        let now = id::now_ms();
        st.handoffs
            .values()
            .filter(|h| {
                h.status != HandoffStatus::Done
                    || now.saturating_sub(h.updated_ms.unwrap_or(h.created_ms))
                        <= HANDOFF_STATUS_DONE_TTL_MS
            })
            .map(|h| {
                (
                    h.id.clone(),
                    HandoffStatusEntry {
                        status: h.status,
                        updated_ms: h.updated_ms.unwrap_or(h.created_ms),
                    },
                )
            })
            .collect()
    }

    /// Reconcile `handoff_statuses` received from Peer `host_id` monotonically onto Hub state.
    pub(crate) fn reconcile_peer_handoff_statuses(
        &self,
        host_id: &HostId,
        statuses: &BTreeMap<HandoffId, HandoffStatusEntry>,
    ) -> usize {
        if statuses.is_empty() || host_id.as_str() == LOCAL_HOST_ID {
            return 0;
        }
        let host_prefix = format!("{}:", host_id.as_str());
        let mut updated = 0usize;
        let mut st = lock(&self.inner.state);
        let super::state::State {
            handoffs, sessions, ..
        } = &mut *st;
        for (hid, entry) in statuses {
            let Some(h) = handoffs.get_mut(hid) else {
                continue;
            };
            let target_belongs_to_peer = h.to.session_id.as_ref().is_some_and(|sid| {
                sessions.get(sid).map_or_else(
                    || sid.as_str().starts_with(&host_prefix),
                    |s| s.effective_host_id() == host_id.as_str(),
                )
            });
            if !target_belongs_to_peer {
                continue;
            }
            if handoff_status_rank(entry.status) > handoff_status_rank(h.status) {
                h.status = entry.status;
                let prev_ts = h.updated_ms.unwrap_or(h.created_ms);
                h.updated_ms = Some(entry.updated_ms.max(prev_ts));
                updated += 1;
            }
        }
        drop(st);
        if updated > 0 {
            self.mark_dirty();
        }
        updated
    }

    fn ensure_handoff_target_isolation(
        &self,
        from: &SessionRecord,
        target: &SessionRecord,
        draft: &HandoffDraft,
    ) -> Result<(), ApiError> {
        if draft.to.stage.is_some() || from.session_id == target.session_id {
            return Ok(());
        }
        if let (Some(fs), Some(ts)) = (&from.stage, &target.stage) {
            if fs.pipeline_id == ts.pipeline_id {
                return Ok(());
            }
        }

        let target_label = target
            .tmux_target
            .as_deref()
            .or_else(|| target.pane.as_ref().map(|p| p.as_str()))
            .unwrap_or(target.session_id.as_str());

        let (
            has_prior_thread,
            target_used_by_other_handoff,
            target_is_auto_spawned,
            project_matches,
        ) = {
            let st = lock(&self.inner.state);
            let prior = st.handoffs.values().any(|h| {
                (h.from.session_id == target.session_id
                    && h.to.session_id.as_ref() == Some(&from.session_id))
                    || (h.from.session_id == from.session_id
                        && h.to.session_id.as_ref() == Some(&target.session_id))
            });
            let used_elsewhere = !prior
                && st.handoffs.values().any(|h| {
                    h.from.session_id == target.session_id
                        || h.to.session_id.as_ref() == Some(&target.session_id)
                });
            let is_auto = st.is_session_auto_spawned(target);
            let proj_ok = match (
                session_primary_workspace_norm(from),
                session_primary_workspace_norm(target),
            ) {
                (Some(from_ws), Some(target_ws))
                    if !is_neutral_scratch_workspace(&from_ws)
                        && !is_neutral_scratch_workspace(&target_ws) =>
                {
                    let fwd = ProjectSessionMatcher::for_session(&st, from, &from_ws)
                        .matches_session(target);
                    let rev = !fwd
                        && ProjectSessionMatcher::for_session(&st, target, &target_ws)
                            .matches_session(from);
                    if fwd || rev {
                        Ok(())
                    } else {
                        Err((from_ws, target_ws))
                    }
                }
                _ => Ok(()),
            };
            (prior, used_elsewhere, is_auto, proj_ok)
        };

        if has_prior_thread {
            return Ok(());
        }

        // Guard 1: Reviews/checks (`intent == Review`) must run in a brand-new `starfane-sessions`
        // session — NEVER hijacking a human-owned session outside `starfane-sessions` or reusing a
        // dirty reviewer session from a previous handoff, unless explicitly authorized by the user.
        if draft.intent == HandoffIntent::Review
            && (!target_is_auto_spawned || target_used_by_other_handoff)
            && draft.allow_human_session != Some(true)
        {
            let ws_hint = session_primary_workspace_norm(from).unwrap_or_default();
            let reason_kind = if !target_is_auto_spawned {
                "an existing human-owned session outside `starfane-sessions`"
            } else {
                "a non-fresh `starfane-sessions` worker already used by an earlier handoff"
            };
            return Err(ApiError::new(
                ErrorCode::Conflict,
                format!(
                    "review handoff blocked: target session {} ({}) is {}. Reviews/checks MUST run in a brand-new zero-context `starfane-sessions` session — call spawn_session(agent={:?}, project_root={:?}, reuse_idle=false) first and hand off to that new session (if the new session needs login/trust approval, report it to the user instead of hijacking another session). Set allow_human_session=true ONLY when the user explicitly named that exact window/pane.",
                    target.session_id,
                    target_label,
                    reason_kind,
                    target.agent.as_str(),
                    ws_hint,
                ),
            ));
        }

        // Guard 2: Cross-project handoffs are blocked across ALL intents unless explicitly opted in.
        if draft.allow_cross_project != Some(true) {
            if let Err((from_ws, target_ws)) = project_matches {
                return Err(ApiError::new(
                    ErrorCode::Conflict,
                    format!(
                        "cross-project handoff blocked: target session {} ({}) belongs to unrelated workspace {:?} (caller workspace: {:?}). Call spawn_session(project_root={:?}, reuse_idle=false) to launch a dedicated session in `starfane-sessions` instead of hijacking another project's session, or set allow_cross_project=true ONLY when the user explicitly asked to contact that other repository's session.",
                        target.session_id, target_label, target_ws, from_ws, from_ws
                    ),
                ));
            }
        }

        Ok(())
    }

    fn resolve_handoff_target(
        &self,
        to: &HandoffTarget,
        from: &SessionRecord,
    ) -> Result<SessionId, ApiError> {
        let st = lock(&self.inner.state);
        if let Some(sid) = &to.session_id {
            return st
                .sessions
                .contains_key(sid)
                .then(|| sid.clone())
                .ok_or_else(|| ApiError::not_found(format!("session {sid}")));
        }
        if let Some(p) = &to.pane {
            return st
                .session_for_pane(p)
                .map(|s| s.session_id.clone())
                .ok_or_else(|| ApiError::not_found(format!("no live session in pane {p}")));
        }
        if let Some(stage) = &to.stage {
            return st
                .pipelines
                .get(&stage.pipeline_id)
                .and_then(|p| p.stage(stage.stage))
                .and_then(|s| s.session_id.clone())
                .ok_or_else(|| {
                    ApiError::new(
                        ErrorCode::Conflict,
                        format!("stage {} has no session", stage.stage),
                    )
                });
        }
        if let Some(agent) = to.agent {
            let pool: Vec<&SessionRecord> = st
                .sessions
                .values()
                .filter(|s| !s.is_subagent && s.agent == agent && s.state != SessionState::Ended)
                .filter(|s| s.session_id != from.session_id)
                .collect();
            let matches_project: Vec<&SessionRecord> = match from.git_root.as_deref() {
                None => pool,
                Some(from_root) => {
                    let exact: Vec<&SessionRecord> = pool
                        .iter()
                        .copied()
                        .filter(|s| s.git_root.as_deref() == Some(from_root))
                        .collect();
                    let exact_awake: Vec<&SessionRecord> = exact
                        .iter()
                        .copied()
                        .filter(|s| s.state != SessionState::Suspended)
                        .collect();
                    if !exact_awake.is_empty() {
                        exact_awake
                    } else {
                        let matcher = ProjectSessionMatcher::for_session(&st, from, from_root);
                        let fallback: Vec<&SessionRecord> = pool
                            .iter()
                            .copied()
                            .filter(|s| {
                                s.git_root.as_deref() != Some(from_root)
                                    && matcher.matches_session(s)
                            })
                            .collect();
                        let fallback_awake: Vec<&SessionRecord> = fallback
                            .iter()
                            .copied()
                            .filter(|s| s.state != SessionState::Suspended)
                            .collect();
                        if !fallback_awake.is_empty() {
                            fallback_awake
                        } else if !exact.is_empty() {
                            exact
                        } else {
                            fallback
                        }
                    }
                }
            };
            // Prefer awake panes so suspended placeholders in the same repo do not cause
            // spurious ambiguity when targeting `to.agent`.
            let active: Vec<&SessionRecord> = matches_project
                .iter()
                .copied()
                .filter(|s| s.state != SessionState::Suspended)
                .collect();
            let candidates = if active.is_empty() {
                matches_project
            } else {
                active
            };
            return match candidates.len() {
                1 => Ok(candidates[0].session_id.clone()),
                0 => Err(ApiError::not_found(format!(
                    "no live {agent} session in this project"
                ))),
                _ => Err(ApiError::new(
                    ErrorCode::Conflict,
                    format!(
                        "several {agent} sessions: {}; pass to.session_id or to.pane",
                        candidates
                            .iter()
                            .map(|s| format!(
                                "{} ({})",
                                s.session_id,
                                s.pane.as_ref().map(|p| p.as_str()).unwrap_or("?")
                            ))
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                )),
            };
        }
        Err(ApiError::bad_request("handoff target is empty"))
    }

    fn store_handoff(&self, packet: &HandoffPacket, from: &SessionRecord) {
        lock(&self.inner.state)
            .handoffs
            .insert(packet.id.clone(), packet.clone());
        self.mark_dirty();
        if !from.is_local_host() {
            return;
        }
        self.persist_handoff_to_disk(packet, from.git_root.as_deref());
    }

    fn persist_handoff_to_disk(&self, packet: &HandoffPacket, fallback_root: Option<&str>) {
        if let Some(root) = packet
            .repo
            .as_ref()
            .map(|r| r.root.clone())
            .or_else(|| fallback_root.map(str::to_string))
        {
            if Path::new(&root).is_dir() {
                let path = paths::project_dir(Path::new(&root))
                    .join("handoffs")
                    .join(format!("{}.json", packet.id));
                match serde_json::to_vec_pretty(packet) {
                    Ok(bytes) => {
                        if let Err(e) = crate::store::atomic_write(&path, &bytes) {
                            log::warn!("write {}: {e}", path.display());
                        }
                    }
                    Err(e) => log::error!("serialize handoff: {e}"),
                }
            }
        }
    }

    pub(crate) async fn ack_handoff(
        &self,
        sid: &SessionId,
        hid: &HandoffId,
        status: HandoffStatus,
        note: Option<String>,
    ) -> Result<serde_json::Value, ApiError> {
        self.reject_superseded_ended_caller(sid)?;
        if !matches!(status, HandoffStatus::Acked | HandoffStatus::Done) {
            return Err(ApiError::bad_request("status must be acked or done"));
        }
        let (updated, was_done, has_reply_to_sender, sender_alive) = {
            let mut st = lock(&self.inner.state);
            let h = st
                .handoffs
                .get_mut(hid)
                .ok_or_else(|| ApiError::not_found(format!("handoff {hid}")))?;
            if h.to.session_id.as_ref().is_some_and(|t| t != sid) {
                return Err(ApiError::new(
                    ErrorCode::Conflict,
                    "handoff is addressed to another session",
                ));
            }
            let was_done = h.status == HandoffStatus::Done;
            h.status = status;
            h.updated_ms = Some(id::now_ms());
            let cloned = h.clone();
            let from_sid = cloned.from.session_id.clone();
            let created_ms = cloned.created_ms;
            let has_reply = st.handoffs.values().any(|r| {
                r.id != *hid
                    && r.from.session_id == *sid
                    && r.to.session_id.as_ref() == Some(&from_sid)
                    && r.created_ms >= created_ms
            });
            let sender_alive = st
                .sessions
                .get(&from_sid)
                .is_some_and(|s| s.state != SessionState::Ended);
            (cloned, was_done, has_reply, sender_alive)
        };
        self.persist_handoff_to_disk(&updated, None);
        self.mark_dirty();
        self.audit(
            "handoff",
            serde_json::json!({"handoff": hid, "status": status, "note": note}),
        );

        // Auto-callback guard: if the recipient puts a substantive report/result inside
        // `ack_handoff(status="done", note=...)` without having called `create_handoff` back to
        // the sender, forward it as a real callback handoff so the sender is never left hanging.
        if status == HandoffStatus::Done
            && !was_done
            && updated.from.session_id != *sid
            && updated.intent != HandoffIntent::Fyi
            && !has_reply_to_sender
        {
            let trimmed_note = note.as_deref().map(str::trim).unwrap_or("");
            if is_substantive_ack_note(trimmed_note) && sender_alive {
                let first_line = trimmed_note
                    .lines()
                    .map(str::trim)
                    .find(|l| !l.is_empty())
                    .unwrap_or("已完成");
                let summary =
                    util::sanitize_line(&format!("交接 {} 完成回执：{}", hid, first_line), 120);
                let body_md = format!(
                    "（由 `ack_handoff(status=\"done\")` 自动回传，对应原交接 `{}`）\n\n{}",
                    hid, trimmed_note
                );
                let callback_draft = HandoffDraft {
                    from_session: sid.clone(),
                    to: HandoffTarget {
                        session_id: Some(updated.from.session_id.clone()),
                        pane: None,
                        agent: None,
                        stage: None,
                    },
                    intent: updated.intent,
                    mode: AccessMode::ReadOnly,
                    summary,
                    body_md,
                    refs: Vec::new(),
                    todo: Vec::new(),
                    self_test: None,
                    include_diff: Some(false),
                    allow_cross_project: Some(true),
                    allow_human_session: Some(true),
                };
                match self.create_handoff(callback_draft).await {
                    Ok(cb) => {
                        return Ok(serde_json::json!({
                            "sender_notified": true,
                            "callback_handoff_id": cb.get("handoff_id").cloned().unwrap_or(serde_json::Value::Null),
                            "callback_delivery": cb.get("delivery").cloned().unwrap_or(serde_json::Value::Null),
                        }));
                    }
                    Err(e) => {
                        log::warn!(
                            "auto-callback handoff for ack_handoff {hid} -> {} failed: {}",
                            updated.from.session_id,
                            e.message
                        );
                        return Ok(serde_json::json!({
                            "sender_notified": false,
                            "callback_error": e.message,
                        }));
                    }
                }
            }
            return Ok(serde_json::json!({
                "sender_notified": false,
                "hint": format!(
                    "ack_handoff only marked status=done and did not wake sender {}. If the sender is waiting for your report/result, call create_handoff(to={{\"session_id\": \"{}\"}}).",
                    updated.from.session_id,
                    updated.from.session_id,
                ),
            }));
        }

        Ok(serde_json::json!({}))
    }

    // ------------------------------------------------------------------
    // Artifacts (plan / triage / rca / report); reviews → review.rs
    // ------------------------------------------------------------------

    pub(crate) async fn submit_artifact(
        &self,
        sid: &SessionId,
        payload: ArtifactPayload,
    ) -> Result<serde_json::Value, ApiError> {
        self.reject_superseded_ended_caller(sid)?;
        let session = lock(&self.inner.state)
            .sessions
            .get(sid)
            .cloned()
            .ok_or_else(|| ApiError::not_found(format!("unknown session {sid}")))?;
        match payload {
            ArtifactPayload::Review(r) => self.submit_review(&session, r).await,
            other => self.submit_simple_artifact(&session, other).await,
        }
    }

    /// Fill header, persist, return the artifact id.
    pub(crate) async fn store_artifact(
        &self,
        session: &SessionRecord,
        payload: &mut ArtifactPayload,
        project_root: Option<String>,
    ) -> ArtifactId {
        let aid = ArtifactId(id::new_id(id::prefix::ARTIFACT));
        let commit = match session.cwd.clone() {
            Some(c) => tokio::task::spawn_blocking(move || util::git_head(Path::new(&c)))
                .await
                .unwrap_or(None),
            None => None,
        };
        let kind = payload.kind();
        let header = ArtifactHeader {
            v: PROTO_VERSION,
            id: aid.clone(),
            kind,
            pipeline_id: session.stage.as_ref().map(|s| s.pipeline_id.clone()),
            stage: session.stage.as_ref().map(|s| s.stage),
            author: AuthorRef {
                agent: session.agent,
                session_id: session.session_id.clone(),
                model: session.model.clone(),
            },
            created_ms: id::now_ms(),
            commit,
        };
        match payload {
            ArtifactPayload::Plan(d) => d.header = header,
            ArtifactPayload::Review(r) => r.header = header,
            ArtifactPayload::Triage(t) => t.header = header,
            ArtifactPayload::Rca(r) => r.header = header,
            ArtifactPayload::Report(r) => r.header = header,
        }
        lock(&self.inner.state).artifacts.insert(
            aid.clone(),
            StoredArtifact {
                payload: payload.clone(),
                project_root: project_root.clone(),
            },
        );
        self.mark_dirty();
        if let Some(root) = project_root.or_else(|| session.git_root.clone()) {
            let dir = paths::project_dir(Path::new(&root)).join("artifacts").join(
                session
                    .stage
                    .as_ref()
                    .map(|s| s.pipeline_id.0.clone())
                    .unwrap_or_else(|| "adhoc".into()),
            );
            let json = serde_json::to_vec_pretty(payload).unwrap_or_default();
            let md = format!(
                "# {:?} artifact {}\n\n```json\n{}\n```\n",
                kind,
                aid,
                String::from_utf8_lossy(&json)
            );
            for (name, bytes) in [
                (format!("{aid}.json"), json.clone()),
                (format!("{aid}.md"), md.into_bytes()),
            ] {
                if let Err(e) = crate::store::atomic_write(&dir.join(name), &bytes) {
                    log::warn!("write artifact: {e}");
                }
            }
        }
        let pipeline_id = session.stage.as_ref().map(|s| s.pipeline_id.clone());
        let a = aid.clone();
        self.publish(move |seq| DaemonEvent::Artifact {
            seq,
            id: a,
            kind,
            pipeline_id,
        });
        aid
    }

    /// The running stage this session owns, if it matches `expected`.
    pub(crate) fn owned_stage(
        &self,
        session: &SessionRecord,
        expected: &[StageKind],
    ) -> Option<(PipelineSpec, StageKind)> {
        let r = session.stage.as_ref()?;
        if !expected.contains(&r.stage) {
            return None;
        }
        let st = lock(&self.inner.state);
        let p = st.pipelines.get(&r.pipeline_id)?;
        let s = p.stage(r.stage)?;
        matches!(
            s.status,
            StageStatus::Running | StageStatus::Blocked | StageStatus::AwaitingHuman
        )
        .then(|| (p.clone(), r.stage))
    }

    async fn submit_simple_artifact(
        &self,
        session: &SessionRecord,
        mut payload: ArtifactPayload,
    ) -> Result<serde_json::Value, ApiError> {
        let kind = payload.kind();
        let expected: &[StageKind] = match kind {
            ArtifactKind::Plan => &[StageKind::Plan],
            ArtifactKind::Triage => &[StageKind::Triage],
            ArtifactKind::Rca => &[StageKind::Deep],
            ArtifactKind::Report => &[StageKind::Report],
            _ => &[],
        };
        let owned = self.owned_stage(session, expected);
        let project_root = owned
            .as_ref()
            .map(|(p, _)| p.project.root.clone())
            .or_else(|| session.git_root.clone());

        let g1 = match &payload {
            ArtifactPayload::Plan(d) => starfane_evidence::validate_g1_plan(d),
            ArtifactPayload::Triage(t) => starfane_evidence::validate_g1_triage(t),
            ArtifactPayload::Rca(r) => starfane_evidence::validate_g1_rca(r),
            ArtifactPayload::Report(r) => starfane_evidence::validate_g1_report(r),
            ArtifactPayload::Review(r) => starfane_evidence::validate_g1_review(r),
        };
        let mut g2: BTreeMap<String, G2Outcome> = BTreeMap::new();
        if g1.ok() {
            g2 = self
                .g2_for_artifact(&payload, session, owned.as_ref().map(|(p, _)| p))
                .await;
        }
        let evidence_ok = match &payload {
            ArtifactPayload::Triage(_) => g2.values().any(|o| o.accepted()) || g2.is_empty(),
            ArtifactPayload::Rca(_) => g2.values().all(|o| o.accepted()),
            _ => true,
        };
        let accepted = g1.ok() && evidence_ok;
        if !accepted {
            return to_json(SubmitOutcome {
                artifact_id: ArtifactId::default(),
                accepted: false,
                g1,
                g2,
                review_id: None,
                pending_falsifier: Vec::new(),
                next: Some(if evidence_ok {
                    "G1 未通过：按 issues 补全字段后重新提交".into()
                } else {
                    "G2 未通过：证据引用无法在代码/日志中逐字找到，请修正后重新提交".into()
                }),
            });
        }
        let aid = self
            .store_artifact(session, &mut payload, project_root)
            .await;
        let next = match owned {
            Some((p, stage)) => self.on_artifact_accepted(&p, stage, &aid, &payload).await?,
            None => "已保存（该会话当前没有对应的流程阶段）".into(),
        };
        to_json(SubmitOutcome {
            artifact_id: aid,
            accepted: true,
            g1,
            g2,
            review_id: None,
            pending_falsifier: Vec::new(),
            next: Some(next),
        })
    }

    async fn g2_for_artifact(
        &self,
        payload: &ArtifactPayload,
        session: &SessionRecord,
        pipeline: Option<&PipelineSpec>,
    ) -> BTreeMap<String, G2Outcome> {
        let dir = match payload {
            ArtifactPayload::Rca(_) => pipeline
                .and_then(|p| {
                    lock(&self.inner.state)
                        .worktrees
                        .get(&p.id)
                        .map(|w| w.path.clone())
                })
                .or_else(|| pipeline.map(|p| p.project.root.clone())),
            _ => pipeline.map(|p| p.project.root.clone()),
        }
        .or_else(|| session.cwd.clone());
        let Some(dir) = dir else {
            return BTreeMap::new();
        };
        let payload = payload.clone();
        tokio::task::spawn_blocking(move || {
            let mut out = BTreeMap::new();
            let base = PathBuf::from(&dir);
            let Some(head) = util::git_head(&base) else {
                return out;
            };
            let src = starfane_evidence::GitSource::new(base.clone());
            let cfg = g2_config();
            match &payload {
                ArtifactPayload::Triage(t) => {
                    for (i, h) in t.hypotheses.iter().enumerate() {
                        out.insert(
                            format!("hypotheses[{i}]"),
                            starfane_evidence::verify_g2_evidence(
                                &src,
                                &head,
                                &base,
                                &h.evidence_refs,
                                &[],
                                &cfg,
                            ),
                        );
                    }
                }
                ArtifactPayload::Rca(r) => {
                    out.insert(
                        "root_cause".into(),
                        starfane_evidence::verify_g2_evidence(
                            &src,
                            &head,
                            &base,
                            &r.root_cause.evidence,
                            &r.root_cause.trigger_path,
                            &cfg,
                        ),
                    );
                }
                _ => {}
            }
            out
        })
        .await
        .unwrap_or_default()
    }

    async fn on_artifact_accepted(
        &self,
        p: &PipelineSpec,
        stage: StageKind,
        aid: &ArtifactId,
        payload: &ArtifactPayload,
    ) -> Result<String, ApiError> {
        let pid = p.id.clone();
        self.update_pipeline(&pid, |p| {
            if let Some(s) = p.stage_mut(stage) {
                s.artifacts.push(aid.clone());
            }
        })?;
        match (stage, payload) {
            (StageKind::Plan, ArtifactPayload::Plan(d)) => {
                self.update_pipeline(&pid, |p| {
                    p.status = PipelineStatus::AwaitingHuman;
                    if let Some(s) = p.stage_mut(StageKind::Plan) {
                        s.status = StageStatus::AwaitingHuman;
                    }
                })?;
                let mut body = format!("**目标**：{}\n\n**任务**：\n", p.goal);
                for t in d.tasks.iter().take(8) {
                    body.push_str(&format!("- {}\n", t.title));
                }
                body.push_str("\n**验收标准**：\n");
                for a in d.acceptance.iter().take(6) {
                    body.push_str(&format!("- {a}\n"));
                }
                self.notify(Notice {
                    key: format!(
                        "plan-{}-{}",
                        util::short_id(pid.as_str()),
                        util::short_id(aid.as_str())
                    ),
                    kind: NoticeKind::PlanApproval,
                    title: format!("📝 计划待批：{}", util::sanitize_line(&p.goal, 40)),
                    body_md: body,
                    pipeline_id: Some(pid.clone()),
                    session_id: None,
                    review_id: None,
                    actions: vec![
                        action("approve_plan", "批准计划", ActionStyle::Primary),
                        action(
                            "request_changes",
                            "要求修改（在话题中回复意见）",
                            ActionStyle::Default,
                        ),
                        action("cancel_pipeline", "取消", ActionStyle::Danger),
                    ],
                    binding_form: Vec::new(),
                    reply_session: None,
                    target_chat_override: None,
                    interactive_prompt: None,
                });
                Ok("计划已提交，等待人工批准".into())
            }
            (StageKind::Triage, ArtifactPayload::Triage(t)) => {
                let auto = p.options.auto_deep;
                self.update_pipeline(&pid, |p| {
                    if let Some(s) = p.stage_mut(StageKind::Triage) {
                        s.status = StageStatus::Done;
                        s.ended_ms = Some(id::now_ms());
                    }
                    if !auto {
                        p.status = PipelineStatus::AwaitingHuman;
                        if let Some(s) = p.stage_mut(StageKind::Deep) {
                            s.status = StageStatus::AwaitingHuman;
                        }
                    }
                })?;
                let mut body = format!("**现象**：{}\n\n", t.symptom);
                for h in &t.hypotheses {
                    body.push_str(&format!(
                        "- **假设**（{:.0}%）：{}\n",
                        h.confidence * 100.0,
                        h.claim
                    ));
                }
                if let Some(m) = &t.mitigation {
                    body.push_str(&format!("\n**止血建议**：{m}\n"));
                }
                body.push_str(if auto {
                    "\n_初步假设，已自动进入深挖_\n"
                } else {
                    "\n_初步假设，等待你决定是否深挖_\n"
                });
                self.notify(Notice {
                    key: format!("triage-{}", util::short_id(aid.as_str())),
                    kind: NoticeKind::TriageReady,
                    title: format!("🔎 快筛结论：{}", util::sanitize_line(&p.goal, 40)),
                    body_md: body,
                    pipeline_id: Some(pid.clone()),
                    session_id: None,
                    review_id: None,
                    actions: vec![
                        action(
                            if auto { "stop_deep" } else { "continue_deep" },
                            if auto { "停止深挖" } else { "继续深挖" },
                            ActionStyle::Primary,
                        ),
                        action("adopt_mitigation", "采用止血方案", ActionStyle::Default),
                    ],
                    binding_form: Vec::new(),
                    reply_session: None,
                    target_chat_override: None,
                    interactive_prompt: None,
                });
                if auto {
                    match self.start_stage(&pid, StageKind::Deep).await {
                        Ok(()) => Ok("快筛结论已推送，已自动进入深挖".into()),
                        Err(e) => Ok(format!("快筛结论已推送；深挖阶段启动失败：{}", e.message)),
                    }
                } else {
                    Ok("快筛结论已推送，等待人工决定是否深挖".into())
                }
            }
            (StageKind::Deep, ArtifactPayload::Rca(r)) => {
                self.advance(&pid, StageKind::Deep).await?;
                let mut body = format!("**根因**：{}\n", r.root_cause.claim);
                if let Some(f) = &r.fix {
                    body.push_str(&format!(
                        "**修复分支**：`{}`（{} 个文件）\n",
                        f.branch,
                        f.files.len()
                    ));
                }
                if let Some(v) = &r.verification_after {
                    body.push_str(&format!("**回归**：`{}` → {:?}\n", v.cmd, v.outcome));
                }
                if !r.ruled_out.is_empty() {
                    body.push_str(&format!("**已排除假设**：{} 个\n", r.ruled_out.len()));
                }
                self.notify(final_notice(p, "🧭 深挖完成", body));
                Ok("根因分析已提交，流程完成".into())
            }
            (StageKind::Report, ArtifactPayload::Report(r)) => {
                let doc = PathBuf::from(&p.project.root)
                    .join("docs")
                    .join("changes")
                    .join(format!("{}.md", pid));
                let text = format!("# {}\n\n{}\n", p.goal, r.summary_md);
                match crate::store::atomic_write(&doc, text.as_bytes()) {
                    Ok(()) => self.set_report_doc_path(aid, &doc),
                    Err(e) => log::warn!("write {}: {e}", doc.display()),
                }
                self.advance(&pid, StageKind::Report).await?;
                let facts = self.pipeline_facts(&pid);
                self.notify(final_notice(
                    p,
                    "🏁 流程完成",
                    format!("{}\n\n{}", facts, r.summary_md),
                ));
                Ok(format!("最终汇报已写入 {}", doc.display()))
            }
            _ => Ok("已保存".into()),
        }
    }

    fn set_report_doc_path(&self, aid: &ArtifactId, doc: &Path) {
        if let Some(a) = lock(&self.inner.state).artifacts.get_mut(aid) {
            if let ArtifactPayload::Report(r) = &mut a.payload {
                r.doc_path = Some(doc.to_string_lossy().into_owned());
            }
        }
        self.mark_dirty();
    }

    /// Deterministic facts line for the final card.
    fn pipeline_facts(&self, pid: &PipelineId) -> String {
        let st = lock(&self.inner.state);
        let Some(p) = st.pipelines.get(pid) else {
            return String::new();
        };
        let mins = id::now_ms().saturating_sub(p.created_ms) / 60_000;
        let rounds = p
            .stage(StageKind::Implement)
            .map(|s| s.round + 1)
            .unwrap_or(1);
        let (mut delivered, mut dropped, mut fabricated) = (0, 0, 0);
        for r in st
            .reviews
            .values()
            .filter(|r| r.pipeline_id.as_ref() == Some(pid))
        {
            for f in &r.record.findings {
                match f.disposition {
                    Disposition::Delivered => delivered += 1,
                    Disposition::Dropped => dropped += 1,
                    Disposition::Fabricated => fabricated += 1,
                    _ => {}
                }
            }
        }
        format!(
            "**耗时**：{mins} 分钟 · **实现轮次**：{rounds} · **Review**：交付 {delivered} / 证伪剔除 {dropped} / 臆造拦截 {fabricated}"
        )
    }
}

const MAX_HANDOFF_DIFF_BYTES: usize = 16 * 1024;
const MAX_HANDOFF_STAT_BYTES: usize = 2 * 1024;
const MAX_HANDOFF_INLINE_BYTES: usize = 12 * 1024;
const MAX_HANDOFF_DIRTY_FILES: usize = 20;
const HANDOFF_STATUS_DONE_TTL_MS: u64 = 7 * 24 * 3600 * 1000;

fn handoff_status_rank(status: HandoffStatus) -> u8 {
    match status {
        HandoffStatus::Pending => 0,
        HandoffStatus::Delivered => 1,
        HandoffStatus::Acked => 2,
        HandoffStatus::Done => 3,
    }
}

fn is_peer_handoff_route_unsupported(err: &ApiError) -> bool {
    err.code == ErrorCode::NotFound
        || err.message.contains("HTTP 404")
        || err.message.contains("HTTP 405")
        || err.message.to_ascii_lowercase().contains("unsupported")
}

fn normalize_cross_os_path(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed == "/" || trimmed == "\\" {
        return trimmed.to_string();
    }
    trimmed.trim_end_matches(['/', '\\']).to_string()
}

fn cross_os_basename(raw: &str) -> &str {
    let norm = raw.trim().trim_end_matches(['/', '\\']);
    if norm.is_empty() {
        return "";
    }
    let leaf = norm.rsplit(['/', '\\']).next().unwrap_or(norm);
    if leaf.is_empty() || (leaf.len() == 2 && leaf.ends_with(':')) {
        ""
    } else {
        leaf
    }
}

fn cross_os_path_starts_with(child: &str, base: &str) -> bool {
    if child.is_empty() || base.is_empty() {
        return false;
    }
    if base == "/" || base == "\\" {
        return child == base;
    }
    child == base || (child.starts_with(base) && child[base.len()..].starts_with(['/', '\\']))
}

fn cross_os_subpath<'a>(child: &'a str, base: &str) -> Option<&'a str> {
    if child.is_empty() || base.is_empty() || base == "/" || base == "\\" {
        return None;
    }
    if child == base {
        return Some("");
    }
    child
        .strip_prefix(base)
        .and_then(|rest| rest.strip_prefix('/').or_else(|| rest.strip_prefix('\\')))
}

fn join_cross_os_subpath(root: &str, rel: &str) -> String {
    if rel.is_empty() {
        return root.to_string();
    }
    let sep = if root.contains('\\') && !root.contains('/') {
        '\\'
    } else {
        '/'
    };
    let clean_rel = if sep == '\\' {
        rel.replace('/', "\\")
    } else {
        rel.replace('\\', "/")
    };
    format!("{root}{sep}{clean_rel}")
}

fn session_primary_workspace_norm(s: &SessionRecord) -> Option<String> {
    let host = s.effective_host_id();
    s.git_root
        .as_deref()
        .or(s.cwd.as_deref())
        .map(|p| normalize_cross_os_path(super::strip_host_colon_prefix(p, host)))
        .filter(|p| !p.is_empty())
}

fn is_neutral_scratch_workspace(norm_path: &str) -> bool {
    let clean = norm_path.trim().trim_end_matches(['/', '\\']);
    if clean.is_empty() || clean == "~" {
        return true;
    }
    if matches!(clean, "/tmp" | "/private/tmp" | "/var/tmp" | "/root") {
        return true;
    }
    if clean.contains("/.agent_session") || clean.contains("\\.agent_session") {
        return true;
    }
    let base = cross_os_basename(clean);
    if base.eq_ignore_ascii_case(".agent_session") || base.eq_ignore_ascii_case("default-workspace")
    {
        return true;
    }
    let parts: Vec<&str> = clean
        .split(['/', '\\'])
        .filter(|seg| !seg.is_empty())
        .collect();
    matches!(
        parts.as_slice(),
        ["Users", _] | ["home", _] | [_, "Users", _]
    )
}

struct ProjectSessionMatcher {
    any_host_paths: Vec<String>,
    host_paths: Vec<(String, String)>,
    basenames_lower: Vec<String>,
}

impl ProjectSessionMatcher {
    fn new(st: &super::state::State, needle: &str, resolved_root: Option<&str>) -> Self {
        let mut any_host_paths = Vec::new();
        let norm_needle = normalize_cross_os_path(needle);
        if !norm_needle.is_empty() {
            any_host_paths.push(norm_needle);
        }
        if let Some(res) = resolved_root {
            let norm_res = normalize_cross_os_path(res);
            if !norm_res.is_empty() && !any_host_paths.contains(&norm_res) {
                any_host_paths.push(norm_res);
            }
        }
        let mut host_paths = Vec::new();
        let mut local_equivalents = Vec::new();
        for p in &any_host_paths {
            for rec in st.syncs.values() {
                let l_root = normalize_cross_os_path(&rec.local_path);
                let r_root = normalize_cross_os_path(&rec.remote_path);
                if l_root.is_empty() || r_root.is_empty() {
                    continue;
                }
                if let Some(rel) = cross_os_subpath(p, &l_root) {
                    host_paths.push((
                        rec.host_id.as_str().to_string(),
                        join_cross_os_subpath(&r_root, rel),
                    ));
                }
                if let Some(rel) = cross_os_subpath(p, &r_root) {
                    let local_mapped = join_cross_os_subpath(&l_root, rel);
                    host_paths.push((LOCAL_HOST_ID.to_string(), local_mapped.clone()));
                    local_equivalents.push(local_mapped);
                }
            }
        }
        for lp in local_equivalents {
            for rec in st.syncs.values() {
                let l_root = normalize_cross_os_path(&rec.local_path);
                let r_root = normalize_cross_os_path(&rec.remote_path);
                if l_root.is_empty() || r_root.is_empty() {
                    continue;
                }
                if let Some(rel) = cross_os_subpath(&lp, &l_root) {
                    host_paths.push((
                        rec.host_id.as_str().to_string(),
                        join_cross_os_subpath(&r_root, rel),
                    ));
                }
            }
        }
        let mut basenames_lower = Vec::new();
        for p in &any_host_paths {
            let base = cross_os_basename(p);
            if !base.is_empty() {
                let low = base.to_ascii_lowercase();
                if !basenames_lower.contains(&low) {
                    basenames_lower.push(low);
                }
            }
        }
        Self {
            any_host_paths,
            host_paths,
            basenames_lower,
        }
    }

    fn for_session(st: &super::state::State, from: &SessionRecord, from_root: &str) -> Self {
        let mut matcher = Self::new(st, from_root, None);
        let from_host = from.effective_host_id();
        let clean_root =
            normalize_cross_os_path(super::strip_host_colon_prefix(from_root, from_host));
        if !clean_root.is_empty() {
            for rec in st.syncs.values() {
                let l_root = normalize_cross_os_path(&rec.local_path);
                let r_root = normalize_cross_os_path(&rec.remote_path);
                if l_root.is_empty() || r_root.is_empty() {
                    continue;
                }
                if from_host == LOCAL_HOST_ID {
                    if let Some(rel) = cross_os_subpath(&clean_root, &l_root) {
                        matcher.host_paths.push((
                            rec.host_id.as_str().to_string(),
                            join_cross_os_subpath(&r_root, rel),
                        ));
                    }
                } else if rec.host_id.as_str() == from_host {
                    if let Some(rel) = cross_os_subpath(&clean_root, &r_root) {
                        matcher.host_paths.push((
                            LOCAL_HOST_ID.to_string(),
                            join_cross_os_subpath(&l_root, rel),
                        ));
                    }
                }
            }
        }
        matcher
    }

    fn matches_session(&self, s: &SessionRecord) -> bool {
        let host = s.effective_host_id();
        let s_git = s
            .git_root
            .as_deref()
            .map(|p| normalize_cross_os_path(super::strip_host_colon_prefix(p, host)))
            .filter(|p| !p.is_empty());
        let s_cwd = s
            .cwd
            .as_deref()
            .map(|p| normalize_cross_os_path(super::strip_host_colon_prefix(p, host)))
            .filter(|p| !p.is_empty());

        for p in &self.any_host_paths {
            if s_git.as_deref() == Some(p.as_str())
                || s_cwd.as_deref() == Some(p.as_str())
                || s_cwd
                    .as_deref()
                    .is_some_and(|c| cross_os_path_starts_with(c, p))
            {
                return true;
            }
        }
        for (h, p) in &self.host_paths {
            if h != host {
                continue;
            }
            if s_git.as_deref() == Some(p.as_str())
                || s_cwd.as_deref() == Some(p.as_str())
                || s_cwd
                    .as_deref()
                    .is_some_and(|c| cross_os_path_starts_with(c, p))
            {
                return true;
            }
        }
        let sess_base = s_git
            .as_deref()
            .or(s_cwd.as_deref())
            .map(cross_os_basename)
            .filter(|b| !b.is_empty());
        if let Some(base) = sess_base {
            let low = base.to_ascii_lowercase();
            if self.basenames_lower.iter().any(|nb| nb == &low) {
                return true;
            }
        }
        false
    }
}

fn is_secret_diff_path(rel_path: &str, status: &str) -> bool {
    let lower = rel_path.trim().replace('\\', "/").to_ascii_lowercase();
    let components: Vec<&str> = lower.split('/').filter(|c| !c.is_empty()).collect();
    if components
        .iter()
        .any(|c| matches!(*c, ".ssh" | ".gnupg" | ".aws" | ".kube" | ".docker"))
    {
        return true;
    }
    if lower.contains(".config/starfane") || lower.contains(".local/share/starfane") {
        return true;
    }
    let Some(&file_name) = components.last() else {
        return false;
    };
    let is_env_file = file_name == ".env" || file_name.starts_with(".env.");
    let is_key_or_cred = matches!(
        file_name,
        ".netrc"
            | ".npmrc"
            | ".git-credentials"
            | "web.token"
            | "id_rsa"
            | "id_dsa"
            | "id_ecdsa"
            | "id_ed25519"
            | "credentials.json"
    ) || file_name.starts_with("id_rsa.")
        || file_name.starts_with("id_ed25519.")
        || file_name.ends_with(".pem")
        || file_name.ends_with(".key")
        || file_name.ends_with(".p12")
        || file_name.ends_with(".pfx")
        || file_name.ends_with(".kdbx");
    if status == "untracked" {
        return is_env_file
            || is_key_or_cred
            || file_name.contains("secret")
            || file_name.contains("credential");
    }
    is_env_file || is_key_or_cred
}

fn truncate_utf8_with_suffix(s: &str, max_bytes: usize, suffix: &str) -> (String, bool) {
    if s.len() <= max_bytes {
        return (s.to_string(), false);
    }
    if max_bytes <= suffix.len() {
        let (head, _) = super::git_diff::truncate_utf8_bytes(suffix, max_bytes);
        return (head.to_string(), true);
    }
    let (head, _) = super::git_diff::truncate_utf8_bytes(s, max_bytes - suffix.len());
    (format!("{head}{suffix}"), true)
}

fn truncate_chars_with_suffix(s: &str, max_chars: usize, suffix: &str) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let suffix_chars = suffix.chars().count();
    if max_chars <= suffix_chars {
        return suffix.chars().take(max_chars).collect();
    }
    let head: String = s.chars().take(max_chars - suffix_chars).collect();
    format!("{head}{suffix}")
}

fn build_handoff_diff_attachment(
    resp: &super::git_diff::GitDiffResponse,
) -> Option<HandoffDiffAttachment> {
    let files: Vec<&super::git_diff::GitDiffFile> = resp
        .files
        .iter()
        .filter(|f| !is_secret_diff_path(&f.path, &f.status))
        .collect();
    if files.is_empty() {
        return None;
    }

    let mut truncated = resp.truncated;
    let total_ins: usize = files.iter().map(|f| f.insertions).sum();
    let total_del: usize = files.iter().map(|f| f.deletions).sum();
    let mut stat_raw = format!(
        "{} file(s) changed (+{} -{})",
        files.len(),
        total_ins,
        total_del
    );
    for f in &files {
        truncated |= f.truncated;
        stat_raw.push_str(&format!(
            "\n- {} ({}, +{} -{})",
            f.path, f.status, f.insertions, f.deletions
        ));
    }
    let (stat, stat_trunc) = truncate_utf8_with_suffix(&stat_raw, MAX_HANDOFF_STAT_BYTES, "\n...");
    truncated |= stat_trunc;

    let patch_budget = MAX_HANDOFF_DIFF_BYTES.saturating_sub(stat.len());
    let mut patch_raw = String::new();
    for f in &files {
        if patch_raw.len() >= patch_budget {
            truncated = true;
            break;
        }
        let header = match f.old_path.as_deref() {
            Some(old) => format!("diff --git a/{old} b/{} ({})\n", f.path, f.status),
            None => format!("diff --git a/{} b/{} ({})\n", f.path, f.path, f.status),
        };
        patch_raw.push_str(&header);
        if f.binary {
            patch_raw.push_str("Binary file differs\n");
            continue;
        }
        for hunk in &f.hunks {
            patch_raw.push_str(&hunk.header);
            patch_raw.push('\n');
            for line in &hunk.lines {
                let prefix = match line.kind.as_str() {
                    "add" => '+',
                    "del" => '-',
                    _ => ' ',
                };
                patch_raw.push(prefix);
                patch_raw.push_str(&line.content);
                patch_raw.push('\n');
                if patch_raw.len() >= patch_budget {
                    truncated = true;
                    break;
                }
            }
            if patch_raw.len() >= patch_budget {
                break;
            }
        }
    }

    let patch = if patch_raw.trim().is_empty() || patch_budget < 32 {
        None
    } else {
        let (capped, patch_trunc) = truncate_utf8_with_suffix(
            patch_raw.trim_end_matches('\n'),
            patch_budget,
            "\n... [truncated]",
        );
        truncated |= patch_trunc;
        Some(capped)
    };

    Some(HandoffDiffAttachment {
        stat: Some(stat),
        patch,
        truncated,
    })
}

fn format_dirty_summary(dirty: &[String]) -> Option<String> {
    if dirty.is_empty() {
        return None;
    }
    let shown: Vec<String> = dirty
        .iter()
        .take(MAX_HANDOFF_DIRTY_FILES)
        .map(|p| format!("`{}`", util::sanitize_line(p, 120)))
        .collect();
    let extra = dirty.len().saturating_sub(MAX_HANDOFF_DIRTY_FILES);
    if extra > 0 {
        Some(format!("{} 等共 {} 项", shown.join(", "), dirty.len()))
    } else {
        Some(shown.join(", "))
    }
}

fn sanitize_multiline_interactive(s: &str) -> String {
    s.replace('\r', "")
        .chars()
        .filter(|&c| !c.is_control() || c == '\n' || c == '\t')
        .collect()
}

fn render_handoff(h: &HandoffPacket) -> String {
    let mut s = format!(
        "# 交接 {}\n\n- 来自：{}（{}）\n- 意图：{:?} · 模式：{:?}\n",
        h.id, h.from.agent, h.from.session_id, h.intent, h.mode
    );
    if let Some(r) = &h.repo {
        s.push_str(&format!(
            "- 仓库：`{}` 分支 `{}` head `{}`\n",
            r.root,
            r.branch.as_deref().unwrap_or("?"),
            r.head.as_deref().unwrap_or("?")
        ));
        if let Some(dirty) = format_dirty_summary(&r.dirty) {
            s.push_str(&format!("- 变更文件：{dirty}\n"));
        }
    }
    s.push_str(&format!(
        "\n## 摘要\n{}\n\n## 详情\n{}\n",
        h.summary, h.body_md
    ));
    if !h.refs.is_empty() {
        s.push_str("\n## 引用\n");
        for r in &h.refs {
            s.push_str(&format!("- `{r}`\n"));
        }
    }
    if !h.todo.is_empty() {
        s.push_str("\n## 待办\n");
        for t in &h.todo {
            s.push_str(&format!("- {t}\n"));
        }
    }
    if let Some(t) = &h.self_test {
        s.push_str(&format!("\n自测：`{}` → {:?}\n", t.cmd, t.outcome));
    }
    if let Some(diff) = &h.diff {
        s.push_str("\n## Diff\n");
        if let Some(stat) = &diff.stat {
            s.push_str(stat);
            if !stat.ends_with('\n') {
                s.push('\n');
            }
        }
        if let Some(patch) = &diff.patch {
            s.push_str("```diff\n");
            s.push_str(patch);
            if !patch.ends_with('\n') {
                s.push('\n');
            }
            s.push_str("```\n");
        }
        if diff.truncated {
            s.push_str("_（diff 已截断）_\n");
        }
    }
    s.push_str(&format!(
        "\n> 处理完成后如需向发起方（`{}`）汇报结论或审查报告，请先调用 `create_handoff(to={{\"session_id\": \"{}\"}})` 回传并唤醒发起方，再调用 `ack_handoff(status=\"done\")`。（若直接将完整报告写入 `ack_handoff(status=\"done\", note=...)` 且此前未发回执交接，Starfane 也会自动代转回发起方。）\n",
        h.from.session_id, h.from.session_id
    ));
    s
}

fn is_substantive_ack_note(trimmed: &str) -> bool {
    if trimmed.is_empty() {
        return false;
    }
    trimmed.contains('\n') || trimmed.chars().count() >= 40
}

/// Self-contained bounded handoff block (`<= 12 KiB` UTF-8 char-safe) for Tier 2
/// (`HostKind::Ssh` / `Bridge` / older `Peer` fallback) without `read_inbox` or `ack_handoff`.
fn render_handoff_inline(h: &HandoffPacket) -> String {
    let mut s = format!(
        "[starfane handoff {}]\nfrom: {} ({}) | intent: {:?} | mode: {:?}\n",
        h.id, h.from.agent, h.from.session_id, h.intent, h.mode
    );
    if let Some(r) = &h.repo {
        s.push_str(&format!(
            "repo: {} | branch: {} | head: {}\n",
            r.root,
            r.branch.as_deref().unwrap_or("?"),
            r.head.as_deref().unwrap_or("?")
        ));
        if !r.dirty.is_empty() {
            let shown: Vec<String> = r
                .dirty
                .iter()
                .take(MAX_HANDOFF_DIRTY_FILES)
                .map(|p| util::sanitize_line(p, 120))
                .collect();
            let extra = r.dirty.len().saturating_sub(MAX_HANDOFF_DIRTY_FILES);
            if extra > 0 {
                s.push_str(&format!("dirty: {} (+{extra} more)\n", shown.join(", ")));
            } else {
                s.push_str(&format!("dirty: {}\n", shown.join(", ")));
            }
        }
    }
    s.push_str(&format!(
        "\nsummary: {}\n\n{}\n",
        h.summary,
        h.body_md.trim_end_matches('\n')
    ));
    if !h.refs.is_empty() {
        s.push_str("\nrefs:\n");
        for r in &h.refs {
            s.push_str(&format!("- {r}\n"));
        }
    }
    if !h.todo.is_empty() {
        s.push_str("\ntodo:\n");
        for t in &h.todo {
            s.push_str(&format!("- {t}\n"));
        }
    }
    if let Some(t) = &h.self_test {
        s.push_str(&format!("\nself_test: `{}` -> {:?}", t.cmd, t.outcome));
        if let Some(tail) = &t.output_tail {
            s.push_str(&format!(" ({})", util::sanitize_line(tail, 240)));
        }
        s.push('\n');
    }
    if let Some(diff) = &h.diff {
        s.push_str("\ndiff:\n");
        if let Some(stat) = &diff.stat {
            s.push_str(stat);
            if !stat.ends_with('\n') {
                s.push('\n');
            }
        }
        if let Some(patch) = &diff.patch {
            s.push_str("```diff\n");
            s.push_str(patch);
            if !patch.ends_with('\n') {
                s.push('\n');
            }
            s.push_str("```\n");
        }
        if diff.truncated {
            s.push_str("[diff truncated]\n");
        }
    }
    let clean = sanitize_multiline_interactive(&s);
    truncate_utf8_with_suffix(&clean, MAX_HANDOFF_INLINE_BYTES, "\n... [truncated]").0
}

fn binding_notice(p: &PipelineSpec) -> Notice {
    let form: Vec<(String, String)> = p
        .stages
        .iter()
        .map(|s| (s.id.as_str().to_string(), s.binding.to_shorthand()))
        .collect();
    let mut body = format!(
        "**目标**：{}\n**项目**：`{}`\n\n",
        p.goal,
        util::project_name(&p.project.root)
    );
    for (stage, b) in &form {
        body.push_str(&format!("- {stage} → `{b}`\n"));
    }
    if let Some(u) = &p.source.utterance {
        body.push_str(&format!("\n_原话_：{}\n", util::sanitize_line(u, 200)));
    }
    Notice {
        key: format!("bind-{}", util::short_id(p.id.as_str())),
        kind: NoticeKind::BindingConfirm,
        title: format!(
            "{} 确认绑定：{}",
            if p.playbook == PlaybookKind::Debug {
                "🐞"
            } else {
                "🧩"
            },
            util::sanitize_line(&p.goal, 40)
        ),
        body_md: body,
        pipeline_id: Some(p.id.clone()),
        session_id: None,
        review_id: None,
        actions: vec![
            action("confirm_pipeline", "确认启动", ActionStyle::Primary),
            action("cancel_pipeline", "取消", ActionStyle::Danger),
        ],
        binding_form: form,
        reply_session: None,
        target_chat_override: None,
        interactive_prompt: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::git_diff::{
        GitDiffFile, GitDiffHunk, GitDiffLine, GitDiffResponse, GitDiffSummary,
    };

    fn dummy_session(
        id: &str,
        host_id: Option<&str>,
        git_root: Option<&str>,
        cwd: Option<&str>,
    ) -> SessionRecord {
        serde_json::from_value(serde_json::json!({
            "session_id": id,
            "host_id": host_id,
            "agent": "codex",
            "state": "idle",
            "git_root": git_root,
            "cwd": cwd,
        }))
        .unwrap()
    }

    #[test]
    fn project_matcher_never_falls_back_to_all_and_handles_syncs_and_basename() {
        let mut st = super::super::state::State::default();
        st.syncs.insert(
            "sync-1".into(),
            crate::sync::ManagedSyncRecord {
                id: "sync-1".into(),
                session_id: SessionId::new("peer-a:s1"),
                host_id: HostId::new("peer-a"),
                ssh_target: "peer-a".into(),
                local_path: "/Users/me/Work/alpha".into(),
                remote_path: "/srv/remote-alpha-checkout".into(),
                created_ms: 1,
                paused_by_suspend: false,
                workspace_host: None,
                workspace_group: None,
            },
        );

        let local_alpha = dummy_session("s-local", None, Some("/Users/me/Work/alpha"), None);
        let synced_remote = dummy_session(
            "peer-a:s1",
            Some("peer-a"),
            Some("/srv/remote-alpha-checkout"),
            None,
        );
        let win_alpha = dummy_session("ssh-b:s2", Some("ssh-b"), Some(r"D:\Repos\Alpha"), None);
        let beta = dummy_session("s-beta", None, Some("/Users/me/Work/beta"), None);

        let m_unknown = ProjectSessionMatcher::new(&st, "nonexistent-project", None);
        assert!(!m_unknown.matches_session(&local_alpha));
        assert!(!m_unknown.matches_session(&synced_remote));
        assert!(!m_unknown.matches_session(&beta));

        let m_local = ProjectSessionMatcher::new(&st, "/Users/me/Work/alpha", None);
        assert!(m_local.matches_session(&local_alpha));
        assert!(m_local.matches_session(&synced_remote));
        assert!(m_local.matches_session(&win_alpha));
        assert!(!m_local.matches_session(&beta));

        let m_remote = ProjectSessionMatcher::new(&st, "/srv/remote-alpha-checkout", None);
        assert!(m_remote.matches_session(&local_alpha));
        assert!(m_remote.matches_session(&synced_remote));
        assert!(!m_remote.matches_session(&beta));
    }

    #[test]
    fn diff_attachment_filters_secrets_and_caps_16kib_char_safe() {
        assert!(is_secret_diff_path(".env", "untracked"));
        assert!(is_secret_diff_path("config/.env.local", "untracked"));
        assert!(is_secret_diff_path("keys/id_ed25519", "untracked"));
        assert!(is_secret_diff_path("tmp/my_secret.json", "untracked"));
        assert!(!is_secret_diff_path("src/lib.rs", "modified"));

        let big_line = "中文注释与diff内容测试行0123456789abcdef".repeat(20);
        let lines: Vec<GitDiffLine> = (1..=40)
            .map(|n| GitDiffLine {
                kind: "add".into(),
                old_lineno: None,
                new_lineno: Some(n),
                content: big_line.clone(),
            })
            .collect();
        let resp = GitDiffResponse {
            session_id: "s1".into(),
            host_id: "local".into(),
            is_git_repo: true,
            repo_root: Some("/repo".into()),
            branch: Some("main".into()),
            summary: GitDiffSummary {
                files_changed: 2,
                insertions: 40,
                deletions: 0,
            },
            files: vec![
                GitDiffFile {
                    path: ".env.local".into(),
                    old_path: None,
                    status: "untracked".into(),
                    insertions: 1,
                    deletions: 0,
                    binary: false,
                    truncated: false,
                    hunks: vec![GitDiffHunk {
                        header: "@@ -0,0 +1,1 @@".into(),
                        old_start: 0,
                        new_start: 1,
                        lines: vec![GitDiffLine {
                            kind: "add".into(),
                            old_lineno: None,
                            new_lineno: Some(1),
                            content: "API_KEY=super-secret-value".into(),
                        }],
                    }],
                },
                GitDiffFile {
                    path: "src/lib.rs".into(),
                    old_path: None,
                    status: "modified".into(),
                    insertions: 40,
                    deletions: 0,
                    binary: false,
                    truncated: false,
                    hunks: vec![GitDiffHunk {
                        header: "@@ -1,0 +1,40 @@".into(),
                        old_start: 1,
                        new_start: 1,
                        lines,
                    }],
                },
            ],
            truncated: false,
        };

        let att = build_handoff_diff_attachment(&resp).expect("diff attachment");
        let stat = att.stat.as_deref().unwrap_or("");
        let patch = att.patch.as_deref().unwrap_or("");
        assert!(!stat.contains(".env.local"));
        assert!(!patch.contains("super-secret-value"));
        assert!(att.truncated);
        assert!(stat.len() + patch.len() <= MAX_HANDOFF_DIFF_BYTES);
    }

    #[test]
    fn render_handoff_and_inline_respect_bounds_and_tier2_contract() {
        let packet = HandoffPacket {
            v: PROTO_VERSION,
            id: HandoffId::new("H-123"),
            pipeline_id: None,
            from: AuthorRef {
                agent: AgentKind::Claude,
                session_id: SessionId::new("s-from"),
                model: None,
            },
            to: HandoffTarget {
                session_id: Some(SessionId::new("ssh-a:s-to")),
                ..Default::default()
            },
            intent: HandoffIntent::Review,
            mode: AccessMode::ReadOnly,
            repo: Some(RepoState {
                root: "/srv/repo".into(),
                branch: Some("feat".into()),
                base: None,
                head: Some("abc1234".into()),
                dirty: vec!["src/main.rs".into(), "Cargo.toml".into()],
            }),
            summary: "Review parser".into(),
            body_md: format!("详细说明：{}", "中文内容。".repeat(2000)),
            self_test: Some(TestRun {
                cmd: "cargo test".into(),
                outcome: TestOutcome::Pass,
                output_tail: None,
            }),
            todo: vec!["Verify bounds".into()],
            refs: vec!["src/main.rs#L10-L20".into()],
            diff: Some(HandoffDiffAttachment {
                stat: Some("1 file changed (+1 -0)".into()),
                patch: Some("+fn ok() {}".into()),
                truncated: false,
            }),
            status: HandoffStatus::Pending,
            created_ms: 1,
            updated_ms: Some(1),
        };

        let md = render_handoff(&packet);
        assert!(md.contains("src/main.rs#L10-L20"));
        assert!(md.contains("src/main.rs"));
        assert!(md.contains("+fn ok() {}"));
        assert!(md.contains("ack_handoff"));

        let inline = render_handoff_inline(&packet);
        assert!(inline.len() <= MAX_HANDOFF_INLINE_BYTES);
        assert!(!inline.contains("read_inbox"));
        assert!(!inline.contains("ack_handoff"));
        assert!(inline.contains("[starfane handoff H-123]"));
        assert!(inline.contains("dirty: src/main.rs, Cargo.toml"));
    }

    #[tokio::test]
    async fn mark_handoff_delivered_and_ack_sync_disk_and_reject_superseded_ended_caller() {
        let dir = std::env::temp_dir().join(format!(
            "starfane-handoff-disk-{}",
            starfane_proto::id::new_id("T")
        ));
        let repo = dir.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let core = Core::new(&crate::DaemonConfig {
            state_dir: dir.join("state"),
            socket: dir.join("state/starfaned.sock"),
            config: crate::config::StarfaneConfig::default(),
            web_dir: None,
            foreground: true,
        })
        .unwrap();

        let mk_sess = |id: &str, pane: &str, state: SessionState| SessionRecord {
            session_id: SessionId::new(id),
            agent: AgentKind::Claude,
            custom_agent: None,
            pane: Some(PaneId::new(pane)),
            pane_resolution: PaneResolution::Env,
            cwd: Some(repo.to_string_lossy().into_owned()),
            git_root: Some(repo.to_string_lossy().into_owned()),
            model: None,
            effort: None,
            state,
            state_since_ms: 10,
            last_event_id: None,
            last_event_ms: 10,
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
        };

        let s_old = mk_sess("s-old", "%1", SessionState::Ended);
        let s_new = mk_sess("s-new", "%1", SessionState::Idle);
        let s_to = mk_sess("s-to", "%2", SessionState::Idle);
        {
            let mut st = lock(&core.inner.state);
            st.sessions.insert(s_old.session_id.clone(), s_old.clone());
            st.sessions.insert(s_new.session_id.clone(), s_new.clone());
            st.sessions.insert(s_to.session_id.clone(), s_to.clone());
        }

        // Ended caller whose pane is now owned by a live session must return Conflict("...session...").
        let err = core
            .reject_superseded_ended_caller(&s_old.session_id)
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::Conflict);
        assert!(err.message.contains("session"));
        core.reject_superseded_ended_caller(&s_new.session_id)
            .unwrap();

        let hid = HandoffId::new("H-DISK-1");
        let pkt = HandoffPacket {
            v: PROTO_VERSION,
            id: hid.clone(),
            pipeline_id: None,
            from: AuthorRef {
                agent: AgentKind::Claude,
                session_id: s_new.session_id.clone(),
                model: None,
            },
            to: HandoffTarget {
                session_id: Some(s_to.session_id.clone()),
                ..Default::default()
            },
            intent: HandoffIntent::Review,
            mode: AccessMode::ReadOnly,
            repo: Some(RepoState {
                root: repo.to_string_lossy().into_owned(),
                branch: Some("main".into()),
                base: None,
                head: None,
                dirty: Vec::new(),
            }),
            summary: "Check sync".into(),
            body_md: "Please check".into(),
            self_test: None,
            todo: Vec::new(),
            refs: Vec::new(),
            diff: None,
            status: HandoffStatus::Pending,
            created_ms: 1,
            updated_ms: Some(1),
        };
        core.store_handoff(&pkt, &s_new);
        let disk_path = starfane_proto::paths::project_dir(&repo)
            .join("handoffs")
            .join(format!("{hid}.json"));
        let disk_pending: HandoffPacket =
            serde_json::from_slice(&std::fs::read(&disk_path).unwrap()).unwrap();
        assert_eq!(disk_pending.status, HandoffStatus::Pending);

        core.mark_handoff_delivered(&hid);
        let disk_delivered: HandoffPacket =
            serde_json::from_slice(&std::fs::read(&disk_path).unwrap()).unwrap();
        assert_eq!(disk_delivered.status, HandoffStatus::Delivered);

        core.ack_handoff(&s_to.session_id, &hid, HandoffStatus::Done, None)
            .await
            .unwrap();
        let disk_done: HandoffPacket =
            serde_json::from_slice(&std::fs::read(&disk_path).unwrap()).unwrap();
        assert_eq!(disk_done.status, HandoffStatus::Done);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn ack_handoff_done_auto_callbacks_substantive_note_once_without_duplicating_reply() {
        let dir = std::env::temp_dir().join(format!(
            "starfane-ack-cb-{}",
            starfane_proto::id::new_id("T")
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let core = Core::new(&crate::DaemonConfig {
            state_dir: dir.join("state"),
            socket: dir.join("state/starfaned.sock"),
            config: crate::config::StarfaneConfig::default(),
            web_dir: None,
            foreground: true,
        })
        .unwrap();

        let mk_sess = |id: &str, agent: AgentKind, pane: &str| SessionRecord {
            session_id: SessionId::new(id),
            agent,
            custom_agent: None,
            pane: Some(PaneId::new(pane)),
            pane_resolution: PaneResolution::Env,
            cwd: Some(dir.to_string_lossy().into_owned()),
            git_root: None,
            model: None,
            effort: None,
            state: SessionState::Idle,
            state_since_ms: 10,
            last_event_id: None,
            last_event_ms: 10,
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
        };
        let s_from = mk_sess("sess-main", AgentKind::Agy, "%13");
        let s_to = mk_sess("sess-codex", AgentKind::Codex, "%119");
        {
            let mut st = lock(&core.inner.state);
            st.sessions
                .insert(s_from.session_id.clone(), s_from.clone());
            st.sessions.insert(s_to.session_id.clone(), s_to.clone());
        }

        let mk_inbound = |hid_str: &str, created_ms: u64| HandoffPacket {
            v: PROTO_VERSION,
            id: HandoffId::new(hid_str),
            pipeline_id: None,
            from: AuthorRef {
                agent: s_from.agent,
                session_id: s_from.session_id.clone(),
                model: None,
            },
            to: HandoffTarget {
                session_id: Some(s_to.session_id.clone()),
                ..Default::default()
            },
            intent: HandoffIntent::Review,
            mode: AccessMode::ReadOnly,
            repo: None,
            summary: "architecture review".into(),
            body_md: "please review".into(),
            refs: vec![],
            todo: vec![],
            self_test: None,
            diff: None,
            status: HandoffStatus::Delivered,
            created_ms,
            updated_ms: Some(created_ms),
        };

        let base_ms = id::now_ms();
        // Case 1: recipient stuffs entire review into `ack_handoff(done, note)` without calling `create_handoff`.
        let h1 = HandoffId::new("H-ACK-AUTO-1");
        core.store_handoff(&mk_inbound(h1.as_str(), base_ms), &s_from);
        let report = "**No-Go，需修复阻断项。**\n- P0: host/input/thread.rs:138 人工接管失效。";
        let res = core
            .ack_handoff(
                &s_to.session_id,
                &h1,
                HandoffStatus::Done,
                Some(report.to_string()),
            )
            .await
            .unwrap();
        assert_eq!(res["sender_notified"], serde_json::json!(true));
        let cb_id = res["callback_handoff_id"].as_str().expect("callback id");
        let inbox_from = core.read_inbox(&s_from.session_id, false).unwrap();
        assert_eq!(inbox_from.len(), 1);
        assert_eq!(inbox_from[0].id, cb_id);
        assert!(inbox_from[0].body_md.contains("H-ACK-AUTO-1"));
        assert!(inbox_from[0].body_md.contains("No-Go"));

        // Case 2: idempotent second `ack_handoff(done)` must NOT duplicate callback.
        let res_dup = core
            .ack_handoff(
                &s_to.session_id,
                &h1,
                HandoffStatus::Done,
                Some(report.to_string()),
            )
            .await
            .unwrap();
        assert!(res_dup.get("callback_handoff_id").is_none());
        assert_eq!(core.read_inbox(&s_from.session_id, false).unwrap().len(), 1);

        // Case 3: recipient already sent a reply `create_handoff` before `ack_handoff(done)` -> NO duplicate callback.
        let h2_ms = id::now_ms() + 1_000;
        let h2 = HandoffId::new("H-ACK-AUTO-2");
        core.store_handoff(&mk_inbound(h2.as_str(), h2_ms), &s_from);
        let explicit_reply = HandoffPacket {
            v: PROTO_VERSION,
            id: HandoffId::new("H-REPLY-2"),
            pipeline_id: None,
            from: AuthorRef {
                agent: s_to.agent,
                session_id: s_to.session_id.clone(),
                model: None,
            },
            to: HandoffTarget {
                session_id: Some(s_from.session_id.clone()),
                ..Default::default()
            },
            intent: HandoffIntent::Review,
            mode: AccessMode::ReadOnly,
            repo: None,
            summary: "explicit review reply".into(),
            body_md: "full report".into(),
            refs: vec![],
            todo: vec![],
            self_test: None,
            diff: None,
            status: HandoffStatus::Delivered,
            created_ms: h2_ms + 500,
            updated_ms: Some(h2_ms + 500),
        };
        core.store_handoff(&explicit_reply, &s_to);
        let res2 = core
            .ack_handoff(
                &s_to.session_id,
                &h2,
                HandoffStatus::Done,
                Some(report.to_string()),
            )
            .await
            .unwrap();
        assert!(res2.get("callback_handoff_id").is_none());
        assert_eq!(core.read_inbox(&s_from.session_id, false).unwrap().len(), 1);

        // Case 4: empty/short `ack_handoff(done)` without prior reply -> no unsolicited wake, returns explicit hint.
        let h3_ms = h2_ms + 2_000;
        let h3 = HandoffId::new("H-ACK-AUTO-3");
        core.store_handoff(&mk_inbound(h3.as_str(), h3_ms), &s_from);
        let res3 = core
            .ack_handoff(&s_to.session_id, &h3, HandoffStatus::Done, None)
            .await
            .unwrap();
        assert_eq!(res3["sender_notified"], serde_json::json!(false));
        assert!(res3["hint"]
            .as_str()
            .unwrap_or("")
            .contains("create_handoff"));
        assert_eq!(core.read_inbox(&s_from.session_id, false).unwrap().len(), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }
}

fn final_notice(p: &PipelineSpec, title: &str, body: String) -> Notice {
    Notice {
        key: format!("final-{}", util::short_id(p.id.as_str())),
        kind: NoticeKind::FinalReport,
        title: format!("{title}：{}", util::sanitize_line(&p.goal, 40)),
        body_md: body,
        pipeline_id: Some(p.id.clone()),
        session_id: None,
        review_id: None,
        actions: Vec::new(),
        binding_form: Vec::new(),
        reply_session: None,
        target_chat_override: None,
        interactive_prompt: None,
    }
}

#[cfg(test)]
mod cross_host_tests {
    use super::*;
    use crate::core::git_diff::{
        GitDiffFile, GitDiffHunk, GitDiffLine, GitDiffResponse, GitDiffSummary,
    };

    fn dummy_session(
        id: &str,
        host_id: Option<&str>,
        git_root: Option<&str>,
        cwd: Option<&str>,
    ) -> SessionRecord {
        serde_json::from_value(serde_json::json!({
            "session_id": id,
            "host_id": host_id,
            "agent": "codex",
            "state": "idle",
            "git_root": git_root,
            "cwd": cwd,
        }))
        .unwrap()
    }

    #[test]
    fn project_matcher_never_falls_back_to_all_and_handles_syncs_and_basename() {
        let mut st = super::super::state::State::default();
        st.syncs.insert(
            "sync-1".into(),
            crate::sync::ManagedSyncRecord {
                id: "sync-1".into(),
                session_id: SessionId::new("peer-a:s1"),
                host_id: HostId::new("peer-a"),
                ssh_target: "peer-a".into(),
                local_path: "/Users/me/Work/alpha".into(),
                remote_path: "/srv/remote-alpha-checkout".into(),
                created_ms: 1,
                paused_by_suspend: false,
                workspace_host: None,
                workspace_group: None,
            },
        );

        let local_alpha = dummy_session("s-local", None, Some("/Users/me/Work/alpha"), None);
        let synced_remote = dummy_session(
            "peer-a:s1",
            Some("peer-a"),
            Some("/srv/remote-alpha-checkout"),
            None,
        );
        let win_alpha = dummy_session("ssh-b:s2", Some("ssh-b"), Some(r"D:\Repos\Alpha"), None);
        let beta = dummy_session("s-beta", None, Some("/Users/me/Work/beta"), None);

        let m_unknown = ProjectSessionMatcher::new(&st, "nonexistent-project", None);
        assert!(!m_unknown.matches_session(&local_alpha));
        assert!(!m_unknown.matches_session(&synced_remote));
        assert!(!m_unknown.matches_session(&beta));

        let m_local = ProjectSessionMatcher::new(&st, "/Users/me/Work/alpha", None);
        assert!(m_local.matches_session(&local_alpha));
        assert!(m_local.matches_session(&synced_remote));
        assert!(m_local.matches_session(&win_alpha));
        assert!(!m_local.matches_session(&beta));

        let m_remote = ProjectSessionMatcher::new(&st, "/srv/remote-alpha-checkout", None);
        assert!(m_remote.matches_session(&local_alpha));
        assert!(m_remote.matches_session(&synced_remote));
        assert!(!m_remote.matches_session(&beta));
    }

    #[test]
    fn diff_attachment_filters_secrets_and_caps_16kib_char_safe() {
        assert!(is_secret_diff_path(".env", "untracked"));
        assert!(is_secret_diff_path("config/.env.local", "untracked"));
        assert!(is_secret_diff_path("keys/id_ed25519", "untracked"));
        assert!(is_secret_diff_path("tmp/my_secret.json", "untracked"));
        assert!(!is_secret_diff_path("src/lib.rs", "modified"));

        let big_line = "中文注释与diff内容测试行0123456789abcdef".repeat(20);
        let lines: Vec<GitDiffLine> = (1..=40)
            .map(|n| GitDiffLine {
                kind: "add".into(),
                old_lineno: None,
                new_lineno: Some(n),
                content: big_line.clone(),
            })
            .collect();
        let resp = GitDiffResponse {
            session_id: "s1".into(),
            host_id: "local".into(),
            is_git_repo: true,
            repo_root: Some("/repo".into()),
            branch: Some("main".into()),
            summary: GitDiffSummary {
                files_changed: 2,
                insertions: 40,
                deletions: 0,
            },
            files: vec![
                GitDiffFile {
                    path: ".env.local".into(),
                    old_path: None,
                    status: "untracked".into(),
                    insertions: 1,
                    deletions: 0,
                    binary: false,
                    truncated: false,
                    hunks: vec![GitDiffHunk {
                        header: "@@ -0,0 +1,1 @@".into(),
                        old_start: 0,
                        new_start: 1,
                        lines: vec![GitDiffLine {
                            kind: "add".into(),
                            old_lineno: None,
                            new_lineno: Some(1),
                            content: "API_KEY=super-secret-value".into(),
                        }],
                    }],
                },
                GitDiffFile {
                    path: "src/lib.rs".into(),
                    old_path: None,
                    status: "modified".into(),
                    insertions: 40,
                    deletions: 0,
                    binary: false,
                    truncated: false,
                    hunks: vec![GitDiffHunk {
                        header: "@@ -1,0 +1,40 @@".into(),
                        old_start: 1,
                        new_start: 1,
                        lines,
                    }],
                },
            ],
            truncated: false,
        };

        let att = build_handoff_diff_attachment(&resp).expect("diff attachment");
        let stat = att.stat.as_deref().unwrap_or("");
        let patch = att.patch.as_deref().unwrap_or("");
        assert!(!stat.contains(".env.local"));
        assert!(!patch.contains("super-secret-value"));
        assert!(att.truncated);
        assert!(stat.len() + patch.len() <= MAX_HANDOFF_DIFF_BYTES);
    }

    #[test]
    fn render_handoff_and_inline_respect_bounds_and_tier2_contract() {
        let packet = HandoffPacket {
            v: PROTO_VERSION,
            id: HandoffId::new("H-123"),
            pipeline_id: None,
            from: AuthorRef {
                agent: AgentKind::Claude,
                session_id: SessionId::new("s-from"),
                model: None,
            },
            to: HandoffTarget {
                session_id: Some(SessionId::new("ssh-a:s-to")),
                ..Default::default()
            },
            intent: HandoffIntent::Review,
            mode: AccessMode::ReadOnly,
            repo: Some(RepoState {
                root: "/srv/repo".into(),
                branch: Some("feat".into()),
                base: None,
                head: Some("abc1234".into()),
                dirty: vec!["src/main.rs".into(), "Cargo.toml".into()],
            }),
            summary: "Review parser".into(),
            body_md: format!("详细说明：{}", "中文内容。".repeat(2000)),
            self_test: Some(TestRun {
                cmd: "cargo test".into(),
                outcome: TestOutcome::Pass,
                output_tail: None,
            }),
            todo: vec!["Verify bounds".into()],
            refs: vec!["src/main.rs#L10-L20".into()],
            diff: Some(HandoffDiffAttachment {
                stat: Some("1 file changed (+1 -0)".into()),
                patch: Some("+fn ok() {}".into()),
                truncated: false,
            }),
            status: HandoffStatus::Pending,
            created_ms: 1,
            updated_ms: Some(1),
        };

        let md = render_handoff(&packet);
        assert!(md.contains("src/main.rs#L10-L20"));
        assert!(md.contains("src/main.rs"));
        assert!(md.contains("+fn ok() {}"));
        assert!(md.contains("ack_handoff"));

        let inline = render_handoff_inline(&packet);
        assert!(inline.len() <= MAX_HANDOFF_INLINE_BYTES);
        assert!(!inline.contains("read_inbox"));
        assert!(!inline.contains("ack_handoff"));
        assert!(inline.contains("[starfane handoff H-123]"));
        assert!(inline.contains("dirty: src/main.rs, Cargo.toml"));
    }
}
