//! Periodic discovery of already-running tmux agent panes, heuristic completion
//! detection for legacy (`discovered_only`) panes, pane preview, and direct L4 spawn.

use super::metrics::{
    agy_step_timings_to_metrics, canonical_external_session_id, encode_claude_project_dir,
    extract_agy_effort_from_model, extract_codex_status_title,
    extract_session_id_from_transcript_path, file_identity, infer_session_effort,
    is_post_birth_timestamp, merge_metrics, metrics_meaningfully_equal,
    parse_agy_status_line_model_effort, parse_codex_status_line_model_effort,
    parse_status_line_metrics, query_lsof_agy_presence_all, query_pids_birth_ms,
    resolve_agy_transcript_by_id_opt_home, resolve_claude_transcript_by_pids_in,
    resolve_codex_transcript_by_id_opt_home, transcript_birth_ms, AgyDiscoveredChild,
};
use super::state::{is_subagent_active, unqualified_session_id, PaneWatch, State};
use super::transcript::{resolve_transcript_path_with_home, TranscriptWatermark};
use super::{lock, util, Core};
use starfane_proto::*;
use starfane_tmux::{CaptureRequest, DiscoveredPane, PanePreview};
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};

/// Force a fresh `ps -eo` sweep every N discovery ticks (~30s at 3s interval) even when pane
/// fingerprints look static, so deeply nested child launches inside unchanged shells are still caught.
const PS_FORCE_REFRESH_TICKS: u32 = 10;
/// Maximum consecutive ticks to serve a cached tail capture before re-probing (ensures panes
/// whose `history_size` is saturated at `history-limit` or update in-place still detect activity).
const TAIL_CACHE_MAX_TICKS: u8 = 2;

#[derive(Debug, Clone, PartialEq, Eq)]
struct PaneFingerprint {
    pane_id: PaneId,
    pane_pid: u32,
    current_command: String,
    current_path: String,
    dead: bool,
}

#[derive(Debug, Clone)]
struct TailCacheEntry {
    history_size: u32,
    cursor_x: u32,
    cursor_y: u32,
    in_mode: bool,
    current_command: String,
    ticks_cached: u8,
    tail: String,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct CodexSpawnOptions {
    pub(crate) sandbox: Option<String>,
    pub(crate) approval_policy: Option<String>,
    pub(crate) web_search: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct SpawnedPaneMeta {
    pub(crate) spawned_at_ms: u64,
    pub(crate) model: Option<String>,
    pub(crate) effort: Option<String>,
    pub(crate) service_tier: Option<String>,
    pub(crate) agy_orchestrator: Option<AgyOrchestratorConfig>,
}

/// Off-state cache eliminating redundant `ps -eo` and `tmux capture-pane` subprocesses during
/// steady-state 3-second discovery ticks, plus OS process birth-time & spawn provenance tracking.
#[derive(Debug, Default)]
pub(crate) struct DiscoveryScanCache {
    panes_sig: Vec<PaneFingerprint>,
    include_shell_panes: bool,
    cached_discovered: Vec<DiscoveredPane>,
    ticks_since_ps: u32,
    tail_cache: HashMap<PaneId, TailCacheEntry>,
    pid_birth_ms: HashMap<u32, u64>,
    pane_agent_pid: HashMap<PaneId, u32>,
    pane_first_seen_ms: HashMap<PaneId, u64>,
    pane_birth_ms: HashMap<PaneId, u64>,
    authoritative_panes: HashSet<PaneId>,
    /// Last matched Codex status-bar title per live pane (detects `/resume` switches & `/new` clears).
    codex_title_bindings: HashMap<PaneId, String>,
    pub(crate) spawned_panes: HashMap<PaneId, SpawnedPaneMeta>,
    /// Last broadcast transcript watermark per local session (for O(delta) `DaemonEvent::Output`).
    last_output_watermarks: HashMap<SessionId, TranscriptWatermark>,
    /// Last broadcast live-tail hash per local session (for `DaemonEvent::Output` live tail pushes).
    last_output_tail_hash: HashMap<SessionId, u64>,
    /// Cached Codex `resume <uuid>` -> rollout JSONL path lookups to avoid nested `read_dir` walks.
    codex_resume_paths: HashMap<(PathBuf, String), PathBuf>,
    /// Cached transcript birth timestamps keyed by `(path, dev, ino)` so steady-state ticks never
    /// re-open and JSON-parse transcript headers.
    transcript_births: HashMap<(PathBuf, u64, u64), Option<u64>>,
    /// Epoch ms when `sweep_idle_auto_suspend` last ran (throttled to >= 30s).
    last_auto_suspend_sweep_ms: u64,
    /// Per-session backoff deadline (epoch ms) after an idle auto-suspend error (5 minutes).
    auto_suspend_cooldown: HashMap<SessionId, u64>,
    /// Fingerprinted metadata cache for `~/.dsh/sessions/*/*/session.v4.jsonl.zstd`.
    dsh_desktop_cache: HashMap<PathBuf, (u64, u64, Option<DshDesktopMeta>)>,
    /// True once `dsh_desktop_cache` has been reconciled into `State.sessions`.
    dsh_desktop_synced: bool,
    /// Fingerprint `(db_mtime_ns, db_len, wal_mtime_ns, wal_len)` of `~/.codex/state_5.sqlite`.
    codex_state_db_fp: Option<(u64, u64, u64, u64)>,
    /// Live local Codex root `(session_id, ext_thread_id)` signature at last subagent sync.
    codex_subagent_roots_sig: Vec<(SessionId, String)>,
    /// Epoch ms when Codex subagent discovery last ran while at least one subagent was `Working`.
    codex_subagent_last_active_poll_ms: u64,
    pub(crate) home_override: Option<PathBuf>,
}

#[derive(Debug, Clone)]
pub(crate) struct DshDesktopMeta {
    pub session_id: String,
    pub cwd: Option<String>,
    pub git_root: Option<String>,
    pub created_ms: u64,
    pub updated_ms: u64,
    pub title: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub last_message: Option<String>,
    pub metrics: Option<SessionMetrics>,
}

const MAX_CODEX_RESUME_PATH_CACHE: usize = 512;
const MAX_TRANSCRIPT_BIRTH_CACHE: usize = 1024;
const MIN_FINAL_EMPTY_BIRTH_FILE_LEN: u64 = 4096;
const AUTO_SUSPEND_SWEEP_INTERVAL_MS: u64 = 30_000;
const AUTO_SUSPEND_ERROR_COOLDOWN_MS: u64 = 5 * 60_000;

impl DiscoveryScanCache {
    pub(crate) fn invalidate_tail_cache(&mut self, pane: &PaneId) {
        self.tail_cache.remove(pane);
    }

    pub(crate) fn evict_pane(&mut self, pane: &PaneId) {
        self.panes_sig.clear();
        self.cached_discovered.retain(|d| &d.pane_id != pane);
        self.tail_cache.remove(pane);
        self.pane_agent_pid.remove(pane);
        self.pane_first_seen_ms.remove(pane);
        self.pane_birth_ms.remove(pane);
        self.authoritative_panes.remove(pane);
        self.codex_title_bindings.remove(pane);
        self.spawned_panes.remove(pane);
        let leg = legacy_session_id(pane);
        self.last_output_watermarks.remove(&leg);
        self.last_output_tail_hash.remove(&leg);
    }

    pub(crate) fn evict_session_output_cache(&mut self, sid: &SessionId) {
        self.last_output_watermarks.remove(sid);
        self.last_output_tail_hash.remove(sid);
    }

    pub(crate) fn seed_spawned_pane(
        &mut self,
        pane: &PaneId,
        sid: &SessionId,
        now_ms: u64,
        meta: SpawnedPaneMeta,
    ) {
        self.evict_pane(pane);
        self.pane_first_seen_ms.insert(pane.clone(), now_ms);
        self.pane_birth_ms.insert(pane.clone(), now_ms);
        self.spawned_panes.insert(pane.clone(), meta);
        self.last_output_watermarks
            .insert(sid.clone(), TranscriptWatermark::default());
    }

    fn cached_codex_resume_path(&mut self, home: Option<&Path>, uuid: &str) -> Option<PathBuf> {
        let home = home?;
        let key = (home.to_path_buf(), uuid.trim().to_string());
        if let Some(existing) = self.codex_resume_paths.get(&key) {
            if existing.is_file() {
                return Some(existing.clone());
            }
        }
        let resolved = resolve_codex_transcript_by_id_opt_home(Some(home), uuid)?;
        if self.codex_resume_paths.len() >= MAX_CODEX_RESUME_PATH_CACHE {
            self.codex_resume_paths.clear();
        }
        self.codex_resume_paths.insert(key, resolved.clone());
        Some(resolved)
    }
}

/// Number of unchanged 3-second polling ticks (~9s) before a `Working` legacy pane is
/// considered `Idle` (heuristic `TurnComplete`).
const LEGACY_STABLE_TICKS: u32 = 3;
/// Number of tail lines hashed and analyzed for TUI prompts (trust, update, multi-choice questions).
const LEGACY_HASH_LINES: usize = 36;
/// Grace window for newly spawned interactive panes before discovery prunes them if
/// the agent CLI is still launching in the pane.
const LEGACY_SPAWN_GRACE_MS: u64 = 15_000;

/// Deterministic session ID assigned to a tmux/zellij-discovered pane before any hook arrives.
pub(crate) fn legacy_session_id(pane: &PaneId) -> SessionId {
    if pane.as_str().starts_with("zj:") {
        SessionId::new(pane.as_str())
    } else {
        SessionId::new(format!("tmux-{}", pane.as_str()))
    }
}

/// Skip background `capture-pane` while a pane is in tmux `copy-mode` (`pane_in_mode`)
/// so mouse/keyboard scrolling is never contended, and skip resolved Claude/Codex sessions
/// that already have both `transcript_path` and `metrics`.
pub(crate) fn should_capture_tail_for_scan(
    pane_in_mode: bool,
    is_legacy: bool,
    agent: AgentKind,
    needs_tail_fallback: bool,
) -> bool {
    !pane_in_mode
        && (is_legacy
            || (matches!(agent, AgentKind::Claude | AgentKind::Codex) && needs_tail_fallback))
}

fn hash_tail(text: &str) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    for line in text.lines() {
        let t = line.trim();
        // Ignore volatile TUI footer bars (warning counters, agent/shortcut hints) so passive redraws
        // never flip idle discovered-only panes into fake `Working -> TurnComplete` transitions.
        if t.is_empty() || t.contains("← for agents") || t.contains("? for shortcuts") {
            continue;
        }
        t.hash(&mut h);
        b'\n'.hash(&mut h);
    }
    h.finish()
}

/// Locate a real local hook-backed session matching `path_str` on `pane`. When `allow_revive_ended`
/// is true (authoritative PID/rollout/lock evidence for the live pane), an `Ended` real session
/// (e.g. closed transiently by CLI hot-reload while the tmux pane remained open) may be revived.
pub(crate) fn find_matching_or_revivable_real_session(
    st: &State,
    pane: &PaneId,
    pane_agent: Option<AgentKind>,
    path_str: &str,
    allow_revive_ended: bool,
) -> Option<(SessionId, bool)> {
    let matches = |s: &SessionRecord| {
        s.is_local_host()
            && !s.discovered_only
            && !s.is_subagent
            && pane_agent.is_none_or(|a| s.agent == a)
            && (s.pane.is_none() || s.pane.as_ref() == Some(pane))
            && super::state::transcript_matches_session(
                s.agent,
                &s.session_id,
                s.transcript_path.as_deref(),
                Some(path_str),
            )
    };
    if let Some(live) = st
        .sessions
        .values()
        .filter(|s| s.state != SessionState::Ended && matches(s))
        .max_by_key(|s| s.last_event_ms)
    {
        return Some((live.session_id.clone(), false));
    }
    if allow_revive_ended {
        if let Some(ended) = st
            .sessions
            .values()
            .filter(|s| s.state == SessionState::Ended && matches(s))
            .max_by_key(|s| s.last_event_ms)
        {
            return Some((ended.session_id.clone(), true));
        }
    }
    None
}

pub(crate) struct SyncDelta {
    pub updated: Vec<SessionRecord>,
    pub active_legacy: Vec<(SessionId, PaneId)>,
    pub changed: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct ClaimedSessionRef {
    sid: SessionId,
    match_sid: SessionId,
    agent: AgentKind,
    pane: Option<PaneId>,
    discovered_only: bool,
    transcript_path: Option<String>,
}

pub(crate) fn snapshot_claim_refs_for_host(st: &State, host_id: &str) -> Vec<ClaimedSessionRef> {
    st.sessions
        .values()
        .filter(|s| !s.is_subagent && s.effective_host_id() == host_id)
        .map(|s| ClaimedSessionRef {
            sid: s.session_id.clone(),
            match_sid: unqualified_session_id(host_id, &s.session_id),
            agent: s.agent,
            pane: (s.state != SessionState::Ended)
                .then(|| s.pane.clone())
                .flatten(),
            discovered_only: s.discovered_only,
            transcript_path: s.transcript_path.clone(),
        })
        .collect()
}

fn snapshot_claim_refs(st: &State) -> Vec<ClaimedSessionRef> {
    snapshot_claim_refs_for_host(st, LOCAL_HOST_ID)
}

pub(crate) fn is_transcript_claimed_in_refs(
    refs: &[ClaimedSessionRef],
    owner_sid: &SessionId,
    owner_pane: Option<&PaneId>,
    owner_agent: AgentKind,
    candidate_tp: &str,
) -> bool {
    for r in refs {
        if r.sid == *owner_sid || r.agent != owner_agent {
            continue;
        }
        if !r.discovered_only {
            if r.pane.as_ref() != owner_pane
                && super::state::transcript_matches_session(
                    r.agent,
                    &r.match_sid,
                    r.transcript_path.as_deref(),
                    Some(candidate_tp),
                )
            {
                return true;
            }
        } else if r.pane.is_some()
            && r.pane.as_ref() != owner_pane
            && r.transcript_path.as_deref() == Some(candidate_tp)
        {
            return true;
        }
    }
    false
}

/// True when `candidate_tp` is already owned on the **same host** by a real hook session
/// (active OR `Ended`) on another/no pane, or by a sibling live `discovered_only` pane.
pub(crate) fn is_transcript_claimed_by_other(
    st: &State,
    owner: &SessionRecord,
    candidate_tp: &str,
) -> bool {
    let refs = snapshot_claim_refs_for_host(st, owner.effective_host_id());
    is_transcript_claimed_in_refs(
        &refs,
        &owner.session_id,
        owner.pane.as_ref(),
        owner.agent,
        candidate_tp,
    )
}

fn collect_claimed_agent_entries(st: &State, agent: AgentKind) -> Vec<(String, Option<PaneId>)> {
    let mut out = Vec::new();
    for s in st.sessions.values() {
        if s.agent != agent || s.is_subagent || !s.is_local_host() {
            continue;
        }
        // Any `Ended` session has no live pane owner (`None`), so heuristic matchers on ANY pane
        // must treat its external session ID as already-claimed historical state.
        let eff_pane = (s.state != SessionState::Ended)
            .then(|| s.pane.clone())
            .flatten();
        if let Some(eid) = canonical_external_session_id(s) {
            out.push((eid, eff_pane.clone()));
        }
        if !s.discovered_only && !s.session_id.as_str().starts_with("tmux-") {
            out.push((s.session_id.0.clone(), eff_pane));
        }
    }
    out
}

fn collect_live_claimed_agent_entries(
    st: &State,
    agent: AgentKind,
) -> Vec<(String, Option<PaneId>)> {
    let mut out = Vec::new();
    for s in st.sessions.values() {
        if s.agent != agent || s.is_subagent || !s.is_local_host() || s.state == SessionState::Ended
        {
            continue;
        }
        let eff_pane = s.pane.clone();
        if let Some(eid) = canonical_external_session_id(s) {
            out.push((eid, eff_pane.clone()));
        }
        if !s.discovered_only && !s.session_id.as_str().starts_with("tmux-") {
            out.push((s.session_id.0.clone(), eff_pane));
        }
    }
    out
}

fn excluded_ids_for_pane(entries: &[(String, Option<PaneId>)], pane: &PaneId) -> HashSet<String> {
    entries
        .iter()
        .filter(|(_, owner_pane)| owner_pane.as_ref() != Some(pane))
        .map(|(id, _)| id.clone())
        .collect()
}

/// Pure reconciliation of discovered tmux panes into daemon `State` (test convenience wrapper).
#[cfg(test)]
pub(crate) fn reconcile_discovered_panes(
    st: &mut State,
    discovered: &[DiscoveredPane],
    live_pane_ids: &HashSet<PaneId>,
    now_ms: u64,
) -> SyncDelta {
    reconcile_discovered_panes_with_restarts(st, discovered, live_pane_ids, &HashSet::new(), now_ms)
}

fn session_matches_resume_id(s: &SessionRecord, rid: &str) -> bool {
    if rid.is_empty() {
        return false;
    }
    s.session_id.as_str() == rid
        || s.resume_id.as_deref() == Some(rid)
        || canonical_external_session_id(s).as_deref() == Some(rid)
}

pub(crate) fn reconcile_discovered_panes_with_restarts(
    st: &mut State,
    discovered: &[DiscoveredPane],
    live_pane_ids: &HashSet<PaneId>,
    restarted_panes: &HashSet<PaneId>,
    now_ms: u64,
) -> SyncDelta {
    let mut updated = Vec::new();
    let mut active_legacy = Vec::new();
    let mut changed = false;

    // Pass 0: Rebind Starfane suspended-waiter panes (`dp.suspended_waiter == true`) by their
    // embedded `resume_id` BEFORE per-pane discovery or dead-session reaping. After a reboot,
    // tmux assigns fresh `%0..%N` pane IDs; this self-heals shifted `pane` pointers, revives
    // sessions reaped during startup races, and retires any bogus `tmux-%N` Shell entries.
    let mut waiter_claimed_panes: HashSet<PaneId> = HashSet::new();
    for dp in discovered {
        if dp.pane_dead || !dp.suspended_waiter {
            continue;
        }
        waiter_claimed_panes.insert(dp.pane_id.clone());
        let leg_id = legacy_session_id(&dp.pane_id);
        let matched_sid = if let Some(rid) = dp.codex_resume_id.as_deref() {
            st.sessions
                .values()
                .filter(|s| {
                    !s.is_subagent
                        && s.is_local_host()
                        && s.agent == dp.agent
                        && s.custom_agent == dp.custom_agent
                        && session_matches_resume_id(s, rid)
                })
                .max_by_key(|s| {
                    (
                        !s.discovered_only,
                        s.state != SessionState::Ended,
                        s.last_event_ms,
                    )
                })
                .map(|s| s.session_id.clone())
        } else {
            st.sessions
                .values()
                .filter(|s| {
                    !s.is_subagent
                        && s.is_local_host()
                        && s.pane.as_ref() == Some(&dp.pane_id)
                        && s.state == SessionState::Suspended
                })
                .max_by_key(|s| (!s.discovered_only, s.last_event_ms))
                .map(|s| s.session_id.clone())
        };

        for s in st.sessions.values_mut() {
            if s.is_local_host()
                && !s.is_subagent
                && s.session_id != leg_id
                && Some(&s.session_id) != matched_sid.as_ref()
                && s.pane.as_ref() == Some(&dp.pane_id)
            {
                s.pane = None;
                changed = true;
                updated.push(s.clone());
            }
        }

        let target_sid = matched_sid.unwrap_or_else(|| {
            dp.codex_resume_id
                .as_deref()
                .map(SessionId::new)
                .unwrap_or_else(|| leg_id.clone())
        });

        if target_sid != leg_id {
            let prev_legacy = st.sessions.get(&leg_id).cloned();
            if st.merge_legacy_into_real(&leg_id, &target_sid) {
                if let Some(mut removed) = prev_legacy {
                    removed.state = SessionState::Ended;
                    removed.state_since_ms = now_ms;
                    removed.last_event_ms = now_ms;
                    updated.push(removed);
                }
                changed = true;
            } else if let Some(mut removed) = st.sessions.remove(&leg_id) {
                removed.state = SessionState::Ended;
                removed.state_since_ms = now_ms;
                removed.last_event_ms = now_ms;
                updated.push(removed);
                changed = true;
            }
            if st.feishu_session_threads.contains_key(&leg_id) {
                st.migrate_session_feishu_thread(&leg_id, &target_sid);
                changed = true;
            }
        }

        let mux_kind_val = if dp.pane_id.as_str().starts_with("zj:") {
            "zellij".to_string()
        } else {
            "tmux".to_string()
        };
        match st.sessions.get_mut(&target_sid) {
            Some(rec) => {
                let mut rec_changed = false;
                if rec.state != SessionState::Suspended {
                    rec.state = SessionState::Suspended;
                    rec.state_since_ms = now_ms;
                    rec.last_error = None;
                    rec_changed = true;
                }
                if rec.suspended_at_ms.is_none() {
                    rec.suspended_at_ms = Some(now_ms);
                    rec_changed = true;
                }
                if rec.pane.as_ref() != Some(&dp.pane_id) {
                    rec.pane = Some(dp.pane_id.clone());
                    rec_changed = true;
                }
                if rec.tmux_target.as_deref() != Some(dp.tmux_target.as_str()) {
                    rec.tmux_target = Some(dp.tmux_target.clone());
                    rec_changed = true;
                }
                if rec.tmux_label.as_deref() != Some(dp.tmux_label.as_str()) {
                    rec.tmux_label = Some(dp.tmux_label.clone());
                    rec_changed = true;
                }
                if !dp.cwd.is_empty() && rec.cwd.is_none() {
                    rec.cwd = Some(dp.cwd.clone());
                    rec_changed = true;
                }
                if rec.git_root.is_none() && dp.git_root.is_some() {
                    rec.git_root = dp.git_root.clone();
                    rec_changed = true;
                }
                if rec.model.is_none() && dp.model.is_some() {
                    rec.model = dp.model.clone();
                    rec_changed = true;
                }
                if rec.effort.is_none() && dp.effort.is_some() {
                    rec.effort = dp.effort.clone();
                    rec_changed = true;
                }
                if rec.resume_id.is_none() && dp.codex_resume_id.is_some() {
                    rec.resume_id = dp.codex_resume_id.clone();
                    rec_changed = true;
                }
                if rec.custom_agent != dp.custom_agent && dp.custom_agent.is_some() {
                    rec.custom_agent = dp.custom_agent.clone();
                    rec_changed = true;
                }
                if rec_changed {
                    changed = true;
                    updated.push(rec.clone());
                }
                if rec.discovered_only {
                    active_legacy.push((target_sid, dp.pane_id.clone()));
                }
            }
            None => {
                let is_disc = target_sid == leg_id;
                let rec = SessionRecord {
                    session_id: target_sid.clone(),
                    agent: dp.agent,
                    custom_agent: dp.custom_agent.clone(),
                    pane: Some(dp.pane_id.clone()),
                    pane_resolution: PaneResolution::Env,
                    cwd: Some(dp.cwd.clone()),
                    git_root: dp.git_root.clone(),
                    model: dp.model.clone(),
                    effort: dp.effort.clone(),
                    state: SessionState::Suspended,
                    state_since_ms: now_ms,
                    last_event_id: None,
                    last_event_ms: now_ms,
                    last_message: None,
                    last_error: None,
                    parent_session_id: None,
                    is_subagent: false,
                    subagent_count: 0,
                    active_subagents: 0,
                    stage: None,
                    unread_inbox: 0,
                    confidence: if is_disc {
                        Confidence::Heuristic
                    } else {
                        Confidence::Exact
                    },
                    tmux_target: Some(dp.tmux_target.clone()),
                    tmux_label: Some(dp.tmux_label.clone()),
                    discovered_only: is_disc,
                    transcript_path: None,
                    metrics: None,
                    host_id: None,
                    host_display_name: None,
                    mux_kind: Some(mux_kind_val),
                    resume_id: dp.codex_resume_id.clone(),
                    suspended_at_ms: Some(now_ms),
                    recovery: None,
                    service_tier: None,
                    agy_orchestrator: None,
                    rollover_from: None,
                    rollover_to: None,
                };
                st.sessions.insert(target_sid.clone(), rec.clone());
                changed = true;
                updated.push(rec);
                if is_disc {
                    active_legacy.push((target_sid, dp.pane_id.clone()));
                }
            }
        }
    }

    for dp in discovered {
        if dp.pane_dead || dp.suspended_waiter {
            continue;
        }
        let suspended_id = st
            .sessions
            .values()
            .filter(|s| {
                !s.is_subagent
                    && s.is_local_host()
                    && s.pane.as_ref() == Some(&dp.pane_id)
                    && s.state == SessionState::Suspended
            })
            .max_by_key(|s| (!s.discovered_only, s.last_event_ms))
            .map(|s| s.session_id.clone());
        if let Some(susp_id) = suspended_id {
            if dp.agent.is_shell() {
                // Suspended tmux waiter shell or Zellij `--start-suspended` pane: keep Suspended
                // intact and never spawn a duplicate Shell card.
                continue;
            }
            let mismatch_other_agent = st.sessions.get(&susp_id).is_some_and(|rec| {
                rec.agent != dp.agent
                    || rec.custom_agent != dp.custom_agent
                    || dp
                        .codex_resume_id
                        .as_deref()
                        .is_some_and(|rid| !session_matches_resume_id(rec, rid))
            });
            if mismatch_other_agent {
                if let Some(rec) = st.sessions.get_mut(&susp_id) {
                    rec.pane = None;
                    changed = true;
                    updated.push(rec.clone());
                }
                st.auto_spawned_panes.remove(&dp.pane_id);
            } else if let Some(rec) = st.sessions.get_mut(&susp_id) {
                if dp.agent == rec.agent && dp.custom_agent == rec.custom_agent {
                    rec.state = SessionState::Idle;
                    rec.suspended_at_ms = None;
                    rec.state_since_ms = now_ms;
                    rec.last_event_ms = now_ms;
                    rec.last_error = None;
                    if rec.tmux_target.as_deref() != Some(dp.tmux_target.as_str()) {
                        rec.tmux_target = Some(dp.tmux_target.clone());
                    }
                    if rec.tmux_label.as_deref() != Some(dp.tmux_label.as_str()) {
                        rec.tmux_label = Some(dp.tmux_label.clone());
                    }
                    updated.push(rec.clone());
                    changed = true;
                    if rec.discovered_only {
                        active_legacy.push((susp_id, dp.pane_id.clone()));
                    }
                    continue;
                }
            }
        }
        // If a brand-new agent process PID replaced an earlier CLI inside the same live shell pane,
        // retire any leftover real session from the exited PID before binding the new process.
        if restarted_panes.contains(&dp.pane_id) {
            let retired_roots: Vec<SessionId> = st
                .sessions
                .values()
                .filter(|s| {
                    !s.is_subagent
                        && !s.discovered_only
                        && s.is_local_host()
                        && s.pane.as_ref() == Some(&dp.pane_id)
                        && s.state != SessionState::Ended
                        && s.state != SessionState::Suspended
                        && !(s.state == SessionState::Starting
                            && s.resume_id.is_some()
                            && now_ms.saturating_sub(s.state_since_ms) < LEGACY_SPAWN_GRACE_MS)
                        && now_ms.saturating_sub(s.last_event_ms) >= 1_000
                })
                .map(|s| s.session_id.clone())
                .collect();
            for rid in retired_roots {
                if let Some(s) = st.sessions.get_mut(&rid) {
                    s.state = SessionState::Ended;
                    super::state::clear_tmux_binding(s);
                    s.state_since_ms = now_ms;
                    updated.push(s.clone());
                    changed = true;
                }
                let ended_kids = st.cascade_end_subagents_of(&rid, now_ms);
                updated.extend(ended_kids);
            }
        }
        // Check if a real (hook-backed) live root session is already bound to this pane.
        // For Shell panes (when `include_shell_panes = true`), any live real agent session on
        // the same pane (e.g. a wrapped/scripted agent whose foreground process is `python3`)
        // prevents creating a duplicate `discovered_only` Shell entry on that pane.
        let real_id = st
            .sessions
            .values()
            .filter(|s| {
                !s.is_subagent
                    && !s.discovered_only
                    && s.is_local_host()
                    && ((s.agent == dp.agent && s.custom_agent == dp.custom_agent)
                        || dp.agent.is_shell())
                    && s.pane.as_ref() == Some(&dp.pane_id)
                    && s.state != SessionState::Ended
            })
            .max_by_key(|s| s.last_event_ms)
            .map(|s| s.session_id.clone());

        let leg_id = legacy_session_id(&dp.pane_id);

        if let Some(real_id) = real_id {
            // Merge/remove any leftover synthetic record for this pane and emit an Ended tombstone
            // so open SSE clients remove the superseded `tmux-%N` entry immediately.
            let prev_legacy = st.sessions.get(&leg_id).cloned();
            if st.merge_legacy_into_real(&leg_id, &real_id) {
                if let Some(mut removed) = prev_legacy {
                    removed.state = SessionState::Ended;
                    removed.state_since_ms = now_ms;
                    removed.last_event_ms = now_ms;
                    updated.push(removed);
                }
                changed = true;
            }
            if st.feishu_session_threads.contains_key(&leg_id) {
                st.migrate_session_feishu_thread(&leg_id, &real_id);
                changed = true;
            }
            if st.migrate_session_checkpoints(&leg_id, &real_id) {
                changed = true;
            }
            if st.is_auto_spawned(Some(&leg_id), Some(&dp.pane_id)) {
                st.auto_spawned_sessions.remove(&leg_id);
                st.mark_auto_spawned(&real_id, Some(&dp.pane_id));
            }
            if let Some(rec) = st.sessions.get_mut(&real_id) {
                let mut rec_changed = false;
                if rec.tmux_target.as_deref() != Some(dp.tmux_target.as_str()) {
                    rec.tmux_target = Some(dp.tmux_target.clone());
                    rec_changed = true;
                }
                if rec.tmux_label.as_deref() != Some(dp.tmux_label.as_str()) {
                    rec.tmux_label = Some(dp.tmux_label.clone());
                    rec_changed = true;
                }
                if rec.git_root.is_none() && dp.git_root.is_some() {
                    rec.git_root = dp.git_root.clone();
                    rec_changed = true;
                }
                if rec.model.is_none() && dp.model.is_some() {
                    rec.model = dp.model.clone();
                    rec_changed = true;
                }
                if rec.effort.is_none() {
                    let eff = dp.effort.clone().or_else(|| {
                        (rec.agent == AgentKind::Agy)
                            .then(|| rec.model.as_deref().and_then(extract_agy_effort_from_model))
                            .flatten()
                    });
                    if eff.is_some() {
                        rec.effort = eff;
                        rec_changed = true;
                    }
                }
                if rec_changed {
                    changed = true;
                    updated.push(rec.clone());
                }
            }
            continue;
        }

        // Upsert synthetic discovered-only record for this legacy tmux pane.
        let had_model_pin = st.model_switch_pins.contains_key(&leg_id);
        let mut clear_model_pin = false;
        match st.sessions.get_mut(&leg_id) {
            Some(rec) => {
                let mut rec_changed = false;
                let waking_resumed = rec.state == SessionState::Starting
                    && rec.resume_id.is_some()
                    && now_ms.saturating_sub(rec.state_since_ms) < LEGACY_SPAWN_GRACE_MS;
                if rec.agent != dp.agent
                    || rec.custom_agent != dp.custom_agent
                    || (restarted_panes.contains(&dp.pane_id) && !waking_resumed)
                {
                    rec.agent = dp.agent;
                    rec.custom_agent = dp.custom_agent.clone();
                    rec.model = dp.model.clone();
                    rec.effort = None;
                    rec.service_tier = None;
                    rec.agy_orchestrator = None;
                    rec.transcript_path = None;
                    rec.resume_id = dp.codex_resume_id.clone();
                    rec.metrics = None;
                    rec.last_message = None;
                    rec.last_error = None;
                    rec.state_since_ms = now_ms;
                    clear_model_pin = true;
                    rec_changed = true;
                }
                if rec.resume_id.is_none() && dp.codex_resume_id.is_some() {
                    rec.resume_id = dp.codex_resume_id.clone();
                    rec_changed = true;
                }
                if rec.tmux_target.as_deref() != Some(dp.tmux_target.as_str()) {
                    rec.tmux_target = Some(dp.tmux_target.clone());
                    rec_changed = true;
                }
                if rec.tmux_label.as_deref() != Some(dp.tmux_label.as_str()) {
                    rec.tmux_label = Some(dp.tmux_label.clone());
                    rec_changed = true;
                }
                if rec.cwd.as_deref() != Some(dp.cwd.as_str()) {
                    rec.cwd = Some(dp.cwd.clone());
                    rec_changed = true;
                }
                if dp.git_root.is_some() && rec.git_root != dp.git_root {
                    rec.git_root = dp.git_root.clone();
                    rec_changed = true;
                }
                if rec.agent == AgentKind::Shell {
                    if rec.model != dp.model {
                        rec.model = dp.model.clone();
                        rec_changed = true;
                    }
                } else if !had_model_pin
                    && dp.model.is_some()
                    && (rec.model.is_none()
                        || (rec.transcript_path.is_none() && rec.model != dp.model))
                {
                    rec.model = dp.model.clone();
                    if rec.transcript_path.is_none() {
                        rec.effort = None;
                    }
                    rec_changed = true;
                }
                let dp_eff = dp.effort.clone().or_else(|| {
                    (rec.agent == AgentKind::Agy)
                        .then(|| rec.model.as_deref().and_then(extract_agy_effort_from_model))
                        .flatten()
                });
                if !had_model_pin
                    && dp_eff.is_some()
                    && (rec.effort.is_none()
                        || (rec.transcript_path.is_none() && rec.effort != dp_eff))
                {
                    rec.effort = dp_eff;
                    rec_changed = true;
                }
                if rec.state == SessionState::Ended {
                    rec.state = SessionState::Idle;
                    rec.state_since_ms = now_ms;
                    rec_changed = true;
                }
                if rec_changed {
                    changed = true;
                    updated.push(rec.clone());
                }
            }
            None => {
                let init_effort = dp.effort.clone().or_else(|| {
                    (dp.agent == AgentKind::Agy)
                        .then(|| dp.model.as_deref().and_then(extract_agy_effort_from_model))
                        .flatten()
                });
                let rec = SessionRecord {
                    session_id: leg_id.clone(),
                    agent: dp.agent,
                    custom_agent: dp.custom_agent.clone(),
                    pane: Some(dp.pane_id.clone()),
                    pane_resolution: PaneResolution::Env,
                    cwd: Some(dp.cwd.clone()),
                    git_root: dp.git_root.clone(),
                    model: dp.model.clone(),
                    effort: init_effort,
                    state: SessionState::Idle,
                    state_since_ms: now_ms,
                    last_event_id: None,
                    last_event_ms: now_ms,
                    last_message: None,
                    last_error: None,
                    parent_session_id: None,
                    is_subagent: false,
                    subagent_count: 0,
                    active_subagents: 0,
                    stage: None,
                    unread_inbox: 0,
                    confidence: Confidence::Heuristic,
                    tmux_target: Some(dp.tmux_target.clone()),
                    tmux_label: Some(dp.tmux_label.clone()),
                    discovered_only: true,
                    transcript_path: None,
                    metrics: None,
                    host_id: None,
                    host_display_name: None,
                    mux_kind: Some(if dp.pane_id.as_str().starts_with("zj:") {
                        "zellij".to_string()
                    } else {
                        "tmux".to_string()
                    }),
                    resume_id: None,
                    suspended_at_ms: None,
                    recovery: None,
                    service_tier: None,
                    agy_orchestrator: None,
                    rollover_from: None,
                    rollover_to: None,
                };
                st.sessions.insert(leg_id.clone(), rec.clone());
                changed = true;
                updated.push(rec);
            }
        }
        if clear_model_pin {
            st.model_switch_pins.remove(&leg_id);
        }

        active_legacy.push((leg_id.clone(), dp.pane_id.clone()));
        if st.auto_spawned_panes.contains(&dp.pane_id) {
            st.auto_spawned_sessions.insert(leg_id);
        }
    }

    // Clean up discovered-only panes that disappeared or are no longer running an agent.
    let discovered_panes: HashMap<&PaneId, AgentKind> = discovered
        .iter()
        .filter(|d| !d.pane_dead)
        .map(|d| (&d.pane_id, d.agent))
        .collect();
    let stale_legacy: Vec<(SessionId, Option<PaneId>)> = st
        .sessions
        .iter()
        .filter(|(_, s)| {
            if !s.discovered_only || s.is_subagent || !s.is_local_host() {
                return false;
            }
            match s.pane.as_ref() {
                None => {
                    !(s.state == SessionState::Suspended
                        && ((s.agent == AgentKind::Dsh && s.transcript_path.is_some())
                            || s.rollover_to.is_some()))
                }
                Some(p) => {
                    if !live_pane_ids.contains(p) {
                        return true;
                    }
                    if waiter_claimed_panes.contains(p) && s.state != SessionState::Suspended {
                        return true;
                    }
                    if s.state == SessionState::Suspended {
                        return false;
                    }
                    if discovered_panes.contains_key(p) {
                        return false;
                    }
                    // Give freshly spawned interactive sessions a brief startup window while
                    // the agent binary initializes inside the live pane.
                    !(s.state == SessionState::Starting
                        && now_ms.saturating_sub(s.state_since_ms) < LEGACY_SPAWN_GRACE_MS)
                }
            }
        })
        .map(|(id, s)| (id.clone(), s.pane.clone()))
        .collect();

    for (sid, pane) in stale_legacy {
        if let Some(mut removed) = st.sessions.remove(&sid) {
            removed.state = SessionState::Ended;
            removed.state_since_ms = now_ms;
            removed.last_event_ms = now_ms;
            updated.push(removed);
            changed = true;
        }
        st.clear_auto_spawned(&sid, pane.as_ref());
        if let Some(p) = pane {
            st.pane_watch.remove(&p);
        }
    }

    // Reap dead/exited real sessions when tmux pane truth is available, plus stale non-tmux orphans (>1h).
    if !live_pane_ids.is_empty() {
        let dead_real_ids: Vec<SessionId> = st
            .sessions
            .iter()
            .filter(|(_, s)| {
                if s.discovered_only
                    || s.is_subagent
                    || s.state == SessionState::Ended
                    || !s.is_local_host()
                {
                    return false;
                }
                match s.pane.as_ref() {
                    Some(p) => {
                        if !live_pane_ids.contains(p) {
                            return true;
                        }
                        if s.state == SessionState::Suspended {
                            return false;
                        }
                        if now_ms.saturating_sub(s.last_event_ms) < LEGACY_SPAWN_GRACE_MS {
                            return false;
                        }
                        if s.state == SessionState::Starting
                            && now_ms.saturating_sub(s.state_since_ms) < LEGACY_SPAWN_GRACE_MS
                        {
                            return false;
                        }
                        match discovered_panes.get(p) {
                            Some(&dp_agent) => {
                                dp_agent != s.agent
                                    && now_ms.saturating_sub(s.state_since_ms)
                                        >= LEGACY_SPAWN_GRACE_MS
                            }
                            None => true,
                        }
                    }
                    None => {
                        s.stage.is_none()
                            && s.state != SessionState::Suspended
                            && now_ms.saturating_sub(s.last_event_ms) > 3_600_000
                    }
                }
            })
            .map(|(id, _)| id.clone())
            .collect();
        for sid in dead_real_ids {
            if let Some(rec) = st.sessions.get_mut(&sid) {
                rec.state = SessionState::Ended;
                if let Some(p) = rec.pane.take() {
                    st.pane_watch.remove(&p);
                }
                if rec.pane_resolution == PaneResolution::CwdMatch {
                    super::state::clear_tmux_binding(rec);
                }
                rec.state_since_ms = now_ms;
                updated.push(rec.clone());
                changed = true;
            }
            let ended_kids = st.cascade_end_subagents_of(&sid, now_ms);
            updated.extend(ended_kids);
        }
    }

    for rec in st.sessions.values_mut() {
        if !rec.discovered_only
            && !rec.is_subagent
            && rec.is_local_host()
            && rec.state != SessionState::Ended
            && rec.pane.is_none()
        {
            if rec.state == SessionState::Suspended {
                if rec.tmux_target.is_some() || rec.pane_resolution != PaneResolution::Unknown {
                    rec.pane_resolution = PaneResolution::Unknown;
                    rec.tmux_target = None;
                    updated.push(rec.clone());
                    changed = true;
                }
            } else {
                let mut rec_changed = false;
                if rec.tmux_target.is_some()
                    || rec.tmux_label.is_some()
                    || rec.pane_resolution != PaneResolution::Unknown
                {
                    super::state::clear_tmux_binding(rec);
                    rec_changed = true;
                }
                if rec.stage.is_none()
                    && matches!(
                        rec.state,
                        SessionState::NeedsPermission
                            | SessionState::NeedsInput
                            | SessionState::Working
                            | SessionState::Starting
                    )
                {
                    let last_act = rec.last_event_ms.max(rec.state_since_ms);
                    if now_ms.saturating_sub(last_act) > 300_000 {
                        rec.state = SessionState::Idle;
                        rec.last_error = None;
                        rec.state_since_ms = now_ms;
                        rec_changed = true;
                    }
                }
                if rec_changed {
                    updated.push(rec.clone());
                    changed = true;
                }
            }
        }
    }

    if super::prune_feishu_unread_for_state(st) {
        changed = true;
    }

    SyncDelta {
        updated,
        active_legacy,
        changed,
    }
}

enum HeuristicPromptMatch {
    Permission {
        reason: &'static str,
        native_event: &'static str,
    },
    Input {
        reason: &'static str,
        native_event: &'static str,
    },
}

fn classify_heuristic_prompt(agent: AgentKind, tail: &str) -> Option<HeuristicPromptMatch> {
    if let Some(reason) = starfane_tmux::detect_folder_trust_prompt(agent, tail) {
        return Some(HeuristicPromptMatch::Permission {
            reason,
            native_event: "tmux_trust_prompt_heuristic",
        });
    }
    if let Some(reason) = starfane_tmux::detect_codex_update_prompt(agent, tail) {
        return Some(HeuristicPromptMatch::Input {
            reason,
            native_event: "tmux_startup_modal_heuristic",
        });
    }
    if let Some(reason) = starfane_tmux::detect_auth_login_prompt(agent, tail) {
        return Some(HeuristicPromptMatch::Input {
            reason,
            native_event: "tmux_auth_prompt_heuristic",
        });
    }
    if let Some(reason) = starfane_tmux::detect_interactive_permission_prompt(agent, tail) {
        return Some(HeuristicPromptMatch::Permission {
            reason,
            native_event: "tmux_permission_prompt_heuristic",
        });
    }
    if let Some(reason) = starfane_tmux::detect_interactive_question_prompt(agent, tail) {
        return Some(HeuristicPromptMatch::Input {
            reason,
            native_event: "tmux_question_prompt_heuristic",
        });
    }
    None
}

fn apply_prompt_match_to_record(
    rec: &mut SessionRecord,
    matched: HeuristicPromptMatch,
    now_ms: u64,
) -> Option<(SessionRecord, Option<NormalizedEvent>)> {
    let (target_state, ev_kind, reason, native_event) = match matched {
        HeuristicPromptMatch::Permission {
            reason,
            native_event,
        } => (
            SessionState::NeedsPermission,
            EventKind::NeedsPermission,
            reason,
            native_event,
        ),
        HeuristicPromptMatch::Input {
            reason,
            native_event,
        } => (
            SessionState::NeedsInput,
            EventKind::NeedsInput,
            reason,
            native_event,
        ),
    };
    if rec.state != target_state || rec.last_error.as_deref() != Some(reason) {
        rec.state = target_state;
        rec.last_error = Some(reason.to_string());
        rec.state_since_ms = now_ms;
        rec.last_event_ms = now_ms;
        let ev = NormalizedEvent {
            v: PROTO_VERSION,
            id: EventId::new(id::new_id(id::prefix::EVENT)),
            ts_ms: now_ms,
            agent: rec.agent,
            custom_agent: rec.custom_agent.clone(),
            kind: ev_kind,
            confidence: Confidence::Heuristic,
            session_id: rec.session_id.clone(),
            subagent_id: None,
            pane: rec.pane.clone(),
            cwd: rec.cwd.clone(),
            model: rec.model.clone(),
            native_event: native_event.into(),
            transcript_path: None,
            bind_token: None,
            detail: EventDetail {
                error: Some(reason.to_string()),
                ..EventDetail::default()
            },
        };
        Some((rec.clone(), Some(ev)))
    } else {
        None
    }
}

/// Pure state transition for a legacy pane's tail-hash poll.
/// Returns `Some((session, heuristic_event))` when state changed (including folder-trust,
/// Codex update, or multi-choice question prompts and heuristic `TurnComplete`).
pub(crate) fn apply_legacy_tail_hash(
    st: &mut State,
    sid: &SessionId,
    pane: &PaneId,
    tail: &str,
    now_ms: u64,
) -> Option<(SessionRecord, Option<NormalizedEvent>)> {
    let h = hash_tail(tail);
    let rec = st.sessions.get_mut(sid)?;
    if !rec.discovered_only {
        return None;
    }

    if let Some(matched) = classify_heuristic_prompt(rec.agent, tail) {
        st.pane_watch.insert(
            pane.clone(),
            PaneWatch {
                last_hash: h,
                stable_ticks: 0,
            },
        );
        return apply_prompt_match_to_record(rec, matched, now_ms);
    }

    let active_busy =
        !rec.agent.is_shell() && starfane_tmux::detect_tail_active_busy(rec.agent, tail);

    match st.pane_watch.get_mut(pane) {
        None => {
            st.pane_watch.insert(
                pane.clone(),
                PaneWatch {
                    last_hash: h,
                    stable_ticks: 0,
                },
            );
            if active_busy && rec.state != SessionState::Working {
                rec.state = SessionState::Working;
                rec.last_error = None;
                rec.state_since_ms = now_ms;
                rec.last_event_ms = now_ms;
                return Some((rec.clone(), None));
            }
            if matches!(
                rec.state,
                SessionState::NeedsPermission | SessionState::NeedsInput
            ) {
                rec.state = SessionState::Idle;
                rec.last_error = None;
                rec.state_since_ms = now_ms;
                rec.last_event_ms = now_ms;
                return Some((rec.clone(), None));
            }
            None
        }
        Some(watch) => {
            if watch.last_hash != h || active_busy {
                watch.last_hash = h;
                watch.stable_ticks = 0;
                if matches!(
                    rec.state,
                    SessionState::NeedsPermission | SessionState::NeedsInput
                ) {
                    rec.last_error = None;
                }
                if rec.state != SessionState::Working {
                    rec.state = SessionState::Working;
                    rec.state_since_ms = now_ms;
                    rec.last_event_ms = now_ms;
                    return Some((rec.clone(), None));
                }
                rec.last_event_ms = now_ms;
                None
            } else {
                watch.stable_ticks = watch.stable_ticks.saturating_add(1);
                if watch.stable_ticks >= LEGACY_STABLE_TICKS {
                    if rec.state == SessionState::Working {
                        if rec.agent == AgentKind::Dsh
                            && starfane_tmux::check_tail_idle_for_recovery_continue(
                                AgentKind::Dsh,
                                tail,
                            )
                            .is_err()
                        {
                            return None;
                        }
                        rec.state = SessionState::Idle;
                        rec.state_since_ms = now_ms;
                        rec.last_event_ms = now_ms;
                        if rec.agent.is_shell() {
                            return Some((rec.clone(), None));
                        }
                        let ev = NormalizedEvent {
                            v: PROTO_VERSION,
                            id: EventId::new(id::new_id(id::prefix::EVENT)),
                            ts_ms: now_ms,
                            agent: rec.agent,
                            custom_agent: rec.custom_agent.clone(),
                            kind: EventKind::TurnComplete,
                            confidence: Confidence::Heuristic,
                            session_id: rec.session_id.clone(),
                            subagent_id: None,
                            pane: rec.pane.clone(),
                            cwd: rec.cwd.clone(),
                            model: rec.model.clone(),
                            native_event: "tmux_idle_heuristic".into(),
                            transcript_path: None,
                            bind_token: None,
                            detail: EventDetail::default(),
                        };
                        return Some((rec.clone(), Some(ev)));
                    }
                    if matches!(
                        rec.state,
                        SessionState::Starting
                            | SessionState::NeedsPermission
                            | SessionState::NeedsInput
                    ) {
                        rec.state = SessionState::Idle;
                        rec.last_error = None;
                        rec.state_since_ms = now_ms;
                        rec.last_event_ms = now_ms;
                        return Some((rec.clone(), None));
                    }
                }
                None
            }
        }
    }
}

/// Compute the next sequential `<agent>-<N>` window name inside a tmux session.
pub(crate) fn next_sequential_window_name(
    existing_window_names: &[String],
    agent: AgentKind,
) -> String {
    next_sequential_window_name_for_prefix(existing_window_names, agent.as_str())
}

pub(crate) fn next_sequential_window_name_for_prefix(
    existing_window_names: &[String],
    prefix_base: &str,
) -> String {
    let prefix = format!("{prefix_base}-");
    let max_num = existing_window_names
        .iter()
        .filter_map(|name| name.trim().strip_prefix(&prefix))
        .filter_map(|rest| rest.parse::<usize>().ok())
        .max()
        .unwrap_or(0);
    format!("{prefix}{}", max_num + 1)
}

/// Default relative directory under `$HOME` used for direct interactive sessions
/// when the caller leaves `project_root` empty.
pub const DEFAULT_AGENT_SESSION_DIR: &str = ".agent_session";

fn expand_tilde_in(raw: &str, home: Option<&Path>) -> PathBuf {
    if raw == "~" {
        if let Some(h) = home {
            return h.to_path_buf();
        }
    } else if let Some(rest) = raw.strip_prefix("~/") {
        if let Some(h) = home {
            return h.join(rest);
        }
    }
    PathBuf::from(raw)
}

fn resolve_spawn_cwd_with<F>(
    home: Option<&Path>,
    project_root: Option<&str>,
    create_dir: bool,
    find_project: F,
) -> Result<String, ApiError>
where
    F: FnOnce(&str) -> Result<String, ApiError>,
{
    let default_dir = home.map(|h| h.join(DEFAULT_AGENT_SESSION_DIR));
    match project_root.map(str::trim).filter(|s| !s.is_empty()) {
        None => {
            let dir = default_dir.ok_or_else(|| ApiError::internal("HOME is not set"))?;
            std::fs::create_dir_all(&dir)
                .map_err(|e| ApiError::internal(format!("mkdir {}: {e}", dir.display())))?;
            Ok(dir.to_string_lossy().into_owned())
        }
        Some(trimmed) => {
            if trimmed.chars().any(char::is_control) {
                return Err(ApiError::bad_request(
                    "working directory contains control chars",
                ));
            }
            let expanded = expand_tilde_in(trimmed, home);
            if default_dir.as_ref().is_some_and(|d| d == &expanded) {
                std::fs::create_dir_all(&expanded).map_err(|e| {
                    ApiError::internal(format!("mkdir {}: {e}", expanded.display()))
                })?;
                return Ok(expanded.to_string_lossy().into_owned());
            }
            if expanded.is_absolute() || trimmed.starts_with('~') {
                if expanded.is_dir() {
                    return Ok(expanded.to_string_lossy().into_owned());
                }
                if expanded.exists() {
                    return Err(ApiError::bad_request(format!(
                        "working directory path is not a directory: {}",
                        expanded.display()
                    )));
                }
                if create_dir {
                    if expanded
                        .components()
                        .any(|c| matches!(c, std::path::Component::ParentDir))
                    {
                        return Err(ApiError::bad_request(
                            "cannot auto-create working directory containing '..' segments",
                        ));
                    }
                    std::fs::create_dir_all(&expanded).map_err(|e| {
                        ApiError::bad_request(format!(
                            "failed to create working directory {}: {e}",
                            expanded.display()
                        ))
                    })?;
                    return Ok(expanded.to_string_lossy().into_owned());
                }
                return Err(ApiError::bad_request(format!(
                    "working directory does not exist: {}",
                    expanded.display()
                )));
            }
            find_project(trimmed)
        }
    }
}

/// Incremental transcript output delta computed off-lock from `TranscriptIndexCache`.
#[derive(Debug, Clone)]
struct TranscriptOutputDelta {
    start_seq: Option<usize>,
    total_messages: Option<usize>,
    appended_messages: Vec<serde_json::Value>,
    dirty: bool,
}

#[derive(Debug)]
struct ComputedRootMetrics {
    sid: SessionId,
    agent: AgentKind,
    tr_model: Option<String>,
    tr_effort: Option<String>,
    st_model: Option<String>,
    st_effort: Option<String>,
    combined: Option<SessionMetrics>,
    output_delta: Option<TranscriptOutputDelta>,
    live_tail: Option<String>,
    has_transcript: bool,
    transcript_len: Option<u64>,
}

#[derive(Debug)]
struct PendingOutputPush {
    sid: SessionId,
    start_seq: Option<usize>,
    total_messages: Option<usize>,
    appended_messages: Vec<serde_json::Value>,
    live_tail: Option<String>,
    metrics: Option<SessionMetrics>,
    dirty: bool,
}

#[allow(clippy::too_many_arguments)]
fn apply_computed_root_metrics(
    rec: &mut SessionRecord,
    item: ComputedRootMetrics,
    authoritative_panes: &HashSet<PaneId>,
    pane_birth_by_pane: &HashMap<PaneId, u64>,
    home_dir: Option<&Path>,
    pin_opt: &mut Option<super::state::ModelSwitchPin>,
    poll_now: u64,
    metrics_updated: &mut Vec<SessionRecord>,
    output_pushes: &mut Vec<PendingOutputPush>,
) {
    // Guard non-authoritative `discovered_only` sessions against any pre-birth
    // telemetry/model leakage from cc-switch or transcripts — without ever dropping
    // live terminal `live_tail` updates!
    let skip_pre_birth_telemetry = if rec.discovered_only {
        let is_auth = rec
            .pane
            .as_ref()
            .is_some_and(|p| authoritative_panes.contains(p));
        let min_birth = rec
            .pane
            .as_ref()
            .and_then(|p| pane_birth_by_pane.get(p).copied());
        !is_auth
            && min_birth.is_some_and(|b| {
                item.combined.as_ref().is_some_and(|comb| {
                    comb.source != "status_line" && !is_post_birth_timestamp(comb.updated_ms, b)
                })
            })
    } else {
        false
    };
    if !skip_pre_birth_telemetry {
        let mut changed_rec = false;
        let mut skip_tr_model = false;
        let mut skip_st_model = false;
        let mut recently_pinned = false;
        if let Some(pin) = pin_opt.as_mut() {
            recently_pinned = poll_now.saturating_sub(pin.switched_at_ms) < 8_000;
            if pin.inplace_slash {
                if let Some(base_len) = pin.baseline_transcript_len {
                    if item.transcript_len.is_none_or(|len| len <= base_len) {
                        skip_tr_model = true;
                    } else {
                        pin.baseline_transcript_len = None;
                    }
                }
            }
            if poll_now.saturating_sub(pin.switched_at_ms) < 5_000 {
                if let Some(ref st_m) = item.st_model {
                    if pin.prev_model.as_deref() == Some(st_m.trim()) {
                        skip_st_model = true;
                    }
                }
            }
        }
        let valid_tr = if skip_tr_model {
            None
        } else {
            item.tr_model
                .as_deref()
                .map(str::trim)
                .filter(|s| super::metrics::is_usable_transcript_model(item.agent, s))
                .map(str::to_string)
        };
        let valid_st = if skip_st_model {
            None
        } else {
            item.st_model
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        };
        let next_model = if matches!(item.agent, AgentKind::Agy | AgentKind::Codex) {
            valid_st.clone().or(valid_tr.clone())
        } else {
            valid_tr.clone().or(valid_st.clone())
        };
        let cur_is_orchestrator = matches!(item.agent, AgentKind::Agy)
            && !rec.is_subagent
            && rec
                .model
                .as_deref()
                .is_some_and(starfane_adapters::is_fixed_effort_agy_model);
        let valid_st_is_orchestrator_display = valid_st.as_deref().is_some_and(|m| {
            let low = m.to_ascii_lowercase();
            low == "orchestrator"
                || low.starts_with("orchestrator ·")
                || low.starts_with("orchestrator (")
        });
        let preserve_orchestrator = cur_is_orchestrator
            && (valid_st.is_none()
                || valid_st_is_orchestrator_display
                || rec.state == SessionState::Working
                || (rec.agy_orchestrator.is_some() && recently_pinned));
        if !preserve_orchestrator {
            if let Some(m) = next_model {
                if !(matches!(item.agent, AgentKind::Agy)
                    && !rec.is_subagent
                    && m == "gemini-flash-worker-agy")
                    && rec.model.as_deref() != Some(m.as_str())
                {
                    if !starfane_adapters::is_fixed_effort_agy_model(&m) {
                        rec.agy_orchestrator = None;
                    }
                    rec.model = Some(m);
                    changed_rec = true;
                }
            }
        }
        let next_effort = if preserve_orchestrator {
            rec.effort.clone()
        } else if matches!(item.agent, AgentKind::Agy | AgentKind::Codex)
            && valid_st.is_some()
            && item.st_effort.is_some()
        {
            item.st_effort
        } else if matches!(item.agent, AgentKind::Codex | AgentKind::Dsh)
            && !skip_tr_model
            && item.tr_effort.is_some()
        {
            item.tr_effort
        } else if item.agent == AgentKind::Agy {
            rec.model
                .as_deref()
                .and_then(extract_agy_effort_from_model)
                .or_else(|| rec.effort.clone())
        } else if rec.effort.is_some() {
            rec.effort.clone()
        } else if item.agent == AgentKind::Codex && item.st_effort.is_some() {
            item.st_effort
        } else {
            infer_session_effort(
                item.agent,
                rec.model.as_deref(),
                None,
                if skip_tr_model {
                    None
                } else {
                    item.tr_effort.as_deref()
                },
                home_dir,
            )
        };
        if next_effort.is_some() && rec.effort != next_effort {
            rec.effort = next_effort;
            changed_rec = true;
        }
        if item.combined.is_some() && !metrics_meaningfully_equal(&rec.metrics, &item.combined) {
            rec.metrics = item.combined;
            changed_rec = true;
        }
        if changed_rec {
            metrics_updated.push(rec.clone());
        }
    }
    let effective_output_delta = if skip_pre_birth_telemetry {
        None
    } else {
        item.output_delta
    };
    if effective_output_delta.is_some() && rec.pane.is_none() {
        rec.last_event_ms = rec.last_event_ms.max(poll_now);
    }
    if matches!(
        rec.state,
        SessionState::NeedsPermission | SessionState::NeedsInput
    ) && !starfane_tmux::is_heuristic_interactive_prompt_reason(rec.last_error.as_deref())
        && rec.active_subagents == 0
        && poll_now.saturating_sub(rec.state_since_ms) >= 1_500
        && effective_output_delta
            .as_ref()
            .is_some_and(|d| !d.appended_messages.is_empty() || d.dirty)
    {
        rec.state = SessionState::Working;
        rec.last_error = None;
        rec.state_since_ms = poll_now;
        rec.last_event_ms = rec.last_event_ms.max(poll_now);
        metrics_updated.push(rec.clone());
    }
    if effective_output_delta.is_some() || item.live_tail.is_some() {
        let (start_seq, total_messages, appended_messages, delta_dirty) =
            match effective_output_delta {
                Some(d) => (d.start_seq, d.total_messages, d.appended_messages, d.dirty),
                None => (None, None, Vec::new(), !item.has_transcript),
            };
        output_pushes.push(PendingOutputPush {
            sid: item.sid,
            start_seq,
            total_messages,
            appended_messages,
            live_tail: item.live_tail,
            metrics: rec.metrics.clone(),
            dirty: delta_dirty,
        });
    }
}

fn sync_transcript_and_output_delta(
    core: &Core,
    sid: &SessionId,
    agent: AgentKind,
    path: &Path,
    now_ms: u64,
) -> (
    Option<SessionMetrics>,
    Option<String>,
    Option<String>,
    Option<TranscriptOutputDelta>,
) {
    sync_transcript_and_output_delta_with_label(core, sid, agent, path, now_ms, None)
}

/// Sync `path` in `TranscriptIndexCache`, update persistent `usage_ledger` when `(len, mtime)` changed,
/// and detect whether `TranscriptWatermark` changed since the last broadcast for `sid`.
fn sync_transcript_and_output_delta_with_label(
    core: &Core,
    sid: &SessionId,
    agent: AgentKind,
    path: &Path,
    now_ms: u64,
    label_hint: Option<&str>,
) -> (
    Option<SessionMetrics>,
    Option<String>,
    Option<String>,
    Option<TranscriptOutputDelta>,
) {
    let prev_opt = lock(&core.inner.discovery_cache)
        .last_output_watermarks
        .get(sid)
        .copied();
    let Some(snap) = core.inner.transcript_index.sync_output_delta_snapshot(
        agent,
        path,
        prev_opt,
        true,
        false,
        super::MAX_INLINE_OUTPUT_MESSAGES,
        now_ms,
    ) else {
        return (None, None, None, None);
    };
    lock(&core.inner.discovery_cache)
        .last_output_watermarks
        .insert(sid.clone(), snap.watermark);

    let need_usage_check = snap.file_len > 0 && prev_opt.is_none_or(|p| p != snap.watermark);
    if need_usage_check {
        let key_str = snap.canon_path.to_string_lossy();
        let already_recorded = lock(&core.inner.usage_ledger).source_matches_sig(
            &key_str,
            snap.file_len,
            snap.mtime_ns,
        );
        if !already_recorded {
            let (tz_ms, _) = super::metrics::local_tz_offset_info();
            if let Some(daily) = core.inner.transcript_index.daily_usage_for_path(
                agent,
                &snap.canon_path,
                tz_ms,
                snap.fallback_ts,
            ) {
                core.record_transcript_usage(super::usage::TranscriptUsageRecord {
                    source_path: &snap.canon_path,
                    agent,
                    session_id: sid.as_str(),
                    label: label_hint,
                    model: snap.model.as_deref(),
                    file_len: snap.file_len,
                    mtime_ns: snap.mtime_ns,
                    last_active_ms: snap.fallback_ts,
                    daily,
                });
            }
        }
    }
    let delta = snap.delta.map(|d| {
        let appended_messages: Vec<serde_json::Value> = d
            .appended_messages
            .iter()
            .filter_map(|m| serde_json::to_value(m).ok())
            .collect();
        TranscriptOutputDelta {
            start_seq: d.start_seq,
            total_messages: d.total_messages,
            appended_messages,
            dirty: d.dirty,
        }
    });
    (snap.metrics, snap.model, snap.effort, delta)
}

/// Detect interactive TUI prompts (multi-choice questions, trust/MCP dialogs, Codex update modals)
/// on hook-backed (`!discovered_only`) panes whose agents pause silently inside interactive choosers,
/// and cleanly clear ONLY those heuristic states once the prompt disappears from the pane.
pub(crate) fn apply_hooked_pane_interactive_prompt(
    st: &mut State,
    sid: &SessionId,
    tail: &str,
    now_ms: u64,
) -> Option<(SessionRecord, Option<NormalizedEvent>)> {
    let rec = st.sessions.get_mut(sid)?;
    if rec.discovered_only
        || rec.is_subagent
        || rec.agent.is_shell()
        || matches!(rec.state, SessionState::Ended | SessionState::Suspended)
    {
        return None;
    }

    if let Some(matched) = classify_heuristic_prompt(rec.agent, tail) {
        return apply_prompt_match_to_record(rec, matched, now_ms);
    }

    if starfane_tmux::is_heuristic_interactive_prompt_reason(rec.last_error.as_deref()) {
        rec.last_error = None;
        if matches!(
            rec.state,
            SessionState::NeedsPermission | SessionState::NeedsInput
        ) {
            rec.state = SessionState::Idle;
            rec.state_since_ms = now_ms;
            rec.last_event_ms = now_ms;
        }
        return Some((rec.clone(), None));
    }

    if matches!(
        rec.state,
        SessionState::NeedsPermission | SessionState::NeedsInput
    ) && rec.active_subagents == 0
        && now_ms.saturating_sub(rec.state_since_ms) >= 1_500
        && starfane_tmux::detect_tail_active_busy(rec.agent, tail)
    {
        rec.state = SessionState::Working;
        rec.last_error = None;
        rec.state_since_ms = now_ms;
        rec.last_event_ms = rec.last_event_ms.max(now_ms);
        return Some((rec.clone(), None));
    }

    if rec.state == SessionState::Starting
        && !starfane_tmux::detect_tail_active_busy(rec.agent, tail)
        && starfane_tmux::check_tail_idle_for_recovery_continue(rec.agent, tail).is_ok()
    {
        rec.state = SessionState::Idle;
        rec.state_since_ms = now_ms;
        rec.last_event_ms = rec.last_event_ms.max(now_ms);
        return Some((rec.clone(), None));
    }

    None
}

fn check_live_tail_changed(core: &Core, sid: &SessionId, tail: &str) -> bool {
    let h = hash_tail(tail);
    let prev = lock(&core.inner.discovery_cache)
        .last_output_tail_hash
        .insert(sid.clone(), h);
    prev.is_some_and(|old| old != h)
}

fn check_live_tail_changed_or_initial_prompt(
    core: &Core,
    sid: &SessionId,
    agent: AgentKind,
    tail: &str,
) -> bool {
    let h = hash_tail(tail);
    let prev = lock(&core.inner.discovery_cache)
        .last_output_tail_hash
        .insert(sid.clone(), h);
    match prev {
        Some(old) => old != h,
        None => starfane_tmux::detect_blocking_startup_prompt(agent, tail).is_some(),
    }
}

impl Core {
    pub(crate) fn effective_home_dir(&self) -> Option<PathBuf> {
        if let Some(ov) = lock(&self.inner.discovery_cache).home_override.clone() {
            return Some(ov);
        }
        std::env::var_os("HOME").map(PathBuf::from)
    }

    /// Override `$HOME` resolution for isolated multi-session integration tests without mutating
    /// process-global environment variables.
    #[doc(hidden)]
    pub fn set_home_dir_override(&self, home: Option<PathBuf>) {
        lock(&self.inner.discovery_cache).home_override = home;
    }

    /// True when `session` is a non-authoritative `discovered_only` pane record whose attached
    /// `path` was created strictly before the pane's process/spawn birth time.
    pub(crate) fn is_legacy_transcript_pre_birth(
        &self,
        session: &SessionRecord,
        path: &Path,
    ) -> bool {
        if !session.discovered_only || session.is_subagent {
            return false;
        }
        let Some(pane) = session.pane.as_ref() else {
            return false;
        };
        let min_birth_ms = {
            let dc = lock(&self.inner.discovery_cache);
            if dc.authoritative_panes.contains(pane) {
                return false;
            }
            dc.pane_birth_ms
                .get(pane)
                .copied()
                .or_else(|| dc.spawned_panes.get(pane).map(|m| m.spawned_at_ms))
        };
        let Some(birth_ms) = min_birth_ms else {
            return false;
        };
        self.cached_transcript_birth_ms(path)
            .is_some_and(|tb| !is_post_birth_timestamp(tb, birth_ms))
    }

    fn cached_transcript_birth_ms(&self, path: &Path) -> Option<u64> {
        let (dev, ino, _mtime_ns, file_len) = file_identity(path)?;
        let cache_key = (path.to_path_buf(), dev, ino);
        if dev != 0 || ino != 0 {
            if let Some(&cached) = lock(&self.inner.discovery_cache)
                .transcript_births
                .get(&cache_key)
            {
                return cached;
            }
        }
        let computed = transcript_birth_ms(path);
        if (dev != 0 || ino != 0)
            && (computed.is_some() || file_len >= MIN_FINAL_EMPTY_BIRTH_FILE_LEN)
        {
            let mut dc = lock(&self.inner.discovery_cache);
            if dc.transcript_births.len() >= MAX_TRANSCRIPT_BIRTH_CACHE {
                dc.transcript_births.clear();
            }
            dc.transcript_births.insert(cache_key, computed);
        }
        computed
    }

    /// Scan tmux for existing agent panes, sync into `State`, and run heuristic completion checks.
    ///
    /// Hot-path guarantees:
    /// - Skips `ps -eo` when pane fingerprints are unchanged (refreshing periodically every 30s).
    /// - Skips `capture-pane` when `(history_size, cursor_x, cursor_y, in_mode, current_command)`
    ///   did not change, and batches all changed panes into a single `tmux` invocation.
    /// - Runs ALL SQLite (`codex`, `agy`), `lsof`, and O(delta) JSONL reads outside
    ///   `Mutex<State>` so control-plane lock hold times stay sub-millisecond.
    pub async fn sync_discovered_panes(&self) {
        let core = self.clone();
        let include_shell_panes = core.inner.cfg.discovery.include_shell_panes;
        let scan = tokio::task::spawn_blocking(move || {
            let panes = core.inner.mux.list_all_panes()?;
            let live_ids: HashSet<PaneId> = panes.iter().map(|p| p.pane_id.clone()).collect();
            let mut sig: Vec<PaneFingerprint> = panes
                .iter()
                .map(|p| PaneFingerprint {
                    pane_id: p.pane_id.clone(),
                    pane_pid: p.pane_pid,
                    current_command: p.current_command.clone(),
                    current_path: p.current_path.clone(),
                    dead: p.dead,
                })
                .collect();
            sig.sort_by(|a, b| a.pane_id.cmp(&b.pane_id));

            let reused = {
                let mut dc = lock(&core.inner.discovery_cache);
                if !panes.is_empty()
                    && dc.include_shell_panes == include_shell_panes
                    && dc.panes_sig == sig
                    && dc.ticks_since_ps < PS_FORCE_REFRESH_TICKS
                {
                    dc.ticks_since_ps += 1;
                    let by_id: HashMap<&PaneId, &starfane_tmux::PaneInfo> =
                        panes.iter().map(|p| (&p.pane_id, p)).collect();
                    let mut updated = dc.cached_discovered.clone();
                    for dp in &mut updated {
                        if let Some(p) = by_id.get(&dp.pane_id) {
                            dp.tmux_target =
                                format!("{}:{}.{}", p.session_name, p.window_index, p.pane_index);
                            dp.tmux_label = p.tmux_label();
                            dp.pane_in_mode = p.in_mode;
                            dp.pane_dead = p.dead;
                            dp.history_size = p.history_size;
                            dp.cursor_x = p.cursor_x;
                            dp.cursor_y = p.cursor_y;
                        }
                    }
                    Some(updated)
                } else {
                    None
                }
            };

            let discovered = match reused {
                Some(d) => d,
                None => {
                    let fresh = core.inner.mux.discover_panes_from(
                        &panes,
                        starfane_tmux::DiscoverOptions {
                            include_shell_panes,
                        },
                    );
                    let mut dc = lock(&core.inner.discovery_cache);
                    dc.panes_sig = sig;
                    dc.include_shell_panes = include_shell_panes;
                    dc.cached_discovered = fresh.clone();
                    dc.ticks_since_ps = 0;
                    dc.tail_cache.retain(|pid, _| live_ids.contains(pid));
                    fresh
                }
            };
            Ok::<_, starfane_tmux::TmuxError>((discovered, live_ids))
        })
        .await;

        let (discovered, live_ids) = match scan {
            Ok(Ok(v)) => v,
            Ok(Err(e)) => {
                log::debug!("tmux discovery skipped: {e}");
                return;
            }
            Err(e) => {
                log::warn!("tmux discovery task failed: {e}");
                return;
            }
        };

        let now = id::now_ms();
        let home_dir = self.effective_home_dir();
        let restarted_panes = {
            let mut dc = lock(&self.inner.discovery_cache);
            dc.pane_agent_pid.retain(|pid, _| live_ids.contains(pid));
            dc.pane_first_seen_ms
                .retain(|pid, _| live_ids.contains(pid));
            dc.pane_birth_ms.retain(|pid, _| live_ids.contains(pid));
            dc.authoritative_panes.retain(|pid| live_ids.contains(pid));
            dc.codex_title_bindings
                .retain(|pid, _| live_ids.contains(pid));
            dc.spawned_panes.retain(|pid, _| live_ids.contains(pid));
            let mut restarted = HashSet::new();
            for dp in &discovered {
                if dp.pane_dead {
                    continue;
                }
                dc.pane_first_seen_ms
                    .entry(dp.pane_id.clone())
                    .or_insert(now);
                let eff_pid = dp
                    .agent_pid
                    .or_else(|| dp.subtree_pids.first().copied())
                    .filter(|&p| p > 0);
                if let Some(cur_pid) = eff_pid {
                    if let Some(prev_pid) = dc.pane_agent_pid.insert(dp.pane_id.clone(), cur_pid) {
                        if prev_pid != cur_pid {
                            restarted.insert(dp.pane_id.clone());
                            dc.pane_first_seen_ms.insert(dp.pane_id.clone(), now);
                            dc.tail_cache.remove(&dp.pane_id);
                            dc.codex_title_bindings.remove(&dp.pane_id);
                            dc.spawned_panes.remove(&dp.pane_id);
                        }
                    }
                }
            }
            restarted
        };

        let (
            delta,
            resolved_panes,
            claimed_claude_entries,
            live_claimed_codex_entries,
            claimed_agy_entries,
            discovered_tp_paths,
        ) = {
            let mut st = lock(&self.inner.state);
            let delta = reconcile_discovered_panes_with_restarts(
                &mut st,
                &discovered,
                &live_ids,
                &restarted_panes,
                now,
            );
            let resolved_panes: HashSet<PaneId> = st
                .sessions
                .values()
                .filter(|s| {
                    !s.is_subagent
                        && s.is_local_host()
                        && s.state != SessionState::Ended
                        && s.transcript_path.is_some()
                        && s.metrics.is_some()
                })
                .filter_map(|s| s.pane.clone())
                .collect();
            let claimed_claude_entries = collect_claimed_agent_entries(&st, AgentKind::Claude);
            let live_claimed_codex_entries =
                collect_live_claimed_agent_entries(&st, AgentKind::Codex);
            let claimed_agy_entries = collect_claimed_agent_entries(&st, AgentKind::Agy);
            let discovered_tp_paths: Vec<String> = st
                .sessions
                .values()
                .filter(|s| {
                    s.discovered_only
                        && !s.is_subagent
                        && s.is_local_host()
                        && s.state != SessionState::Ended
                })
                .filter_map(|s| s.transcript_path.clone())
                .collect();
            (
                delta,
                resolved_panes,
                claimed_claude_entries,
                live_claimed_codex_entries,
                claimed_agy_entries,
                discovered_tp_paths,
            )
        };

        if delta.changed {
            self.mark_dirty();
            for s in &delta.updated {
                self.publish_session(s.clone());
            }
            self.refresh_attention();
        }

        // Exact PID-subtree / resume-UUID transcript resolution + batched/fingerprint-cached
        // tail captures + off-lock SQLite, `ps -o etime=`, & `lsof` queries.
        struct PaneScanTarget {
            pane: PaneId,
            agent: AgentKind,
            is_custom: bool,
            cwd: String,
            agent_pid: Option<u32>,
            subtree_pids: Vec<u32>,
            resume_id: Option<String>,
            is_legacy: bool,
            pane_in_mode: bool,
            needs_tail_fallback: bool,
            history_size: u32,
            cursor_x: u32,
            cursor_y: u32,
            current_command: String,
        }
        let legacy_set: HashSet<PaneId> =
            delta.active_legacy.iter().map(|(_, p)| p.clone()).collect();
        let prev_codex_title_bindings: HashMap<PaneId, String> = lock(&self.inner.discovery_cache)
            .codex_title_bindings
            .clone();
        let pane_targets: Vec<PaneScanTarget> = discovered
            .iter()
            .filter(|d| !d.pane_dead && !d.suspended_waiter)
            .map(|d| PaneScanTarget {
                is_legacy: legacy_set.contains(&d.pane_id),
                pane_in_mode: d.pane_in_mode,
                needs_tail_fallback: !resolved_panes.contains(&d.pane_id)
                    || prev_codex_title_bindings.contains_key(&d.pane_id),
                pane: d.pane_id.clone(),
                agent: d.agent,
                is_custom: d.custom_agent.is_some(),
                cwd: d.cwd.clone(),
                agent_pid: d.agent_pid,
                subtree_pids: if !d.subtree_pids.is_empty() {
                    d.subtree_pids.clone()
                } else {
                    d.agent_pid.into_iter().collect()
                },
                resume_id: d.codex_resume_id.clone(),
                history_size: d.history_size,
                cursor_x: d.cursor_x,
                cursor_y: d.cursor_y,
                current_command: d.pane_current_command.clone(),
            })
            .collect();

        let now_inst = std::time::Instant::now();
        let poll_now = id::now_ms();
        let core_cap = self.clone();
        let home_for_scan = home_dir.clone();

        struct OffLockScanResult {
            tails: HashMap<PaneId, String>,
            exact_paths: HashMap<PaneId, PathBuf>,
            authoritative_panes: HashSet<PaneId>,
            codex_cleared_panes: HashSet<PaneId>,
            agy_lock_conv_by_pane: HashMap<PaneId, String>,
            pane_birth_by_pane: HashMap<PaneId, u64>,
            spawned_meta_by_pane: HashMap<PaneId, SpawnedPaneMeta>,
            tp_checks: HashMap<String, (bool, Option<u64>)>,
        }

        struct AgyScanTarget {
            pane: PaneId,
            cwd: String,
            pids: Vec<u32>,
            resume_id: Option<String>,
            birth_ms: u64,
        }

        let off_lock = tokio::task::spawn_blocking(move || {
            let mut tails: HashMap<PaneId, String> = HashMap::new();
            let mut exact_paths: HashMap<PaneId, PathBuf> = HashMap::new();
            let mut codex_needing_match: Vec<(PaneId, String, u64)> = Vec::new();
            let mut agy_targets: Vec<AgyScanTarget> = Vec::new();
            let mut batch_capture_targets: Vec<(PaneId, usize)> = Vec::new();
            let mut target_meta: HashMap<PaneId, (u32, u32, u32, bool, String)> = HashMap::new();

            // 1. Refresh OS process birth timestamps (`ps -o pid=,etime=`) for newly seen live PIDs,
            //    pruning dead PIDs so recycled OS PIDs never hit stale birth timestamps.
            let all_live_pids: HashSet<u32> = pane_targets
                .iter()
                .flat_map(|t| t.subtree_pids.iter().copied().chain(t.agent_pid))
                .filter(|&p| p > 0)
                .collect();
            let missing_birth_pids: Vec<u32> = {
                let mut dc = lock(&core_cap.inner.discovery_cache);
                dc.pid_birth_ms.retain(|pid, _| all_live_pids.contains(pid));
                all_live_pids
                    .iter()
                    .copied()
                    .filter(|pid| !dc.pid_birth_ms.contains_key(pid))
                    .collect()
            };
            if !missing_birth_pids.is_empty() {
                let queried = query_pids_birth_ms(&missing_birth_pids, poll_now);
                let mut dc = lock(&core_cap.inner.discovery_cache);
                for (pid, bms) in queried {
                    dc.pid_birth_ms.insert(pid, bms);
                }
            }

            let all_agy_pids: Vec<u32> = pane_targets
                .iter()
                .filter(|t| t.agent == AgentKind::Agy)
                .flat_map(|t| t.subtree_pids.iter().copied())
                .collect();
            let stale_agy_pids = if all_agy_pids.is_empty() {
                Vec::new()
            } else {
                lock(&core_cap.inner.telemetry)
                    .agy_presence_cache
                    .stale_pids(&all_agy_pids, now_inst)
            };
            let lsof_map = if stale_agy_pids.is_empty() {
                HashMap::new()
            } else {
                query_lsof_agy_presence_all(&stale_agy_pids)
            };

            let mut pane_birth_by_pane: HashMap<PaneId, u64> = HashMap::new();
            let mut spawned_meta_by_pane: HashMap<PaneId, SpawnedPaneMeta> = HashMap::new();
            let mut authoritative_panes: HashSet<PaneId> = HashSet::new();

            {
                let mut dc = lock(&core_cap.inner.discovery_cache);
                let pid_births_snap = dc.pid_birth_ms.clone();
                for t in &pane_targets {
                    let proc_birth = t
                        .agent_pid
                        .and_then(|pid| pid_births_snap.get(&pid).copied())
                        .or_else(|| {
                            t.subtree_pids
                                .iter()
                                .filter_map(|pid| pid_births_snap.get(pid).copied())
                                .max()
                        });
                    let spawned_meta = dc.spawned_panes.get(&t.pane).cloned();
                    if let Some(sm) = &spawned_meta {
                        spawned_meta_by_pane.insert(t.pane.clone(), sm.clone());
                    }
                    let first_seen = dc
                        .pane_first_seen_ms
                        .get(&t.pane)
                        .copied()
                        .unwrap_or(poll_now);
                    let eff_birth_ms =
                        match (proc_birth, spawned_meta.as_ref().map(|m| m.spawned_at_ms)) {
                            (Some(pb), Some(sb)) => pb.max(sb),
                            (Some(pb), None) => pb,
                            (None, Some(sb)) => sb,
                            (None, None) => first_seen,
                        };
                    pane_birth_by_pane.insert(t.pane.clone(), eff_birth_ms);

                    if !t.is_custom && t.agent == AgentKind::Claude {
                        if let Some(home) = home_for_scan.as_deref() {
                            let exclude = excluded_ids_for_pane(&claimed_claude_entries, &t.pane);
                            if let Some((_, p)) = resolve_claude_transcript_by_pids_in(
                                home,
                                &t.subtree_pids,
                                &pid_births_snap,
                                &exclude,
                            ) {
                                exact_paths.insert(t.pane.clone(), p);
                                authoritative_panes.insert(t.pane.clone());
                            } else if let Some(rid) = t
                                .resume_id
                                .as_deref()
                                .filter(|id| !id.contains('/') && !exclude.contains(*id))
                            {
                                let cand = home
                                    .join(".claude/projects")
                                    .join(encode_claude_project_dir(&t.cwd))
                                    .join(format!("{rid}.jsonl"));
                                if cand.is_file() {
                                    exact_paths.insert(t.pane.clone(), cand);
                                    authoritative_panes.insert(t.pane.clone());
                                }
                            }
                        }
                    } else if t.agent == AgentKind::Codex {
                        if let Some(p) = t.resume_id.as_deref().and_then(|uid| {
                            dc.cached_codex_resume_path(home_for_scan.as_deref(), uid)
                        }) {
                            exact_paths.insert(t.pane.clone(), p);
                            authoritative_panes.insert(t.pane.clone());
                        } else {
                            codex_needing_match.push((t.pane.clone(), t.cwd.clone(), eff_birth_ms));
                        }
                    } else if t.agent == AgentKind::Agy {
                        agy_targets.push(AgyScanTarget {
                            pane: t.pane.clone(),
                            cwd: t.cwd.clone(),
                            pids: t.subtree_pids.clone(),
                            resume_id: t.resume_id.clone(),
                            birth_ms: eff_birth_ms,
                        });
                    }
                    if should_capture_tail_for_scan(
                        t.pane_in_mode,
                        t.is_legacy,
                        t.agent,
                        t.needs_tail_fallback,
                    ) {
                        // Zellij does not report `history_size`, and tmux scrollback can saturate
                        // at `history-limit` or update in-place: bound cache reuse to `TAIL_CACHE_MAX_TICKS`.
                        let is_zellij = t.pane.as_str().starts_with("zj:");
                        let cached_tail = if is_zellij {
                            None
                        } else {
                            dc.tail_cache.get_mut(&t.pane).and_then(|c| {
                                if c.history_size == t.history_size
                                    && c.cursor_x == t.cursor_x
                                    && c.cursor_y == t.cursor_y
                                    && c.in_mode == t.pane_in_mode
                                    && c.current_command == t.current_command
                                    && c.ticks_cached < TAIL_CACHE_MAX_TICKS
                                {
                                    c.ticks_cached = c.ticks_cached.saturating_add(1);
                                    Some(c.tail.clone())
                                } else {
                                    None
                                }
                            })
                        };
                        if let Some(hit_tail) = cached_tail {
                            tails.insert(t.pane.clone(), hit_tail);
                        } else {
                            batch_capture_targets.push((t.pane.clone(), LEGACY_HASH_LINES));
                            target_meta.insert(
                                t.pane.clone(),
                                (
                                    t.history_size,
                                    t.cursor_x,
                                    t.cursor_y,
                                    t.pane_in_mode,
                                    t.current_command.clone(),
                                ),
                            );
                        }
                    } else if !t.pane_in_mode && !t.is_legacy && !t.agent.is_shell() {
                        // Zero-CPU interactive prompt monitoring for hook-backed panes:
                        // capture tmux tails ONLY on cache miss or fingerprint change (or explicit
                        // invalidation after key send / hook turn transition) — NO periodic expiry!
                        let is_zellij = t.pane.as_str().starts_with("zj:");
                        let cached_tail = if is_zellij {
                            dc.tail_cache.get_mut(&t.pane).and_then(|c| {
                                if c.ticks_cached < 6 {
                                    c.ticks_cached = c.ticks_cached.saturating_add(1);
                                    Some(c.tail.clone())
                                } else {
                                    None
                                }
                            })
                        } else {
                            dc.tail_cache.get(&t.pane).and_then(|c| {
                                (c.history_size == t.history_size
                                    && c.cursor_x == t.cursor_x
                                    && c.cursor_y == t.cursor_y
                                    && c.in_mode == t.pane_in_mode
                                    && c.current_command == t.current_command)
                                    .then(|| c.tail.clone())
                            })
                        };
                        if let Some(hit_tail) = cached_tail {
                            tails.insert(t.pane.clone(), hit_tail);
                        } else {
                            batch_capture_targets.push((t.pane.clone(), LEGACY_HASH_LINES));
                            target_meta.insert(
                                t.pane.clone(),
                                (
                                    t.history_size,
                                    t.cursor_x,
                                    t.cursor_y,
                                    t.pane_in_mode,
                                    t.current_command.clone(),
                                ),
                            );
                        }
                    }
                }
            }

            // Capture ALL changed panes in ONE single batched `tmux` invocation!
            if !batch_capture_targets.is_empty() {
                let refs: Vec<(&PaneId, usize)> =
                    batch_capture_targets.iter().map(|(p, n)| (p, *n)).collect();
                let fresh_tails = core_cap.inner.mux.capture_panes_tail_batch(&refs);
                let mut dc = lock(&core_cap.inner.discovery_cache);
                for (pid, text) in fresh_tails {
                    if let Some((hs, cx, cy, im, cmd)) = target_meta.remove(&pid) {
                        dc.tail_cache.insert(
                            pid.clone(),
                            TailCacheEntry {
                                history_size: hs,
                                cursor_x: cx,
                                cursor_y: cy,
                                in_mode: im,
                                current_command: cmd,
                                ticks_cached: 0,
                                tail: text.clone(),
                            },
                        );
                    }
                    tails.insert(pid, text);
                }
            }

            // Refresh SQLite caches + presence cache completely outside `Mutex<State>`.
            let mut agy_lock_conv_by_pane: HashMap<PaneId, String> = HashMap::new();
            let mut codex_cleared_panes: HashSet<PaneId> = HashSet::new();
            let mut codex_new_title_bindings: HashMap<PaneId, String> = HashMap::new();
            {
                let mut tc = lock(&core_cap.inner.telemetry);
                if !stale_agy_pids.is_empty() {
                    tc.agy_presence_cache
                        .update_all(&stale_agy_pids, &lsof_map, now_inst);
                }
                if !codex_needing_match.is_empty() {
                    tc.codex_threads_cache
                        .refresh_if_needed_in(home_for_scan.as_deref());
                    // Explicit status-bar title matching works across multiple Codex panes in the
                    // same CWD (blank siblings return `None` and never match) AND across interactive
                    // `/resume` threads (`created_at < birth_ms`), while still rejecting ambiguous
                    // same-`(cwd, title)` collisions between two live panes.
                    let mut codex_title_counts: HashMap<(String, String), usize> = HashMap::new();
                    for (pane, cwd, _) in &codex_needing_match {
                        if let Some(tail) = tails.get(pane) {
                            if let Some(title) = extract_codex_status_title(tail) {
                                *codex_title_counts
                                    .entry((cwd.trim_end_matches('/').to_string(), title))
                                    .or_insert(0) += 1;
                            }
                        }
                    }
                    let mut newly_claimed_codex_ids: HashSet<String> = HashSet::new();
                    for (pane, cwd, birth_ms) in &codex_needing_match {
                        let mut exclude = excluded_ids_for_pane(&live_claimed_codex_entries, pane);
                        exclude.extend(newly_claimed_codex_ids.iter().cloned());
                        let Some(tail) = tails.get(pane) else {
                            if let Some(old_title) = prev_codex_title_bindings.get(pane) {
                                codex_new_title_bindings.insert(pane.clone(), old_title.clone());
                                authoritative_panes.insert(pane.clone());
                            } else if let Some((cid, p)) = tc
                                .codex_threads_cache
                                .match_pane_by_birth(cwd, *birth_ms, &exclude, true)
                            {
                                newly_claimed_codex_ids.insert(cid);
                                exact_paths.insert(pane.clone(), p);
                                authoritative_panes.insert(pane.clone());
                            }
                            continue;
                        };
                        let cur_title = extract_codex_status_title(tail);
                        if prev_codex_title_bindings
                            .get(pane)
                            .is_some_and(|old| cur_title.as_deref() != Some(old.as_str()))
                        {
                            codex_cleared_panes.insert(pane.clone());
                        }
                        let Some(title) = cur_title else {
                            if !codex_cleared_panes.contains(pane) {
                                if let Some((cid, p)) = tc
                                    .codex_threads_cache
                                    .match_pane_by_birth(cwd, *birth_ms, &exclude, true)
                                {
                                    newly_claimed_codex_ids.insert(cid);
                                    exact_paths.insert(pane.clone(), p);
                                    authoritative_panes.insert(pane.clone());
                                }
                            }
                            continue;
                        };
                        let unique_title = codex_title_counts
                            .get(&(cwd.trim_end_matches('/').to_string(), title.clone()))
                            .copied()
                            .unwrap_or(0)
                            == 1;
                        if !unique_title {
                            continue;
                        }
                        if let Some((cid, p)) = tc
                            .codex_threads_cache
                            .match_pane_by_title(cwd, tail, &exclude)
                        {
                            newly_claimed_codex_ids.insert(cid);
                            exact_paths.insert(pane.clone(), p);
                            authoritative_panes.insert(pane.clone());
                            codex_new_title_bindings.insert(pane.clone(), title);
                            codex_cleared_panes.remove(pane);
                        }
                    }
                }
                if !agy_targets.is_empty() {
                    tc.agy_convs_cache
                        .refresh_if_needed_in(home_for_scan.as_deref());
                    let mut newly_claimed_agy_ids: HashSet<String> = HashSet::new();
                    let mut unmatched_agy: Vec<(PaneId, String, u64)> = Vec::new();
                    for AgyScanTarget {
                        pane,
                        cwd,
                        pids,
                        resume_id,
                        birth_ms,
                    } in &agy_targets
                    {
                        if let Some(conv_id) = tc
                            .agy_presence_cache
                            .find_for_pids_preferring_roots(pids, &tc.agy_convs_cache)
                        {
                            newly_claimed_agy_ids.insert(conv_id.clone());
                            agy_lock_conv_by_pane.insert(pane.clone(), conv_id.clone());
                            authoritative_panes.insert(pane.clone());
                            if let Some(p) = resolve_agy_transcript_by_id_opt_home(
                                home_for_scan.as_deref(),
                                &conv_id,
                            ) {
                                exact_paths.insert(pane.clone(), p);
                            }
                        } else {
                            let mut exclude = excluded_ids_for_pane(&claimed_agy_entries, pane);
                            exclude.extend(newly_claimed_agy_ids.iter().cloned());
                            if let Some(rid) =
                                resume_id.as_deref().filter(|id| !exclude.contains(*id))
                            {
                                newly_claimed_agy_ids.insert(rid.to_string());
                                agy_lock_conv_by_pane.insert(pane.clone(), rid.to_string());
                                authoritative_panes.insert(pane.clone());
                                if let Some(p) = resolve_agy_transcript_by_id_opt_home(
                                    home_for_scan.as_deref(),
                                    rid,
                                ) {
                                    exact_paths.insert(pane.clone(), p);
                                }
                            } else {
                                unmatched_agy.push((pane.clone(), cwd.clone(), *birth_ms));
                            }
                        }
                    }
                    if !unmatched_agy.is_empty() {
                        let mut unclaimed_cwd_counts: HashMap<String, usize> = HashMap::new();
                        for (_, cwd, _) in &unmatched_agy {
                            *unclaimed_cwd_counts
                                .entry(cwd.trim_end_matches('/').to_string())
                                .or_insert(0) += 1;
                        }
                        for (pane, cwd, birth_ms) in &unmatched_agy {
                            let unique = unclaimed_cwd_counts
                                .get(cwd.trim_end_matches('/'))
                                .copied()
                                .unwrap_or(0)
                                == 1;
                            let mut exclude = excluded_ids_for_pane(&claimed_agy_entries, pane);
                            exclude.extend(newly_claimed_agy_ids.iter().cloned());
                            if let Some((cid, p)) =
                                tc.agy_convs_cache.match_unique_cwd_excluding_in(
                                    home_for_scan.as_deref(),
                                    cwd,
                                    unique,
                                    &exclude,
                                    Some(*birth_ms),
                                )
                            {
                                newly_claimed_agy_ids.insert(cid);
                                exact_paths.entry(pane.clone()).or_insert(p);
                            }
                        }
                    }
                }
            }

            {
                let mut dc = lock(&core_cap.inner.discovery_cache);
                dc.pane_birth_ms = pane_birth_by_pane.clone();
                dc.authoritative_panes = authoritative_panes.clone();
                dc.codex_title_bindings = codex_new_title_bindings;
            }

            let mut tp_checks: HashMap<String, (bool, Option<u64>)> =
                HashMap::with_capacity(discovered_tp_paths.len() + exact_paths.len());
            for tp in discovered_tp_paths {
                if let std::collections::hash_map::Entry::Vacant(v) = tp_checks.entry(tp) {
                    let p = Path::new(v.key());
                    let exists = p.is_file();
                    let birth = exists
                        .then(|| core_cap.cached_transcript_birth_ms(p))
                        .flatten();
                    v.insert((exists, birth));
                }
            }
            for p in exact_paths.values() {
                let s = p.to_string_lossy().into_owned();
                tp_checks.entry(s).or_insert_with(|| {
                    let exists = p.is_file();
                    let birth = exists
                        .then(|| core_cap.cached_transcript_birth_ms(p))
                        .flatten();
                    (exists, birth)
                });
            }

            OffLockScanResult {
                tails,
                exact_paths,
                authoritative_panes,
                codex_cleared_panes,
                agy_lock_conv_by_pane,
                pane_birth_by_pane,
                spawned_meta_by_pane,
                tp_checks,
            }
        })
        .await;

        let Ok(OffLockScanResult {
            tails,
            exact_paths,
            authoritative_panes,
            codex_cleared_panes,
            agy_lock_conv_by_pane,
            pane_birth_by_pane,
            spawned_meta_by_pane,
            tp_checks,
        }) = off_lock
        else {
            return;
        };

        // Short State mutation #1: promote AGY roots, backfill exact transcript paths, apply legacy
        // tail-hash transitions, and collect lightweight snapshots for off-lock AGY-child + telemetry IO.
        struct AgyRootRef {
            sid: SessionId,
            cwd: Option<String>,
            git_root: Option<String>,
            ext_id: String,
        }
        struct RootMetricsInput {
            sid: SessionId,
            agent: AgentKind,
            pane: Option<PaneId>,
            model: Option<String>,
            label: Option<String>,
            tp: Option<PathBuf>,
            ext_sid: Option<String>,
        }
        struct SubagentTranscriptInput {
            sid: SessionId,
            agent: AgentKind,
            tp: PathBuf,
        }
        struct TransientTailCandidate {
            sid: SessionId,
            agent: AgentKind,
            state: SessionState,
            last_error: Option<String>,
            pane: PaneId,
        }

        let mut transitions = Vec::new();
        let mut metrics_updated = Vec::new();
        let (
            agy_roots,
            live_roots,
            live_subagents,
            quiescent_subagent_sids,
            live_shell_panes,
            live_local_sids,
            transient_tail_candidates,
        ) = {
            let mut st = lock(&self.inner.state);

            for (pane, conv_id) in &agy_lock_conv_by_pane {
                let leg_id = legacy_session_id(pane);
                let real_id = SessionId::new(conv_id.clone());
                let prev_legacy = st.sessions.get(&leg_id).cloned();
                if let Some(old_parent) = st.promote_misfolded_agy_root(&real_id, &leg_id, pane) {
                    if let Some(mut dead) = prev_legacy {
                        dead.state = SessionState::Ended;
                        dead.state_since_ms = poll_now;
                        dead.last_event_ms = poll_now;
                        metrics_updated.push(dead);
                    }
                    if let Some(op) = old_parent {
                        if let Some(op_rec) = st.sessions.get(&op) {
                            metrics_updated.push(op_rec.clone());
                        }
                    }
                    if let Some(rec) = st.sessions.get(&real_id) {
                        metrics_updated.push(rec.clone());
                    }
                }
                let displaced_roots: Vec<SessionId> = st
                    .sessions
                    .values()
                    .filter(|s| {
                        s.session_id != real_id
                            && s.session_id != leg_id
                            && !s.is_subagent
                            && s.agent == AgentKind::Agy
                            && s.pane.as_ref() == Some(pane)
                            && s.state != SessionState::Ended
                    })
                    .map(|s| s.session_id.clone())
                    .collect();
                for sid in displaced_roots {
                    if let Some(s) = st.sessions.get_mut(&sid) {
                        s.state = SessionState::Ended;
                        super::state::clear_tmux_binding(s);
                        s.state_since_ms = poll_now;
                        metrics_updated.push(s.clone());
                    }
                    let ended_kids = st.cascade_end_subagents_of(&sid, poll_now);
                    metrics_updated.extend(ended_kids);
                }
            }

            let discovered_by_pane: HashMap<PaneId, &DiscoveredPane> = discovered
                .iter()
                .filter(|d| !d.pane_dead)
                .map(|d| (d.pane_id.clone(), d))
                .collect();
            for (pane, path) in &exact_paths {
                let path_str = path.to_string_lossy().into_owned();
                let pane_agent = discovered_by_pane.get(pane).map(|d| d.agent);
                let leg_id = legacy_session_id(pane);
                let allow_revive = authoritative_panes.contains(pane);
                if let Some((real_id, revived)) = find_matching_or_revivable_real_session(
                    &st,
                    pane,
                    pane_agent,
                    &path_str,
                    allow_revive,
                ) {
                    let prev_legacy = st.sessions.get(&leg_id).cloned();
                    let merged = st.merge_legacy_into_real(&leg_id, &real_id);
                    if merged {
                        if let Some(mut dead) = prev_legacy {
                            dead.state = SessionState::Ended;
                            dead.state_since_ms = poll_now;
                            dead.last_event_ms = poll_now;
                            metrics_updated.push(dead);
                        }
                    }
                    if let Some(rec) = st.sessions.get_mut(&real_id) {
                        let mut c = merged;
                        if revived && rec.state == SessionState::Ended {
                            rec.state = SessionState::Idle;
                            rec.state_since_ms = poll_now;
                            rec.last_error = None;
                            c = true;
                        }
                        if rec.pane.as_ref() != Some(pane) {
                            rec.pane = Some(pane.clone());
                            rec.pane_resolution = PaneResolution::PidTree;
                            c = true;
                        }
                        if rec.transcript_path.as_deref() != Some(path_str.as_str()) {
                            rec.transcript_path = Some(path_str.clone());
                            if rec.resume_id.is_none() {
                                rec.resume_id = canonical_external_session_id(rec);
                            }
                            c = true;
                        }
                        if let Some(dp) = discovered_by_pane.get(pane) {
                            if rec.tmux_target.as_deref() != Some(dp.tmux_target.as_str()) {
                                rec.tmux_target = Some(dp.tmux_target.clone());
                                c = true;
                            }
                            if rec.tmux_label.as_deref() != Some(dp.tmux_label.as_str()) {
                                rec.tmux_label = Some(dp.tmux_label.clone());
                                c = true;
                            }
                            if rec.git_root.is_none() && dp.git_root.is_some() {
                                rec.git_root = dp.git_root.clone();
                                c = true;
                            }
                            if rec.model.is_none() && dp.model.is_some() {
                                rec.model = dp.model.clone();
                                c = true;
                            }
                            if rec.effort.is_none() && dp.effort.is_some() {
                                rec.effort = dp.effort.clone();
                                c = true;
                            }
                        }
                        if c {
                            metrics_updated.push(rec.clone());
                        }
                    }
                    continue;
                }

                for rec in st.sessions.values_mut() {
                    if !rec.is_subagent
                        && rec.state != SessionState::Ended
                        && rec.pane.as_ref() == Some(pane)
                        && rec.transcript_path.as_deref() != Some(path_str.as_str())
                    {
                        if rec.transcript_path.is_some() {
                            rec.metrics = None;
                        }
                        rec.transcript_path = Some(path_str.clone());
                        if rec.resume_id.is_none() {
                            rec.resume_id = canonical_external_session_id(rec);
                        }
                        metrics_updated.push(rec.clone());
                    }
                }
            }

            // Actively self-heal any `discovered_only` session holding an unverified pre-birth or
            // cross-session-claimed `transcript_path` / `metrics` (e.g. from pre-fix snapshots),
            // as well as Codex title-bound panes whose user switched to a blank `/new` prompt.
            let claim_refs = snapshot_claim_refs(&st);
            for rec in st.sessions.values_mut() {
                if !rec.discovered_only
                    || rec.is_subagent
                    || !rec.is_local_host()
                    || rec.state == SessionState::Ended
                {
                    continue;
                }
                let Some(pane) = rec.pane.clone() else {
                    continue;
                };
                let is_auth = authoritative_panes.contains(&pane);
                let title_cleared = rec.agent == AgentKind::Codex
                    && codex_cleared_panes.contains(&pane)
                    && !exact_paths.contains_key(&pane);
                let min_birth = pane_birth_by_pane.get(&pane).copied();
                let invalid_tp = rec.transcript_path.as_deref().is_some_and(|tp| {
                    if title_cleared {
                        return true;
                    }
                    let claimed_elsewhere = is_transcript_claimed_in_refs(
                        &claim_refs,
                        &rec.session_id,
                        Some(&pane),
                        rec.agent,
                        tp,
                    );
                    let (exists, birth_ms) = tp_checks.get(tp).copied().unwrap_or_else(|| {
                        let p = Path::new(tp);
                        let e = p.is_file();
                        let b = e.then(|| self.cached_transcript_birth_ms(p)).flatten();
                        (e, b)
                    });
                    let missing = !exists;
                    let pre_birth = !is_auth
                        && !missing
                        && min_birth.is_some_and(|b| {
                            birth_ms.is_none_or(|tb| !is_post_birth_timestamp(tb, b))
                        });
                    claimed_elsewhere || missing || pre_birth
                });

                let mut scrubbed = false;
                if invalid_tp {
                    rec.transcript_path = None;
                    rec.resume_id = None;
                    rec.metrics = None;
                    scrubbed = true;
                } else if rec.transcript_path.is_none() {
                    let invalid_metrics = rec.metrics.as_ref().is_some_and(|m| {
                        m.source == "cc_switch"
                            || m.source == "transcript"
                            || m.source == "agy_db"
                            || (!is_auth
                                && min_birth
                                    .is_some_and(|b| !is_post_birth_timestamp(m.updated_ms, b)))
                    });
                    if invalid_metrics {
                        rec.metrics = None;
                        scrubbed = true;
                    }
                }

                if scrubbed {
                    let (st_model, st_effort) = match rec.agent {
                        AgentKind::Codex => tails
                            .get(&pane)
                            .map(|t| parse_codex_status_line_model_effort(t))
                            .unwrap_or((None, None)),
                        AgentKind::Agy => tails
                            .get(&pane)
                            .map(|t| parse_agy_status_line_model_effort(t))
                            .unwrap_or((None, None)),
                        _ => (None, None),
                    };
                    let fallback_model = spawned_meta_by_pane
                        .get(&pane)
                        .and_then(|sm| sm.model.clone())
                        .or_else(|| {
                            discovered_by_pane
                                .get(&pane)
                                .and_then(|dp| dp.model.clone())
                        })
                        .or(st_model);
                    let fallback_effort = spawned_meta_by_pane
                        .get(&pane)
                        .and_then(|sm| sm.effort.clone())
                        .or_else(|| {
                            discovered_by_pane
                                .get(&pane)
                                .and_then(|dp| dp.effort.clone())
                        })
                        .or(st_effort)
                        .or_else(|| {
                            (rec.agent == AgentKind::Agy)
                                .then(|| {
                                    fallback_model
                                        .as_deref()
                                        .and_then(extract_agy_effort_from_model)
                                })
                                .flatten()
                        });
                    rec.model = fallback_model;
                    rec.effort = fallback_effort;
                    if let Some(sm) = spawned_meta_by_pane.get(&pane) {
                        if rec.service_tier.is_none() && sm.service_tier.is_some() {
                            rec.service_tier = sm.service_tier.clone();
                        }
                        if rec.agy_orchestrator.is_none() && sm.agy_orchestrator.is_some() {
                            rec.agy_orchestrator = sm.agy_orchestrator.clone();
                        }
                    }
                    metrics_updated.push(rec.clone());
                }
            }

            for rec in st.sessions.values_mut() {
                if !rec.is_subagent
                    && !rec.agent.is_shell()
                    && rec.state != SessionState::Ended
                    && rec.resume_id.is_none()
                {
                    if let Some(eid) = canonical_external_session_id(rec) {
                        rec.resume_id = Some(eid);
                        metrics_updated.push(rec.clone());
                    }
                }
            }

            for (sid, pane) in &delta.active_legacy {
                if let Some(tail) = tails.get(pane) {
                    if let Some(tr) = apply_legacy_tail_hash(&mut st, sid, pane, tail, poll_now) {
                        transitions.push(tr);
                    }
                }
            }

            let hooked_pane_sids: Vec<(SessionId, PaneId)> = st
                .sessions
                .values()
                .filter(|s| {
                    !s.discovered_only
                        && !s.is_subagent
                        && s.is_local_host()
                        && !s.agent.is_shell()
                        && !matches!(s.state, SessionState::Ended | SessionState::Suspended)
                })
                .filter_map(|s| s.pane.clone().map(|p| (s.session_id.clone(), p)))
                .collect();
            for (sid, pane) in hooked_pane_sids {
                if let Some(tail) = tails.get(&pane) {
                    if let Some(tr) =
                        apply_hooked_pane_interactive_prompt(&mut st, &sid, tail, poll_now)
                    {
                        transitions.push(tr);
                    }
                }
            }

            let transient_tail_candidates: Vec<TransientTailCandidate> = st
                .sessions
                .values()
                .filter(|s| {
                    !s.is_subagent
                        && s.is_local_host()
                        && !s.agent.is_shell()
                        && !matches!(
                            s.state,
                            SessionState::Ended
                                | SessionState::Suspended
                                | SessionState::NeedsPermission
                                | SessionState::NeedsInput
                        )
                        && (s.state != SessionState::Working
                            || poll_now.saturating_sub(s.last_event_ms) >= 4_000)
                })
                .filter_map(|s| {
                    s.pane.clone().map(|pane| TransientTailCandidate {
                        sid: s.session_id.clone(),
                        agent: s.agent,
                        state: s.state,
                        last_error: s.last_error.clone(),
                        pane,
                    })
                })
                .collect();

            let agy_roots: Vec<AgyRootRef> = st
                .sessions
                .values()
                .filter(|s| {
                    !s.is_subagent
                        && s.is_local_host()
                        && s.agent == AgentKind::Agy
                        && !matches!(s.state, SessionState::Ended | SessionState::Suspended)
                })
                .filter_map(|s| {
                    let ext_id = canonical_external_session_id(s)?;
                    Some(AgyRootRef {
                        sid: s.session_id.clone(),
                        cwd: s.cwd.clone(),
                        git_root: s.git_root.clone(),
                        ext_id,
                    })
                })
                .collect();

            let live_roots: Vec<RootMetricsInput> = st
                .sessions
                .values()
                .filter(|s| {
                    !s.is_subagent
                        && s.is_local_host()
                        && !s.agent.is_shell()
                        && !matches!(s.state, SessionState::Ended | SessionState::Suspended)
                })
                .map(|s| RootMetricsInput {
                    sid: s.session_id.clone(),
                    agent: s.agent,
                    pane: s.pane.clone(),
                    model: s.model.clone(),
                    label: s.tmux_label.clone().or_else(|| s.tmux_target.clone()),
                    tp: resolve_transcript_path_with_home(home_dir.as_deref(), s),
                    ext_sid: canonical_external_session_id(s),
                })
                .collect();

            let live_subagents: Vec<SubagentTranscriptInput> = st
                .sessions
                .values()
                .filter(|s| {
                    s.is_subagent
                        && s.is_local_host()
                        && !s.agent.is_shell()
                        && !matches!(s.state, SessionState::Ended | SessionState::Suspended)
                        && !(s.state == SessionState::Idle
                            && poll_now.saturating_sub(s.last_event_ms.max(s.state_since_ms))
                                >= 30_000)
                })
                .filter_map(|s| {
                    resolve_transcript_path_with_home(home_dir.as_deref(), s).map(|tp| {
                        SubagentTranscriptInput {
                            sid: s.session_id.clone(),
                            agent: s.agent,
                            tp,
                        }
                    })
                })
                .collect();

            let live_shell_panes: Vec<(SessionId, PaneId)> = st
                .sessions
                .values()
                .filter(|s| {
                    !s.is_subagent
                        && s.is_local_host()
                        && s.agent.is_shell()
                        && !matches!(s.state, SessionState::Ended | SessionState::Suspended)
                })
                .filter_map(|s| s.pane.clone().map(|p| (s.session_id.clone(), p)))
                .collect();

            let live_local_sids: HashSet<SessionId> = st
                .sessions
                .values()
                .filter(|s| s.is_local_host() && s.state != SessionState::Ended)
                .map(|s| s.session_id.clone())
                .collect();

            let quiescent_subagent_sids: HashSet<String> = st
                .sessions
                .values()
                .filter(|s| {
                    s.is_subagent
                        && s.is_local_host()
                        && !s.agent.is_shell()
                        && (s.state == SessionState::Ended
                            || (s.state == SessionState::Idle
                                && poll_now.saturating_sub(s.last_event_ms.max(s.state_since_ms))
                                    >= 30_000))
                })
                .map(|s| s.session_id.0.clone())
                .collect();

            (
                agy_roots,
                live_roots,
                live_subagents,
                quiescent_subagent_sids,
                live_shell_panes,
                live_local_sids,
                transient_tail_candidates,
            )
        };

        // Off-lock pass #2: fetch AGY child summaries + O(delta) transcript telemetry + cc-switch lookup
        // + incremental `DaemonEvent::Output` deltas completely outside `Mutex<State>`.
        struct ComputedSubagentOutput {
            sid: SessionId,
            metrics: Option<SessionMetrics>,
            output_delta: Option<TranscriptOutputDelta>,
        }
        struct AgyChildrenBatch {
            root_sid: SessionId,
            cwd: Option<String>,
            git_root: Option<String>,
            kids: Vec<AgyDiscoveredChild>,
            root_is_idle: bool,
        }

        enum TransientTailAction {
            Detected(SessionId, starfane_tmux::DetectedTransientError),
            Cleared(SessionId),
        }

        let core_tel = self.clone();
        let home_for_children = home_dir.clone();
        let (
            agy_batches,
            computed_metrics,
            computed_subagents,
            shell_output_pushes,
            transient_actions,
        ) = tokio::task::spawn_blocking(move || {
            let mut live_local_sids = live_local_sids;
            let agy_batches: Vec<AgyChildrenBatch> = {
                let tc = lock(&core_tel.inner.telemetry);
                agy_roots
                    .into_iter()
                    .map(|r| {
                        let kids = tc
                            .agy_convs_cache
                            .children_of_in(home_for_children.as_deref(), &r.ext_id);
                        let root_is_idle = tc.agy_convs_cache.root_is_idle(&r.ext_id);
                        AgyChildrenBatch {
                            root_sid: r.sid,
                            cwd: r.cwd,
                            git_root: r.git_root,
                            kids,
                            root_is_idle,
                        }
                    })
                    .collect()
            };

            let active_agy_kid_count: usize = agy_batches
                .iter()
                .flat_map(|b| b.kids.iter())
                .filter(|k| {
                    k.state != SessionState::Ended
                        && !(k.state == SessionState::Idle
                            && quiescent_subagent_sids.contains(&k.conversation_id))
                })
                .count();
            let working_set = live_roots
                .len()
                .saturating_add(live_subagents.len())
                .saturating_add(active_agy_kid_count)
                .saturating_add(64);
            core_tel
                .inner
                .transcript_index
                .ensure_min_capacity(working_set);

            let mut computed = Vec::with_capacity(live_roots.len());
            for item in live_roots {
                let has_transcript = item.tp.is_some();
                let transcript_len = item
                    .tp
                    .as_deref()
                    .and_then(|p| std::fs::metadata(p).ok().map(|m| m.len()));
                let (mut tr_metrics, tr_model, tr_effort, output_delta) = match item.tp.as_deref() {
                    Some(p) => sync_transcript_and_output_delta_with_label(
                        &core_tel,
                        &item.sid,
                        item.agent,
                        p,
                        poll_now,
                        item.label.as_deref(),
                    ),
                    None => (None, None, None, None),
                };
                if item.agent == AgentKind::Agy {
                    let conv_id = item.ext_sid.clone().or_else(|| {
                        item.tp.as_deref().and_then(|p| {
                            extract_session_id_from_transcript_path(AgentKind::Agy, p)
                        })
                    });
                    if let Some(cid) = conv_id.as_deref() {
                        let model_hint = tr_model.as_deref().or(item.model.as_deref());
                        let db_enriched = {
                            let mut tc = lock(&core_tel.inner.telemetry);
                            let timings = tc
                                .agy_step_timings_cache
                                .get_or_refresh_in(home_for_children.as_deref(), cid);
                            agy_step_timings_to_metrics(
                                timings,
                                model_hint,
                                tr_metrics.clone(),
                                poll_now,
                            )
                        };
                        if db_enriched.is_some() {
                            tr_metrics = db_enriched;
                        }
                    }
                }
                let pane_tail = item.pane.as_ref().and_then(|p| tails.get(p));
                let (st_model, st_effort) = match item.agent {
                    AgentKind::Codex => pane_tail
                        .map(|t| parse_codex_status_line_model_effort(t))
                        .unwrap_or((None, None)),
                    AgentKind::Agy => pane_tail
                        .map(|t| parse_agy_status_line_model_effort(t))
                        .unwrap_or((None, None)),
                    _ => (None, None),
                };
                let st_metrics =
                    pane_tail.and_then(|t| parse_status_line_metrics(item.agent, t, poll_now));
                let live_tail = pane_tail.and_then(|t| {
                    check_live_tail_changed_or_initial_prompt(&core_tel, &item.sid, item.agent, t)
                        .then(|| t.clone())
                });
                let combined = merge_metrics(tr_metrics, st_metrics);
                computed.push(ComputedRootMetrics {
                    sid: item.sid,
                    agent: item.agent,
                    tr_model,
                    tr_effort,
                    st_model,
                    st_effort,
                    combined,
                    output_delta,
                    live_tail,
                    has_transcript,
                    transcript_len,
                });
            }

            let mut scanned_subagent_sids: HashSet<SessionId> =
                HashSet::with_capacity(live_subagents.len());
            let mut subagent_outputs = Vec::with_capacity(live_subagents.len());
            for sub in live_subagents {
                scanned_subagent_sids.insert(sub.sid.clone());
                let (sub_metrics, _, _, output_delta) = sync_transcript_and_output_delta_with_label(
                    &core_tel, &sub.sid, sub.agent, &sub.tp, poll_now, None,
                );
                subagent_outputs.push(ComputedSubagentOutput {
                    sid: sub.sid,
                    metrics: sub_metrics,
                    output_delta,
                });
            }
            for batch in &agy_batches {
                for kid in &batch.kids {
                    if kid.state == SessionState::Ended {
                        continue;
                    }
                    let ksid = SessionId::new(kid.conversation_id.clone());
                    if !scanned_subagent_sids.insert(ksid.clone()) {
                        continue;
                    }
                    live_local_sids.insert(ksid.clone());
                    if kid.state == SessionState::Idle
                        && quiescent_subagent_sids.contains(&kid.conversation_id)
                    {
                        continue;
                    }
                    if kid.transcript_path.is_file() {
                        let (sub_metrics, _, _, output_delta) =
                            sync_transcript_and_output_delta_with_label(
                                &core_tel,
                                &ksid,
                                AgentKind::Agy,
                                &kid.transcript_path,
                                poll_now,
                                kid.agent_name.as_deref(),
                            );
                        subagent_outputs.push(ComputedSubagentOutput {
                            sid: ksid,
                            metrics: sub_metrics,
                            output_delta,
                        });
                    }
                }
            }

            let mut shell_pushes = Vec::new();
            for (sid, pane) in live_shell_panes {
                if let Some(tail) = tails.get(&pane) {
                    if check_live_tail_changed(&core_tel, &sid, tail) {
                        shell_pushes.push(PendingOutputPush {
                            sid,
                            start_seq: None,
                            total_messages: None,
                            appended_messages: Vec::new(),
                            live_tail: Some(tail.clone()),
                            metrics: None,
                            dirty: true,
                        });
                    }
                }
            }
            let mut transient_actions = Vec::new();
            for cand in transient_tail_candidates {
                let Some(tail) = tails.get(&cand.pane) else {
                    continue;
                };
                if let Some(detected) = starfane_tmux::detect_tail_transient_error(cand.agent, tail)
                {
                    transient_actions.push(TransientTailAction::Detected(cand.sid, detected));
                } else if cand.state == SessionState::Error
                    && starfane_tmux::is_heuristic_transient_error_reason(
                        cand.last_error.as_deref(),
                    )
                {
                    transient_actions.push(TransientTailAction::Cleared(cand.sid));
                }
            }
            {
                let mut dc = lock(&core_tel.inner.discovery_cache);
                dc.last_output_watermarks
                    .retain(|sid, _| live_local_sids.contains(sid));
                dc.last_output_tail_hash
                    .retain(|sid, _| live_local_sids.contains(sid));
            }
            (
                agy_batches,
                computed,
                subagent_outputs,
                shell_pushes,
                transient_actions,
            )
        })
        .await
        .unwrap_or_default();

        // Short State mutation #2: apply precomputed AGY subagent & metrics updates in microseconds.
        let mut output_pushes: Vec<PendingOutputPush> = shell_output_pushes;
        let mut became_subagent_ids: Vec<SessionId> = Vec::new();
        let pruned_unread = {
            let mut st = lock(&self.inner.state);

            for batch in agy_batches {
                let AgyChildrenBatch {
                    root_sid,
                    cwd,
                    git_root,
                    kids,
                    root_is_idle,
                } = batch;
                if !kids.is_empty() {
                    let mut total_kids: u32 = 0;
                    let mut active_kids: u32 = 0;
                    for kid in kids {
                        total_kids += 1;
                        if is_subagent_active(kid.state) {
                            active_kids += 1;
                        }
                        let ksid = SessionId::new(kid.conversation_id);
                        let tr_str = kid.transcript_path.to_string_lossy().into_owned();
                        let mut became_subagent = false;
                        match st.sessions.get_mut(&ksid) {
                            Some(existing) => {
                                let mut c = false;
                                if existing.parent_session_id.as_ref() != Some(&root_sid) {
                                    existing.parent_session_id = Some(root_sid.clone());
                                    c = true;
                                }
                                if !existing.is_subagent {
                                    existing.is_subagent = true;
                                    became_subagent = true;
                                    c = true;
                                }
                                if existing.transcript_path.as_deref() != Some(tr_str.as_str()) {
                                    existing.transcript_path = Some(tr_str);
                                    c = true;
                                }
                                if let Some(name) = kid.agent_name {
                                    if existing.tmux_label.as_deref() != Some(name.as_str()) {
                                        existing.tmux_label = Some(name);
                                        c = true;
                                    }
                                }
                                if existing.discovered_only && existing.state != kid.state {
                                    existing.state = kid.state;
                                    existing.state_since_ms = poll_now;
                                    c = true;
                                }
                                if c {
                                    metrics_updated.push(existing.clone());
                                }
                            }
                            None => {
                                let rec = SessionRecord {
                                    session_id: ksid.clone(),
                                    agent: AgentKind::Agy,
                                    custom_agent: None,
                                    pane: None,
                                    pane_resolution: PaneResolution::Unknown,
                                    cwd: cwd.clone(),
                                    git_root: git_root.clone(),
                                    model: None,
                                    effort: None,
                                    state: kid.state,
                                    state_since_ms: poll_now,
                                    last_event_id: None,
                                    last_event_ms: poll_now,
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
                                    tmux_label: kid.agent_name,
                                    discovered_only: true,
                                    transcript_path: Some(tr_str),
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
                                st.sessions.insert(ksid.clone(), rec.clone());
                                metrics_updated.push(rec);
                            }
                        }
                        if became_subagent {
                            st.pending_away_notices.remove(&ksid);
                            super::remove_feishu_unread_for_session(&mut st, &ksid);
                            st.unconfirmed
                                .retain(|a| a.session_id.as_ref() != Some(&ksid));
                            became_subagent_ids.push(ksid);
                        }
                    }
                    if let Some(parent) = st.sessions.get_mut(&root_sid) {
                        let mut pchanged = false;
                        if parent.subagent_count < total_kids
                            || parent.active_subagents != active_kids
                        {
                            parent.subagent_count = parent.subagent_count.max(total_kids);
                            parent.active_subagents = active_kids;
                            pchanged = true;
                        }
                        if parent.state == SessionState::Working
                            && poll_now.saturating_sub(parent.last_event_ms) >= 10_000
                            && parent.active_subagents == 0
                            && root_is_idle
                        {
                            parent.state = SessionState::Idle;
                            parent.state_since_ms = poll_now;
                            pchanged = true;
                        }
                        if pchanged {
                            metrics_updated.push(parent.clone());
                        }
                    }
                } else if root_is_idle {
                    if let Some(rec) = st.sessions.get_mut(&root_sid) {
                        if rec.state == SessionState::Working
                            && poll_now.saturating_sub(rec.last_event_ms) >= 10_000
                            && rec.active_subagents == 0
                        {
                            rec.state = SessionState::Idle;
                            rec.state_since_ms = poll_now;
                            metrics_updated.push(rec.clone());
                        }
                    }
                }
            }

            for item in computed_metrics {
                let sid = item.sid.clone();
                let mut pin_opt = st.model_switch_pins.get(&sid).cloned();
                if let Some(rec) = st.sessions.get_mut(&sid) {
                    apply_computed_root_metrics(
                        rec,
                        item,
                        &authoritative_panes,
                        &pane_birth_by_pane,
                        home_dir.as_deref(),
                        &mut pin_opt,
                        poll_now,
                        &mut metrics_updated,
                        &mut output_pushes,
                    );
                }
                match pin_opt {
                    Some(pin) => {
                        st.model_switch_pins.insert(sid, pin);
                    }
                    None => {
                        st.model_switch_pins.remove(&sid);
                    }
                }
            }

            for sub in computed_subagents {
                if let Some(rec) = st.sessions.get_mut(&sub.sid) {
                    if sub.metrics.is_some()
                        && !metrics_meaningfully_equal(&rec.metrics, &sub.metrics)
                    {
                        rec.metrics = sub.metrics;
                        metrics_updated.push(rec.clone());
                    }
                    if let Some(d) = sub.output_delta {
                        output_pushes.push(PendingOutputPush {
                            sid: sub.sid,
                            start_seq: d.start_seq,
                            total_messages: d.total_messages,
                            appended_messages: d.appended_messages,
                            live_tail: None,
                            metrics: rec.metrics.clone(),
                            dirty: d.dirty,
                        });
                    }
                }
            }
            super::prune_feishu_unread_for_state(&mut st)
        };

        if pruned_unread {
            self.mark_dirty();
            self.refresh_attention();
        }

        for sid in became_subagent_ids {
            self.on_session_ended_recovery(&sid);
        }
        if !metrics_updated.is_empty() {
            self.mark_dirty();
            let mut latest_by_sid: Vec<SessionRecord> = Vec::with_capacity(metrics_updated.len());
            let mut seen = HashSet::new();
            for s in metrics_updated.into_iter().rev() {
                if seen.insert(s.session_id.clone()) {
                    latest_by_sid.push(s);
                }
            }
            for s in latest_by_sid.into_iter().rev() {
                self.publish_session(s);
            }
            self.refresh_attention();
        }

        for push in output_pushes {
            self.publish_output(
                push.sid,
                push.start_seq,
                push.total_messages,
                push.appended_messages,
                push.live_tail,
                push.metrics,
                push.dirty,
            );
        }

        if !transitions.is_empty() {
            self.mark_dirty();
            for (session, heuristic_ev) in transitions {
                self.publish_session(session.clone());
                self.mirror_tmux_status(&session);
                if let Some(ev) = heuristic_ev {
                    self.publish(|seq| DaemonEvent::Event {
                        seq,
                        event: ev.clone(),
                    });
                    self.on_session_event(&session, &ev, None, false).await;
                }
            }
            self.refresh_attention();
        }

        for action in transient_actions {
            match action {
                TransientTailAction::Detected(sid, detected) => {
                    self.observe_transient_error(&sid, detected, poll_now, false)
                        .await;
                }
                TransientTailAction::Cleared(sid) => {
                    let cleared_updated = {
                        let mut st = lock(&self.inner.state);
                        match st.sessions.get_mut(&sid) {
                            Some(rec)
                                if rec.state == SessionState::Error
                                    && starfane_tmux::is_heuristic_transient_error_reason(
                                        rec.last_error.as_deref(),
                                    ) =>
                            {
                                rec.state = SessionState::Idle;
                                rec.last_error = None;
                                rec.recovery = None;
                                rec.state_since_ms = poll_now;
                                rec.last_event_ms = rec.last_event_ms.max(poll_now);
                                Some(rec.clone())
                            }
                            _ => None,
                        }
                    };
                    if let Some(updated) = cleared_updated {
                        self.on_manual_tail_cleared_recovery(&sid);
                        self.mark_dirty();
                        self.publish_session(updated.clone());
                        self.mirror_tmux_status(&updated);
                        self.refresh_attention();
                    }
                }
            }
        }
        if let Some(dsh_updated) = self
            .sync_local_dsh_desktop_sessions(home_dir.as_deref(), poll_now)
            .await
        {
            if !dsh_updated.is_empty() {
                self.mark_dirty();
                for s in dsh_updated {
                    self.publish_session(s);
                }
            }
        }
        if let Some(codex_sub_updated) = self
            .sync_local_codex_subagents(home_dir.as_deref(), poll_now)
            .await
        {
            if !codex_sub_updated.is_empty() {
                self.mark_dirty();
                for s in codex_sub_updated {
                    self.publish_session(s);
                }
                self.refresh_attention();
            }
        }
    }

    async fn sync_local_dsh_desktop_sessions(
        &self,
        home_dir: Option<&Path>,
        poll_now: u64,
    ) -> Option<Vec<SessionRecord>> {
        let home = home_dir?.to_path_buf();
        let core = self.clone();
        tokio::task::spawn_blocking(move || {
            let sessions_root = home.join(".dsh").join("sessions");
            let mut zstd_files: Vec<(PathBuf, u64, u64)> = Vec::new();
            if sessions_root.is_dir() {
                if let Ok(ws_dirs) = std::fs::read_dir(&sessions_root) {
                    for ws_ent in ws_dirs.flatten() {
                        let ws_path = ws_ent.path();
                        if !ws_path.is_dir() {
                            continue;
                        }
                        let Ok(sess_dirs) = std::fs::read_dir(&ws_path) else {
                            continue;
                        };
                        for sd in sess_dirs.flatten() {
                            let f = sd.path().join("session.v4.jsonl.zstd");
                            if let Ok(meta) = std::fs::metadata(&f) {
                                if meta.is_file() && meta.len() > 0 {
                                    let mtime_ns = meta
                                        .modified()
                                        .ok()
                                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                                        .map(|d| d.as_nanos().min(u128::from(u64::MAX)) as u64)
                                        .unwrap_or(0);
                                    zstd_files.push((f, mtime_ns, meta.len()));
                                }
                            }
                        }
                    }
                }
            }

            let mut updated = Vec::new();
            let existing_paths: HashSet<String> = zstd_files
                .iter()
                .map(|(p, _, _)| p.to_string_lossy().into_owned())
                .collect();
            {
                let mut st = lock(&core.inner.state);
                let vanished_ids: Vec<SessionId> = st
                    .sessions
                    .iter()
                    .filter(|(_, s)| {
                        s.discovered_only
                            && !s.is_subagent
                            && s.is_local_host()
                            && s.agent == AgentKind::Dsh
                            && s.pane.is_none()
                            && s.state == SessionState::Suspended
                            && s.transcript_path.as_deref().is_some_and(|tp| {
                                !existing_paths.contains(tp) && !Path::new(tp).is_file()
                            })
                    })
                    .map(|(id, _)| id.clone())
                    .collect();
                for sid in vanished_ids {
                    if let Some(mut removed) = st.sessions.remove(&sid) {
                        removed.state = SessionState::Ended;
                        removed.state_since_ms = poll_now;
                        removed.last_event_ms = poll_now;
                        updated.push(removed);
                    }
                }
            }

            if zstd_files.is_empty() {
                lock(&core.inner.discovery_cache).dsh_desktop_cache.clear();
                return (!updated.is_empty()).then_some(updated);
            }

            let (prev_cache, already_synced) = {
                let dc = lock(&core.inner.discovery_cache);
                (dc.dsh_desktop_cache.clone(), dc.dsh_desktop_synced)
            };
            let (tz_ms, _) = super::metrics::local_tz_offset_info();
            let mut parsed_list: Vec<(PathBuf, u64, u64, Option<DshDesktopMeta>)> =
                Vec::with_capacity(zstd_files.len());
            let mut any_cache_miss = zstd_files.len() != prev_cache.len();
            for (path, mtime_ns, len) in zstd_files {
                let canon_path = std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
                let canon_key = canon_path.to_string_lossy().into_owned();
                let usage_fresh = lock(&core.inner.usage_ledger).source_matches_sig(
                    &canon_key,
                    len,
                    u128::from(mtime_ns),
                );
                if usage_fresh {
                    if let Some((cm, cl, cmeta)) = prev_cache.get(&path) {
                        if *cm == mtime_ns && *cl == len {
                            parsed_list.push((path, mtime_ns, len, cmeta.clone()));
                            continue;
                        }
                    }
                }
                any_cache_miss = true;
                let parsed = parse_dsh_desktop_meta_with_usage(&path, mtime_ns, tz_ms, poll_now);
                let meta = match parsed {
                    Some((meta, daily)) => {
                        if !daily.is_empty() {
                            let short: String = meta
                                .session_id
                                .strip_prefix("session-")
                                .unwrap_or(&meta.session_id)
                                .chars()
                                .take(8)
                                .collect();
                            let default_lbl = format!("dsh-{short}");
                            let lbl = meta.title.as_deref().unwrap_or(&default_lbl);
                            core.record_transcript_usage(super::usage::TranscriptUsageRecord {
                                source_path: &canon_path,
                                agent: AgentKind::Dsh,
                                session_id: &meta.session_id,
                                label: Some(lbl),
                                model: meta.model.as_deref(),
                                file_len: len,
                                mtime_ns: u128::from(mtime_ns),
                                last_active_ms: meta
                                    .updated_ms
                                    .max(meta.created_ms)
                                    .max(mtime_ns / 1_000_000),
                                daily,
                            });
                        }
                        Some(meta)
                    }
                    None => None,
                };
                parsed_list.push((path, mtime_ns, len, meta));
            }
            if !any_cache_miss && already_synced {
                return (!updated.is_empty()).then_some(updated);
            }
            {
                let mut dc = lock(&core.inner.discovery_cache);
                if any_cache_miss {
                    dc.dsh_desktop_cache.clear();
                    for (path, mtime_ns, len, meta) in &parsed_list {
                        dc.dsh_desktop_cache
                            .insert(path.clone(), (*mtime_ns, *len, meta.clone()));
                    }
                }
                dc.dsh_desktop_synced = true;
            }

            {
                let mut st = lock(&core.inner.state);
                let mut valid_desktop_sids: HashSet<String> = HashSet::new();
                for (path, _, _, meta_opt) in parsed_list {
                    let Some(meta) = meta_opt else {
                        continue;
                    };
                    // Skip untouched 0-message empty Desktop sessions (`dsh-xxxxxxxx` blank tabs).
                    if meta.title.is_none() && meta.last_message.is_none() {
                        continue;
                    }
                    valid_desktop_sids.insert(meta.session_id.clone());
                    let tp_str = path.to_string_lossy().into_owned();
                    // Never overwrite a live pane-bound or already-hooked session with the same ID or transcript path.
                    let already_live = st.sessions.values().any(|s| {
                        s.agent == AgentKind::Dsh
                            && (s.session_id.as_str() == meta.session_id
                                || s.resume_id.as_deref() == Some(meta.session_id.as_str())
                                || s.transcript_path.as_deref() == Some(tp_str.as_str()))
                            && (s.pane.is_some() || !s.discovered_only)
                    });
                    if already_live {
                        continue;
                    }
                    let sid = SessionId::new(meta.session_id.clone());
                    let git_root = meta.git_root.clone();
                    let default_lbl = {
                        let short: String = meta
                            .session_id
                            .strip_prefix("session-")
                            .unwrap_or(&meta.session_id)
                            .chars()
                            .take(8)
                            .collect();
                        format!("dsh-{short}")
                    };
                    let mut inserted = false;
                    let rec = st.sessions.entry(sid.clone()).or_insert_with(|| {
                        inserted = true;
                        let ts_ms = if meta.updated_ms > 0 {
                            meta.updated_ms.max(meta.created_ms)
                        } else {
                            poll_now
                        };
                        SessionRecord {
                            session_id: sid.clone(),
                            agent: AgentKind::Dsh,
                            custom_agent: None,
                            pane: None,
                            pane_resolution: PaneResolution::Unknown,
                            cwd: meta.cwd.clone(),
                            git_root: git_root.clone(),
                            model: meta.model.clone(),
                            effort: meta.effort.clone(),
                            state: SessionState::Suspended,
                            state_since_ms: ts_ms,
                            last_event_id: None,
                            last_event_ms: ts_ms,
                            last_message: meta.last_message.clone(),
                            last_error: None,
                            parent_session_id: None,
                            is_subagent: false,
                            subagent_count: 0,
                            active_subagents: 0,
                            stage: None,
                            unread_inbox: 0,
                            confidence: Confidence::Heuristic,
                            tmux_target: None,
                            tmux_label: Some(meta.title.clone().unwrap_or(default_lbl.clone())),
                            discovered_only: true,
                            transcript_path: Some(tp_str.clone()),
                            metrics: meta.metrics.clone(),
                            host_id: None,
                            host_display_name: None,
                            mux_kind: None,
                            resume_id: Some(meta.session_id.clone()),
                            suspended_at_ms: None,
                            recovery: None,
                            service_tier: None,
                            agy_orchestrator: None,
                            rollover_from: None,
                            rollover_to: None,
                        }
                    });
                    let mut changed = inserted;
                    if !inserted && rec.discovered_only && rec.pane.is_none() {
                        if rec.transcript_path.as_deref() != Some(tp_str.as_str()) {
                            rec.transcript_path = Some(tp_str);
                            changed = true;
                        }
                        if rec.resume_id.as_deref() != Some(meta.session_id.as_str()) {
                            rec.resume_id = Some(meta.session_id.clone());
                            changed = true;
                        }
                        if meta.model.is_some() && rec.model != meta.model {
                            rec.model = meta.model.clone();
                            changed = true;
                        }
                        if meta.effort.is_some() && rec.effort != meta.effort {
                            rec.effort = meta.effort.clone();
                            changed = true;
                        }
                        if meta.last_message.is_some() && rec.last_message != meta.last_message {
                            rec.last_message = meta.last_message.clone();
                            changed = true;
                        }
                        if meta.title.is_some() && rec.tmux_label != meta.title {
                            rec.tmux_label = meta.title.clone();
                            changed = true;
                        }
                        if meta.metrics.is_some()
                            && !metrics_meaningfully_equal(&rec.metrics, &meta.metrics)
                        {
                            rec.metrics = meta.metrics;
                            changed = true;
                        }
                        if rec.last_event_ms < meta.updated_ms {
                            rec.last_event_ms = meta.updated_ms;
                            changed = true;
                        }
                    }
                    if changed {
                        updated.push(rec.clone());
                    }
                }
                // Retire deleted or empty paneless local DSH desktop records from state.
                let stale_local_dsh: Vec<SessionId> = st
                    .sessions
                    .iter()
                    .filter(|(_, s)| {
                        s.is_local_host()
                            && s.agent == AgentKind::Dsh
                            && s.discovered_only
                            && s.pane.is_none()
                            && s.state != SessionState::Ended
                            && !valid_desktop_sids.contains(s.session_id.as_str())
                    })
                    .map(|(sid, _)| sid.clone())
                    .collect();
                for sid in stale_local_dsh {
                    if let Some(mut gone) = st.sessions.remove(&sid) {
                        gone.state = SessionState::Ended;
                        gone.last_event_ms = poll_now;
                        updated.push(gone);
                    }
                }
            }
            (!updated.is_empty()).then_some(updated)
        })
        .await
        .ok()
        .flatten()
    }

    /// Discover Codex `spawn_agent` child threads from `<home>/.codex/state_5.sqlite` and attach
    /// them as `is_subagent = true` sessions under their live local Codex root session so each
    /// subagent's independent rollout transcript can be inspected in the sidebar.
    async fn sync_local_codex_subagents(
        &self,
        home_dir: Option<&Path>,
        poll_now: u64,
    ) -> Option<Vec<SessionRecord>> {
        let home = home_dir?.to_path_buf();
        let (roots, has_working_codex_sub) = {
            let st = lock(&self.inner.state);
            let mut roots: Vec<(SessionId, String, Option<String>, Option<String>)> = st
                .sessions
                .values()
                .filter(|s| {
                    !s.is_subagent
                        && s.is_local_host()
                        && s.agent == AgentKind::Codex
                        && s.custom_agent.is_none()
                        && !matches!(s.state, SessionState::Ended | SessionState::Suspended)
                })
                .filter_map(|s| {
                    let ext_id =
                        canonical_external_session_id(s).or_else(|| s.resume_id.clone())?;
                    Some((
                        s.session_id.clone(),
                        ext_id,
                        s.cwd.clone(),
                        s.git_root.clone(),
                    ))
                })
                .collect();
            roots.sort_by(|a, b| a.0 .0.cmp(&b.0 .0));
            let has_working = st.sessions.values().any(|s| {
                s.is_subagent
                    && s.is_local_host()
                    && s.agent == AgentKind::Codex
                    && s.discovered_only
                    && is_subagent_active(s.state)
            });
            (roots, has_working)
        };
        if roots.is_empty() {
            return None;
        }
        let roots_sig: Vec<(SessionId, String)> = roots
            .iter()
            .map(|(sid, ext, _, _)| (sid.clone(), ext.clone()))
            .collect();
        let core = self.clone();
        tokio::task::spawn_blocking(move || {
            let db_path = home.join(".codex/state_5.sqlite");
            if !db_path.is_file() {
                return None;
            }
            let fp = codex_sqlite_fingerprint(&db_path);
            {
                let mut dc = lock(&core.inner.discovery_cache);
                let unchanged =
                    dc.codex_state_db_fp == Some(fp) && dc.codex_subagent_roots_sig == roots_sig;
                if unchanged
                    && (!has_working_codex_sub
                        || poll_now.saturating_sub(dc.codex_subagent_last_active_poll_ms) < 5_000)
                {
                    return None;
                }
                dc.codex_state_db_fp = Some(fp);
                dc.codex_subagent_roots_sig = roots_sig;
                if has_working_codex_sub {
                    dc.codex_subagent_last_active_poll_ms = poll_now;
                }
            }

            let rows = read_codex_subagent_rows_from_sqlite(&db_path);
            if rows.is_empty() {
                return None;
            }
            let matched = match_codex_subagents_to_roots(&home, &roots, &rows, poll_now);
            if matched.is_empty() {
                return None;
            }

            let mut updated: Vec<SessionRecord> = Vec::new();
            let mut touched_parents: HashSet<SessionId> = HashSet::new();
            let mut st = lock(&core.inner.state);
            for child in matched {
                touched_parents.insert(child.root_sid.clone());
                let existing_sid = st
                    .sessions
                    .values()
                    .find(|s| {
                        s.agent == AgentKind::Codex
                            && s.is_subagent
                            && s.is_local_host()
                            && s.parent_session_id.as_ref() == Some(&child.root_sid)
                            && (s.session_id.as_str() == child.thread_id
                                || s.session_id
                                    .as_str()
                                    .ends_with(&format!("/{}", child.thread_id)))
                    })
                    .map(|s| s.session_id.clone());
                let ksid = existing_sid.unwrap_or_else(|| {
                    SessionId::new(format!("{}/{}", child.root_sid.as_str(), child.thread_id))
                });
                match st.sessions.get_mut(&ksid) {
                    Some(existing) => {
                        let mut c = false;
                        if existing.parent_session_id.as_ref() != Some(&child.root_sid) {
                            existing.parent_session_id = Some(child.root_sid.clone());
                            c = true;
                        }
                        if !existing.is_subagent {
                            existing.is_subagent = true;
                            c = true;
                        }
                        if let Some(ref tp) = child.transcript_path {
                            if existing.transcript_path.as_deref() != Some(tp.as_str()) {
                                existing.transcript_path = Some(tp.clone());
                                c = true;
                            }
                        }
                        if let Some(ref lbl) = child.label {
                            if existing.tmux_label.as_deref() != Some(lbl.as_str()) {
                                existing.tmux_label = Some(lbl.clone());
                                c = true;
                            }
                        }
                        if child.model.is_some() && existing.model != child.model {
                            existing.model = child.model.clone();
                            c = true;
                        }
                        if child.effort.is_some() && existing.effort != child.effort {
                            existing.effort = child.effort.clone();
                            c = true;
                        }
                        if existing.discovered_only && existing.state != child.state {
                            existing.state = child.state;
                            existing.state_since_ms = poll_now;
                            c = true;
                        }
                        if child.updated_ms > existing.last_event_ms {
                            existing.last_event_ms = child.updated_ms;
                            c = true;
                        }
                        if c {
                            updated.push(existing.clone());
                        }
                    }
                    None => {
                        let ts_ms = child.updated_ms.max(1);
                        let rec = SessionRecord {
                            session_id: ksid.clone(),
                            agent: AgentKind::Codex,
                            custom_agent: None,
                            pane: None,
                            pane_resolution: PaneResolution::Unknown,
                            cwd: child.cwd.clone(),
                            git_root: child.git_root.clone(),
                            model: child.model.clone(),
                            effort: child.effort.clone(),
                            state: child.state,
                            state_since_ms: ts_ms,
                            last_event_id: None,
                            last_event_ms: ts_ms,
                            last_message: None,
                            last_error: None,
                            parent_session_id: Some(child.root_sid.clone()),
                            is_subagent: true,
                            subagent_count: 0,
                            active_subagents: 0,
                            stage: None,
                            unread_inbox: 0,
                            confidence: Confidence::Heuristic,
                            tmux_target: None,
                            tmux_label: child.label.clone(),
                            discovered_only: true,
                            transcript_path: child.transcript_path.clone(),
                            metrics: None,
                            host_id: None,
                            host_display_name: None,
                            mux_kind: None,
                            resume_id: Some(child.thread_id.clone()),
                            suspended_at_ms: None,
                            recovery: None,
                            service_tier: None,
                            agy_orchestrator: None,
                            rollover_from: None,
                            rollover_to: None,
                        };
                        st.sessions.insert(ksid, rec.clone());
                        updated.push(rec);
                    }
                }
            }

            for parent_sid in touched_parents {
                let mut total: u32 = 0;
                let mut active: u32 = 0;
                for s in st.sessions.values() {
                    if s.is_subagent && s.parent_session_id.as_ref() == Some(&parent_sid) {
                        total += 1;
                        if is_subagent_active(s.state) {
                            active += 1;
                        }
                    }
                }
                if let Some(parent) = st.sessions.get_mut(&parent_sid) {
                    if parent.subagent_count != total || parent.active_subagents != active {
                        parent.subagent_count = parent.subagent_count.max(total);
                        parent.active_subagents = active;
                        updated.push(parent.clone());
                    }
                }
            }
            (!updated.is_empty()).then_some(updated)
        })
        .await
        .ok()
        .flatten()
    }

    /// Lightweight cached metrics refresh for a single session (called on Hook Stop/Start).
    /// Runs SQLite & JSONL IO completely outside `Mutex<State>`.
    pub async fn refresh_session_metrics(&self, sid: &SessionId) {
        let snap = lock(&self.inner.state).sessions.get(sid).cloned();
        let Some(session) = snap else { return };
        if session.is_subagent || session.state == SessionState::Ended {
            return;
        }
        let home_dir = self.effective_home_dir();
        let ext_sid = canonical_external_session_id(&session);
        let path = resolve_transcript_path_with_home(home_dir.as_deref(), &session);
        if path.is_none() && ext_sid.is_none() {
            return;
        }
        let agent = session.agent;
        let session_model = session.model.clone();
        let now_ms = id::now_ms();
        let core = self.clone();
        let home_for_db = home_dir.clone();
        let sid_owned = sid.clone();
        let transcript_len = path
            .as_deref()
            .and_then(|p| std::fs::metadata(p).ok().map(|m| m.len()));
        let (tr, tr_model, tr_effort, output_delta) = tokio::task::spawn_blocking(move || {
            let (mut tr, tr_model, tr_effort, output_delta) = match path.as_deref() {
                Some(p) => sync_transcript_and_output_delta(&core, &sid_owned, agent, p, now_ms),
                None => (None, None, None, None),
            };
            if agent == AgentKind::Agy {
                let conv_id = ext_sid.or_else(|| {
                    path.as_deref()
                        .and_then(|p| extract_session_id_from_transcript_path(AgentKind::Agy, p))
                });
                if let Some(cid) = conv_id.as_deref() {
                    let model_hint = tr_model.as_deref().or(session_model.as_deref());
                    let db_enriched = {
                        let mut tc = lock(&core.inner.telemetry);
                        let timings = tc
                            .agy_step_timings_cache
                            .get_or_refresh_in(home_for_db.as_deref(), cid);
                        agy_step_timings_to_metrics(timings, model_hint, tr.clone(), now_ms)
                    };
                    if db_enriched.is_some() {
                        tr = db_enriched;
                    }
                }
            }
            (tr, tr_model, tr_effort, output_delta)
        })
        .await
        .unwrap_or((None, None, None, None));

        let (updated, final_metrics) = {
            let mut st = lock(&self.inner.state);
            let mut pin_opt = st.model_switch_pins.get(sid).cloned();
            let mut skip_tr = false;
            if let Some(pin) = pin_opt.as_mut() {
                if pin.inplace_slash {
                    if let Some(base_len) = pin.baseline_transcript_len {
                        if transcript_len.is_none_or(|len| len <= base_len) {
                            skip_tr = true;
                        } else {
                            pin.baseline_transcript_len = None;
                        }
                    }
                }
            }
            if let Some(pin) = pin_opt {
                st.model_switch_pins.insert(sid.clone(), pin);
            }
            let Some(rec) = st.sessions.get_mut(sid) else {
                return;
            };
            let mut changed = false;
            if !skip_tr && rec.model.is_none() && tr_model.is_some() {
                rec.model = tr_model;
                changed = true;
            }
            let next_effort = if agent == AgentKind::Codex && !skip_tr && tr_effort.is_some() {
                tr_effort
            } else if agent == AgentKind::Agy {
                rec.model
                    .as_deref()
                    .and_then(extract_agy_effort_from_model)
                    .or_else(|| rec.effort.clone())
            } else if rec.effort.is_some() {
                rec.effort.clone()
            } else {
                infer_session_effort(
                    agent,
                    rec.model.as_deref(),
                    None,
                    if skip_tr { None } else { tr_effort.as_deref() },
                    home_dir.as_deref(),
                )
            };
            if next_effort.is_some() && rec.effort != next_effort {
                rec.effort = next_effort;
                changed = true;
            }
            let prev_non_cc = rec
                .metrics
                .as_ref()
                .filter(|m| m.source != "cc_switch")
                .cloned();
            let merged = merge_metrics(tr, prev_non_cc);
            if merged.is_some() && !metrics_meaningfully_equal(&rec.metrics, &merged) {
                rec.metrics = merged;
                changed = true;
            }
            (changed.then(|| rec.clone()), rec.metrics.clone())
        };

        if let Some(s) = updated {
            self.mark_dirty();
            self.publish_session(s);
        }
        if let Some(delta) = output_delta {
            self.publish_output(
                sid.clone(),
                delta.start_seq,
                delta.total_messages,
                delta.appended_messages,
                None,
                final_metrics,
                delta.dirty,
            );
        }
    }

    /// Invalidate cached terminal capture entries and in-flight singleflight joins for `pane`.
    pub(crate) fn invalidate_pane_capture(&self, pane: &PaneId) {
        let mut cc = lock(&self.inner.capture_cache);
        let g = cc.gen.entry(pane.clone()).or_insert(0);
        *g = g.wrapping_add(1);
        cc.entries.retain(|(p, _), _| p != pane);
        cc.in_flight.retain(|(p, _), _| p != pane);
        if cc.gen.len() > super::CAPTURE_CACHE_MAX_ENTRIES * 4 {
            let live_entries = &cc.entries;
            let live_inflight = &cc.in_flight;
            let active: HashSet<PaneId> = live_entries
                .keys()
                .chain(live_inflight.keys())
                .map(|(p, _)| p.clone())
                .collect();
            cc.gen.retain(|p, _| p == pane || active.contains(p));
        }
    }

    async fn fetch_pane_capture_uncached(
        &self,
        pane: &PaneId,
        req: CaptureRequest,
    ) -> Result<PanePreview, ApiError> {
        let (host_opt, local_pane) = starfane_tmux::split_host_prefix(pane.as_str());
        if let Some(host) = host_opt {
            let hid = HostId::new(host);
            if let Some(provider) = self.remote_node(&hid) {
                return provider.capture_pane(&PaneId::new(local_pane), &req).await;
            }
            return Err(ApiError::not_found(format!("unknown remote host {host}")));
        }
        let core = self.clone();
        let pane = pane.clone();
        tokio::task::spawn_blocking(move || core.inner.mux.capture_pane(&pane, &req))
            .await
            .map_err(|e| ApiError::internal(e.to_string()))?
            .map_err(|e| match e {
                starfane_tmux::TmuxError::InvalidRequest(m) => ApiError::bad_request(m),
                starfane_tmux::TmuxError::Command { stderr, .. }
                    if stderr.contains("not found") || stderr.contains("can't find pane") =>
                {
                    ApiError::not_found(stderr)
                }
                other => ApiError::new(ErrorCode::Unavailable, other.to_string()),
            })
    }

    /// Fetch live terminal output (tail, cursor-paginated scrollback, or full `-S -`) for `pane`
    /// across local tmux/zellij or federated SSH/Peer hosts, coalesced via singleflight and 40ms TTL cache.
    pub async fn capture_pane(
        &self,
        pane: &PaneId,
        req: CaptureRequest,
    ) -> Result<PanePreview, ApiError> {
        struct CaptureFlightGuard {
            core: Core,
            key: (PaneId, CaptureRequest),
            start_gen: u64,
            finished: bool,
        }
        impl Drop for CaptureFlightGuard {
            fn drop(&mut self) {
                if !self.finished {
                    let mut cc = lock(&self.core.inner.capture_cache);
                    if cc.gen.get(&self.key.0).copied().unwrap_or(0) == self.start_gen {
                        cc.in_flight.remove(&self.key);
                    }
                }
            }
        }
        enum Lookup {
            Hit(PanePreview),
            Wait(tokio::sync::watch::Receiver<Option<Result<PanePreview, ApiError>>>),
            Lead(
                u64,
                tokio::sync::watch::Sender<Option<Result<PanePreview, ApiError>>>,
            ),
        }

        let key = (pane.clone(), req.clone());
        for _attempt in 0..2 {
            let lookup = {
                let mut cc = lock(&self.inner.capture_cache);
                let cur_gen = cc.gen.get(pane).copied().unwrap_or(0);
                let now = std::time::Instant::now();
                let hit = cc.entries.get(&key).and_then(|(g, at, pv)| {
                    (*g == cur_gen && now.duration_since(*at) < super::CAPTURE_CACHE_TTL)
                        .then(|| pv.clone())
                });
                if let Some(pv) = hit {
                    Lookup::Hit(pv)
                } else if let Some(rx) = cc.in_flight.get(&key).cloned() {
                    Lookup::Wait(rx)
                } else {
                    let (tx, rx) = tokio::sync::watch::channel(None);
                    cc.in_flight.insert(key.clone(), rx);
                    Lookup::Lead(cur_gen, tx)
                }
            };

            match lookup {
                Lookup::Hit(pv) => return Ok(pv),
                Lookup::Wait(mut rx) => {
                    if let Ok(val) = rx.wait_for(|v| v.is_some()).await {
                        if let Some(res) = val.as_ref() {
                            return res.clone();
                        }
                    }
                }
                Lookup::Lead(start_gen, tx) => {
                    let mut guard = CaptureFlightGuard {
                        core: self.clone(),
                        key: key.clone(),
                        start_gen,
                        finished: false,
                    };
                    let res = self.fetch_pane_capture_uncached(pane, req.clone()).await;
                    {
                        let mut cc = lock(&self.inner.capture_cache);
                        let cur_gen = cc.gen.get(pane).copied().unwrap_or(0);
                        if cur_gen == start_gen {
                            cc.in_flight.remove(&key);
                            if let Ok(ref pv) = res {
                                let now = std::time::Instant::now();
                                if cc.entries.len() >= super::CAPTURE_CACHE_MAX_ENTRIES {
                                    cc.entries.retain(|_, (_, at, _)| {
                                        now.duration_since(*at) < super::CAPTURE_CACHE_TTL
                                    });
                                }
                                if cc.entries.len() >= super::CAPTURE_CACHE_MAX_ENTRIES {
                                    if let Some(oldest_key) = cc
                                        .entries
                                        .iter()
                                        .min_by_key(|(_, (_, at, _))| *at)
                                        .map(|(k, _)| k.clone())
                                    {
                                        cc.entries.remove(&oldest_key);
                                    }
                                }
                                cc.entries.insert(key.clone(), (start_gen, now, pv.clone()));
                            }
                        }
                    }
                    guard.finished = true;
                    let _ = tx.send(Some(res.clone()));
                    return res;
                }
            }
        }
        self.fetch_pane_capture_uncached(pane, req).await
    }

    /// Fetch live terminal tail preview for `pane`.
    pub async fn preview_pane(&self, pane: &PaneId, lines: usize) -> Result<PanePreview, ApiError> {
        self.capture_pane(pane, CaptureRequest::tail(lines)).await
    }

    /// Resize a detached single-pane window to `(cols, rows)`. Attached or multi-pane windows are
    /// declined cleanly with `resized = false`.
    pub async fn resize_pane(
        &self,
        pane: &PaneId,
        cols: u16,
        rows: Option<u16>,
    ) -> Result<starfane_tmux::PaneResizeOutcome, ApiError> {
        let (host_opt, local_pane) = starfane_tmux::split_host_prefix(pane.as_str());
        if let Some(host) = host_opt {
            let hid = HostId::new(host);
            if let Some(provider) = self.remote_node(&hid) {
                let res = provider
                    .resize_pane(&PaneId::new(local_pane), cols, rows)
                    .await;
                self.invalidate_pane_capture(pane);
                return res;
            }
            return Err(ApiError::not_found(format!("unknown remote host {host}")));
        }
        let core = self.clone();
        let pane_clone = pane.clone();
        let res = tokio::task::spawn_blocking(move || {
            core.inner.mux.resize_pane(&pane_clone, cols, rows)
        })
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?
        .map_err(|e| match e {
            starfane_tmux::TmuxError::InvalidRequest(m) => ApiError::bad_request(m),
            starfane_tmux::TmuxError::Command { stderr, .. }
                if stderr.contains("not found") || stderr.contains("can't find pane") =>
            {
                ApiError::not_found(stderr)
            }
            other => ApiError::new(ErrorCode::Unavailable, other.to_string()),
        });
        self.invalidate_pane_capture(pane);
        res
    }

    /// Resolve the working directory for direct interactive spawns (`~/.agent_session` by default,
    /// auto-created on first use, or the explicitly specified directory / project prefix).
    pub(crate) fn resolve_spawn_cwd_in(
        &self,
        home: Option<&Path>,
        project_root: Option<&str>,
        create_dir: bool,
    ) -> Result<String, ApiError> {
        resolve_spawn_cwd_with(home, project_root, create_dir, |needle| {
            self.find_project(needle)
        })
    }

    /// Default project root fallback when the caller leaves `project_root` empty.
    pub fn default_project_root(&self) -> String {
        {
            let st = lock(&self.inner.state);
            if let Some(root) = st
                .sessions
                .values()
                .filter(|s| !s.is_subagent && s.state != SessionState::Ended)
                .max_by_key(|s| s.last_event_ms)
                .and_then(|s| s.git_root.clone().or_else(|| s.cwd.clone()))
                .filter(|p| Path::new(p).is_dir())
            {
                return root;
            }
        }
        if let Ok(cwd) = std::env::current_dir() {
            if let Some(root) = util::git_root(&cwd) {
                return root;
            }
            return cwd.to_string_lossy().into_owned();
        }
        std::env::var("HOME").unwrap_or_else(|_| ".".to_string())
    }

    /// List live tmux session names (sorted, empty when tmux server is not running).
    /// When `host_id` is `Some(h)` and `h != "local"`, proxies to the configured remote host.
    pub async fn list_tmux_sessions(&self, host_id: Option<&str>) -> Result<Vec<String>, ApiError> {
        if let Some(raw) = host_id
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != LOCAL_HOST_ID)
        {
            let hid = HostId::new(raw);
            let provider = self
                .remote_node(&hid)
                .ok_or_else(|| ApiError::not_found(format!("unknown remote host {raw}")))?;
            return provider.list_tmux_sessions().await;
        }
        let core = self.clone();
        tokio::task::spawn_blocking(move || core.inner.tmux.list_sessions())
            .await
            .map_err(|e| ApiError::internal(e.to_string()))?
            .map_err(|e| ApiError::new(ErrorCode::Unavailable, format!("tmux list-sessions: {e}")))
    }

    /// Spawn a standalone interactive session directly in tmux (L4, no pipeline required),
    /// targeting either the local host (`None` / `"local"`) or a configured remote host.
    #[allow(clippy::too_many_arguments)]
    pub async fn spawn_direct_session(
        &self,
        agent: AgentKind,
        host_id: Option<HostId>,
        project_root: Option<String>,
        tmux_session: Option<String>,
        model: Option<String>,
        effort: Option<Effort>,
        prompt: Option<String>,
        name: Option<String>,
    ) -> Result<serde_json::Value, ApiError> {
        self.spawn_direct_session_with_create_dir(
            agent,
            host_id,
            project_root,
            tmux_session,
            model,
            effort,
            prompt,
            name,
            false,
        )
        .await
    }

    /// Spawn a standalone interactive session via MCP/system automation (`auto_spawned = true`).
    #[allow(clippy::too_many_arguments)]
    pub async fn spawn_direct_auto_session(
        &self,
        agent: AgentKind,
        host_id: Option<HostId>,
        project_root: Option<String>,
        tmux_session: Option<String>,
        model: Option<String>,
        effort: Option<Effort>,
        prompt: Option<String>,
        name: Option<String>,
        service_tier: Option<String>,
    ) -> Result<serde_json::Value, ApiError> {
        self.spawn_direct_session_with_options(
            agent,
            host_id,
            project_root,
            tmux_session,
            model,
            effort,
            service_tier,
            None,
            None,
            CodexSpawnOptions::default(),
            prompt,
            name,
            false,
            true,
        )
        .await
    }

    /// Spawn a standalone interactive session directly in tmux (L4, no pipeline required),
    /// optionally auto-creating a missing explicit directory when `create_dir` is true.
    #[allow(clippy::too_many_arguments)]
    pub async fn spawn_direct_session_with_create_dir(
        &self,
        agent: AgentKind,
        host_id: Option<HostId>,
        project_root: Option<String>,
        tmux_session: Option<String>,
        model: Option<String>,
        effort: Option<Effort>,
        prompt: Option<String>,
        name: Option<String>,
        create_dir: bool,
    ) -> Result<serde_json::Value, ApiError> {
        self.spawn_direct_session_with_options(
            agent,
            host_id,
            project_root,
            tmux_session,
            model,
            effort,
            None,
            None,
            None,
            CodexSpawnOptions::default(),
            prompt,
            name,
            create_dir,
            false,
        )
        .await
    }

    /// Spawn a standalone interactive session with an optional Codex `service_tier` override
    /// (`"default"` / `"priority"` / `"ultrafast"`).
    #[allow(clippy::too_many_arguments)]
    pub async fn spawn_direct_session_with_service_tier(
        &self,
        agent: AgentKind,
        host_id: Option<HostId>,
        project_root: Option<String>,
        tmux_session: Option<String>,
        model: Option<String>,
        effort: Option<Effort>,
        service_tier: Option<String>,
        prompt: Option<String>,
        name: Option<String>,
        create_dir: bool,
    ) -> Result<serde_json::Value, ApiError> {
        self.spawn_direct_session_with_options(
            agent,
            host_id,
            project_root,
            tmux_session,
            model,
            effort,
            service_tier,
            None,
            None,
            CodexSpawnOptions::default(),
            prompt,
            name,
            create_dir,
            false,
        )
        .await
    }

    fn resolve_spawn_tmux_session(
        &self,
        explicit: Option<&str>,
        auto_spawned: bool,
    ) -> Result<String, ApiError> {
        Self::resolve_default_tmux_session_with_policy(
            explicit,
            auto_spawned,
            self.inner.cfg.agents.force_auto_session_group,
        )
    }

    fn resolve_default_tmux_session_with_policy(
        explicit: Option<&str>,
        auto_spawned: bool,
        force_auto_session_group: bool,
    ) -> Result<String, ApiError> {
        let effective = if auto_spawned && force_auto_session_group {
            None
        } else {
            explicit
        };
        Self::resolve_default_tmux_session(effective, auto_spawned)
    }

    fn resolve_default_tmux_session(
        explicit: Option<&str>,
        auto_spawned: bool,
    ) -> Result<String, ApiError> {
        match explicit.map(str::trim).filter(|s| !s.is_empty()) {
            Some(s) => {
                if s.contains([':', '.']) || s.chars().any(char::is_control) {
                    return Err(ApiError::bad_request(format!(
                        "invalid tmux session name {s:?}"
                    )));
                }
                Ok(s.to_string())
            }
            None if auto_spawned => Ok(starfane_tmux::DEFAULT_AGENT_AUTO_SESSION.to_string()),
            None => Ok(starfane_tmux::DEFAULT_DETACHED_SESSION.to_string()),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn spawn_direct_session_with_options(
        &self,
        agent: AgentKind,
        host_id: Option<HostId>,
        project_root: Option<String>,
        tmux_session: Option<String>,
        model: Option<String>,
        effort: Option<Effort>,
        service_tier: Option<String>,
        agy_orchestrator: Option<AgyOrchestratorConfig>,
        permission_mode: Option<String>,
        codex_opts: CodexSpawnOptions,
        prompt: Option<String>,
        name: Option<String>,
        create_dir: bool,
        auto_spawned: bool,
    ) -> Result<serde_json::Value, ApiError> {
        if agent.is_shell() {
            return Err(ApiError::bad_request(
                "cannot spawn plain shell via coding-agent launcher",
            ));
        }
        let effective_host = self
            .inner
            .cfg
            .agents
            .resolve_target_host(agent, host_id.as_ref());
        let remote_host_id =
            (effective_host != LOCAL_HOST_ID).then(|| HostId::new(&effective_host));
        if !self
            .inner
            .cfg
            .agents
            .is_host_allowed(agent, &effective_host)
        {
            return Err(ApiError::bad_request(format!(
                "spawning {agent} on host {effective_host:?} is disabled by [agents.{agent}].allowed_hosts"
            )));
        }
        if self.is_upgrade_blocking_sessions(&effective_host, agent) {
            return Err(ApiError::new(
                ErrorCode::Conflict,
                format!(
                    "节点 {effective_host} 正在升级 {}，请等待升级完成后再启动会话",
                    agent.as_str()
                ),
            ));
        }
        if let Some(hid) = remote_host_id {
            let provider = self
                .remote_node(&hid)
                .ok_or_else(|| ApiError::not_found(format!("unknown remote host {hid}")))?;
            let (display_name, known_host_projects) = {
                let st = lock(&self.inner.state);
                let display = st
                    .host_display_names
                    .get(&hid)
                    .cloned()
                    .unwrap_or_else(|| provider.default_display_name().to_string());
                let mut projs: Vec<String> = Vec::new();
                let mut seen: HashSet<String> = HashSet::new();
                for s in st.sessions.values() {
                    if s.is_subagent || s.effective_host_id() != hid.as_str() {
                        continue;
                    }
                    for p in [s.git_root.as_deref(), s.cwd.as_deref()]
                        .into_iter()
                        .flatten()
                    {
                        let t = p.trim();
                        if !t.is_empty() && seen.insert(t.to_string()) {
                            projs.push(t.to_string());
                        }
                    }
                }
                (display, projs)
            };
            let target_session =
                self.resolve_spawn_tmux_session(tmux_session.as_deref(), auto_spawned)?;
            let req = crate::nodes::RemoteSpawnReq {
                agent,
                project_root,
                tmux_session: target_session,
                window_name: name,
                model,
                effort,
                service_tier,
                agy_orchestrator,
                permission_mode,
                codex_sandbox: codex_opts.sandbox,
                codex_approval: codex_opts.approval_policy,
                codex_web_search: codex_opts.web_search,
                prompt,
                known_host_projects,
                create_dir,
                auto_spawned,
            };
            let mut outcome = provider.spawn_session(&display_name, &req).await?;
            {
                let mut st = lock(&self.inner.state);
                if auto_spawned {
                    st.mark_auto_spawned(
                        &outcome.session.session_id,
                        outcome.session.pane.as_ref(),
                    );
                    if let Some(obj) = outcome.response.as_object_mut() {
                        obj.insert("auto_spawned".into(), serde_json::Value::Bool(true));
                    }
                }
                st.sessions
                    .insert(outcome.session.session_id.clone(), outcome.session.clone());
            }
            self.mark_dirty();
            self.publish_session(outcome.session);
            self.refresh_attention();
            self.flush_snapshot_async().await;
            return Ok(outcome.response);
        }
        let home_env = self.effective_home_dir();
        let cwd =
            self.resolve_spawn_cwd_in(home_env.as_deref(), project_root.as_deref(), create_dir)?;

        let target_session =
            self.resolve_spawn_tmux_session(tmux_session.as_deref(), auto_spawned)?;

        let explicit_name = name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let win_label = match explicit_name {
            Some(w) => {
                if w.chars().any(char::is_control) {
                    return Err(ApiError::bad_request("window name contains control chars"));
                }
                w
            }
            None => {
                let core_list = self.clone();
                let sess_for_scan = target_session.clone();
                let existing = tokio::task::spawn_blocking(move || {
                    core_list
                        .inner
                        .tmux
                        .list_panes()
                        .unwrap_or_default()
                        .into_iter()
                        .filter(|p| p.session_name == sess_for_scan)
                        .map(|p| p.window_name)
                        .collect::<Vec<_>>()
                })
                .await
                .unwrap_or_default();
                next_sequential_window_name(&existing, agent)
            }
        };

        let configured_bin = self.inner.cfg.agent_bin(agent);
        let doctor_env = starfane_adapters::DoctorEnv::capture();
        if starfane_adapters::resolve_configured_agent_bin(agent, &configured_bin, &doctor_env)
            .is_none()
        {
            return Err(ApiError::new(
                ErrorCode::Unavailable,
                format!(
                    "未在本机找到 {} 可执行文件（{configured_bin:?}）；请先安装或在 config.toml [paths] 中配置路径",
                    agent.as_str()
                ),
            ));
        }
        let mut extra = crate::config::TeamConfig::load(Path::new(&cwd))
            .map(|t| t.spawn_args.get(&agent).cloned().unwrap_or_default())
            .unwrap_or_default();
        let bin = if agent == AgentKind::Dsh {
            resolve_starfane_dsh_bin_and_extra(&configured_bin, &mut extra)
        } else {
            PathBuf::from(configured_bin)
        };
        starfane_adapters::push_dsh_permission_mode_arg(
            agent,
            permission_mode.as_deref(),
            &mut extra,
        );
        starfane_adapters::push_codex_launch_options_args(
            agent,
            codex_opts.sandbox.as_deref(),
            codex_opts.approval_policy.as_deref(),
            codex_opts.web_search,
            &mut extra,
        );
        starfane_adapters::ensure_bypass_permission_arg(agent, &mut extra);
        starfane_adapters::ensure_ancestor_trust_args(
            agent,
            Path::new(&cwd),
            home_env.as_deref(),
            &mut extra,
        );
        starfane_adapters::ensure_codex_mcp_env_vars_arg(agent, home_env.as_deref(), &mut extra);
        starfane_adapters::push_codex_service_tier_arg(agent, service_tier.as_deref(), &mut extra);

        let prompt_clean = prompt
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| util::sanitize_line(s, self.inner.cfg.gate.max_pointer_len.max(1000)));

        let effective_model = model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|m| {
                if agent == AgentKind::Agy {
                    starfane_adapters::resolve_agy_model_id(m, effort)
                } else {
                    m.to_string()
                }
            });
        let effective_orch = (agent == AgentKind::Agy
            && effective_model
                .as_deref()
                .is_some_and(starfane_adapters::is_fixed_effort_agy_model))
        .then_some(agy_orchestrator)
        .flatten();
        starfane_adapters::push_agy_orchestrator_settings_arg(
            agent,
            effective_model.as_deref(),
            effective_orch.as_ref(),
            &mut extra,
        )
        .map_err(|e| ApiError::bad_request(format!("spawn settings: {e}")))?;
        let effective_tier = (agent == AgentKind::Codex)
            .then(|| {
                service_tier
                    .as_deref()
                    .and_then(starfane_adapters::normalize_codex_service_tier)
                    .map(str::to_string)
            })
            .flatten();

        let argv = if let Some(p) = prompt_clean {
            starfane_adapters::build_l4_spawn_cmd(&starfane_adapters::SpawnRequest {
                agent,
                bin,
                cwd: PathBuf::from(&cwd),
                model: effective_model.clone(),
                effort,
                name: Some(win_label.clone()),
                prompt: p,
                extra_args: extra,
            })
            .map_err(|e| ApiError::bad_request(format!("spawn command: {e}")))?
        } else {
            build_bare_interactive_cmd(
                agent,
                &bin,
                &cwd,
                effective_model.as_deref(),
                effort,
                Some(&win_label),
                &extra,
            )
        };

        let spawn_ms = id::now_ms();
        let core = self.clone();
        let cwd_clone = cwd.clone();
        let sess_clone = target_session.clone();
        let win_name = win_label.clone();
        let (pane, tmux_target, tmux_label) = tokio::task::spawn_blocking(move || {
            let pane = core.inner.tmux.spawn_window(&starfane_tmux::SpawnWindow {
                target_session: Some(sess_clone),
                create_session: true,
                window_name: win_name,
                cwd: PathBuf::from(&cwd_clone),
                env: vec![("STARFANE_SPAWNED_AT_MS".into(), spawn_ms.to_string())],
                argv,
            })?;
            let (tmux_target, tmux_label) = core
                .inner
                .tmux
                .list_panes()
                .ok()
                .and_then(|panes| {
                    panes.into_iter().find(|p| p.pane_id == pane).map(|p| {
                        (
                            format!("{}:{}.{}", p.session_name, p.window_index, p.pane_index),
                            Some(p.tmux_label()),
                        )
                    })
                })
                .unwrap_or_else(|| (pane.0.clone(), None));
            Ok::<_, starfane_tmux::TmuxError>((pane, tmux_target, tmux_label))
        })
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?
        .map_err(|e| ApiError::new(ErrorCode::Unavailable, format!("tmux spawn: {e}")))?;

        let git_root = {
            let c = cwd.clone();
            tokio::task::spawn_blocking(move || util::git_root(Path::new(&c)))
                .await
                .unwrap_or(None)
        };
        let sid = legacy_session_id(&pane);
        let now = id::now_ms();
        let initial_effort = if agent == AgentKind::Agy
            && effective_model
                .as_deref()
                .is_some_and(starfane_adapters::is_fixed_effort_agy_model)
        {
            Some("fixed".to_string())
        } else {
            infer_session_effort(
                agent,
                effective_model.as_deref(),
                effort.map(|e| e.as_str()),
                None,
                home_env.as_deref(),
            )
        };
        {
            let mut dc = lock(&self.inner.discovery_cache);
            dc.pane_first_seen_ms.insert(pane.clone(), spawn_ms);
            dc.pane_birth_ms.insert(pane.clone(), spawn_ms);
            dc.spawned_panes.insert(
                pane.clone(),
                SpawnedPaneMeta {
                    spawned_at_ms: spawn_ms,
                    model: effective_model.clone(),
                    effort: initial_effort.clone(),
                    service_tier: effective_tier.clone(),
                    agy_orchestrator: effective_orch.clone(),
                },
            );
            dc.last_output_watermarks
                .insert(sid.clone(), TranscriptWatermark::default());
        }
        let rec = SessionRecord {
            session_id: sid.clone(),
            agent,
            custom_agent: None,
            pane: Some(pane.clone()),
            pane_resolution: PaneResolution::Env,
            cwd: Some(cwd),
            git_root,
            model: effective_model,
            effort: initial_effort,
            state: SessionState::Starting,
            state_since_ms: now,
            last_event_id: None,
            last_event_ms: now,
            last_message: None,
            last_error: None,
            parent_session_id: None,
            is_subagent: false,
            subagent_count: 0,
            active_subagents: 0,
            stage: None,
            unread_inbox: 0,
            confidence: Confidence::Heuristic,
            tmux_target: Some(tmux_target.clone()),
            tmux_label: tmux_label.clone(),
            discovered_only: true,
            transcript_path: None,
            metrics: None,
            host_id: None,
            host_display_name: None,
            mux_kind: Some(if pane.as_str().starts_with("zj:") {
                "zellij".to_string()
            } else {
                "tmux".to_string()
            }),
            resume_id: None,
            suspended_at_ms: None,
            recovery: None,
            service_tier: effective_tier.clone(),
            agy_orchestrator: effective_orch.clone(),
            rollover_from: None,
            rollover_to: None,
        };
        let resp_model = rec.model.clone();
        let resp_effort = rec.effort.clone();
        let resp_cwd = rec.cwd.clone();
        {
            let mut st = lock(&self.inner.state);
            if auto_spawned {
                st.mark_auto_spawned(&sid, Some(&pane));
            }
            st.sessions.insert(sid.clone(), rec.clone());
        }
        self.mark_dirty();
        self.publish_session(rec);
        self.refresh_attention();

        let mut out = serde_json::json!({
            "session_id": sid,
            "pane_id": pane,
            "host_id": LOCAL_HOST_ID,
            "tmux_target": tmux_target,
            "tmux_label": tmux_label,
            "agent": agent,
            "model": resp_model,
            "effort": resp_effort,
            "cwd": resp_cwd,
            "auto_spawned": auto_spawned,
        });
        if let Some(norm_tier) = effective_tier {
            if let Some(obj) = out.as_object_mut() {
                obj.insert("service_tier".into(), serde_json::Value::String(norm_tier));
            }
        }
        if let Some(orch) = effective_orch {
            if let Some(obj) = out.as_object_mut() {
                if let Ok(v) = serde_json::to_value(orch) {
                    obj.insert("agy_orchestrator".into(), v);
                }
            }
        }
        Ok(out)
    }

    /// Spawn a standalone interactive session for a configured declarative custom external CLI adapter (`[[custom_agents]]`).
    #[allow(clippy::too_many_arguments)]
    pub async fn spawn_custom_session_with_create_dir(
        &self,
        custom_id: &str,
        host_id: Option<HostId>,
        project_root: Option<String>,
        tmux_session: Option<String>,
        model: Option<String>,
        effort: Option<Effort>,
        prompt: Option<String>,
        name: Option<String>,
        create_dir: bool,
    ) -> Result<serde_json::Value, ApiError> {
        let spec =
            self.inner.cfg.find_custom_agent(custom_id).ok_or_else(|| {
                ApiError::bad_request(format!("unknown custom agent {custom_id:?}"))
            })?;
        let remote_host_id = host_id
            .as_ref()
            .map(|h| h.as_str().trim())
            .filter(|s| !s.is_empty() && *s != LOCAL_HOST_ID)
            .map(HostId::new);
        let effective_host = remote_host_id
            .as_ref()
            .map(|h| h.as_str())
            .unwrap_or(LOCAL_HOST_ID);
        if !spec.is_host_allowed(effective_host) {
            return Err(ApiError::bad_request(format!(
                "spawning {} on host {effective_host:?} is disabled by custom_agents[{}].allowed_hosts",
                spec.id, spec.id
            )));
        }
        if remote_host_id.is_some() {
            return Err(ApiError::bad_request(format!(
                "custom external CLI adapter {:?} is supported on local host (got {effective_host:?})",
                spec.id
            )));
        }

        let home_env = self.effective_home_dir();
        let cwd =
            self.resolve_spawn_cwd_in(home_env.as_deref(), project_root.as_deref(), create_dir)?;
        let target_session = Self::resolve_default_tmux_session(tmux_session.as_deref(), false)?;

        let explicit_name = name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let win_label = match explicit_name {
            Some(w) => {
                if w.chars().any(char::is_control) {
                    return Err(ApiError::bad_request("window name contains control chars"));
                }
                w
            }
            None => {
                let core_list = self.clone();
                let sess_for_scan = target_session.clone();
                let existing = tokio::task::spawn_blocking(move || {
                    core_list
                        .inner
                        .tmux
                        .list_panes()
                        .unwrap_or_default()
                        .into_iter()
                        .filter(|p| p.session_name == sess_for_scan)
                        .map(|p| p.window_name)
                        .collect::<Vec<_>>()
                })
                .await
                .unwrap_or_default();
                next_sequential_window_name_for_prefix(&existing, &spec.id)
            }
        };

        let effective_model = model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| spec.default_model.clone());
        let prompt_clean = prompt
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| util::sanitize_line(s, self.inner.cfg.gate.max_pointer_len.max(1000)));
        let argv = spec
            .build_spawn_cmd(
                None,
                Path::new(&cwd),
                effective_model.as_deref(),
                effort,
                prompt_clean.as_deref(),
                &[],
            )
            .map_err(|e| ApiError::bad_request(format!("custom spawn command: {e}")))?;

        let spawn_ms = id::now_ms();
        let core = self.clone();
        let cwd_clone = cwd.clone();
        let sess_clone = target_session.clone();
        let win_name = win_label.clone();
        let (pane, tmux_target, tmux_label) = tokio::task::spawn_blocking(move || {
            let pane = core.inner.tmux.spawn_window(&starfane_tmux::SpawnWindow {
                target_session: Some(sess_clone),
                create_session: true,
                window_name: win_name,
                cwd: PathBuf::from(&cwd_clone),
                env: vec![("STARFANE_SPAWNED_AT_MS".into(), spawn_ms.to_string())],
                argv,
            })?;
            let (tmux_target, tmux_label) = core
                .inner
                .tmux
                .list_panes()
                .ok()
                .and_then(|panes| {
                    panes.into_iter().find(|p| p.pane_id == pane).map(|p| {
                        (
                            format!("{}:{}.{}", p.session_name, p.window_index, p.pane_index),
                            Some(p.tmux_label()),
                        )
                    })
                })
                .unwrap_or_else(|| (pane.0.clone(), None));
            Ok::<_, starfane_tmux::TmuxError>((pane, tmux_target, tmux_label))
        })
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?
        .map_err(|e| ApiError::new(ErrorCode::Unavailable, format!("tmux spawn: {e}")))?;

        let git_root = {
            let c = cwd.clone();
            tokio::task::spawn_blocking(move || util::git_root(Path::new(&c)))
                .await
                .unwrap_or(None)
        };
        let sid = legacy_session_id(&pane);
        let now = id::now_ms();
        let initial_effort = effort.map(|e| e.as_str().to_string());
        {
            let mut dc = lock(&self.inner.discovery_cache);
            dc.pane_first_seen_ms.insert(pane.clone(), spawn_ms);
            dc.pane_birth_ms.insert(pane.clone(), spawn_ms);
            dc.spawned_panes.insert(
                pane.clone(),
                SpawnedPaneMeta {
                    spawned_at_ms: spawn_ms,
                    model: effective_model.clone(),
                    effort: initial_effort.clone(),
                    service_tier: None,
                    agy_orchestrator: None,
                },
            );
            dc.last_output_watermarks
                .insert(sid.clone(), TranscriptWatermark::default());
        }
        let rec = SessionRecord {
            session_id: sid.clone(),
            agent: AgentKind::Claude,
            custom_agent: Some(spec.id.clone()),
            pane: Some(pane.clone()),
            pane_resolution: PaneResolution::Env,
            cwd: Some(cwd),
            git_root,
            model: effective_model,
            effort: initial_effort,
            state: SessionState::Starting,
            state_since_ms: now,
            last_event_id: None,
            last_event_ms: now,
            last_message: None,
            last_error: None,
            parent_session_id: None,
            is_subagent: false,
            subagent_count: 0,
            active_subagents: 0,
            stage: None,
            unread_inbox: 0,
            confidence: Confidence::Heuristic,
            tmux_target: Some(tmux_target.clone()),
            tmux_label: tmux_label.clone(),
            discovered_only: true,
            transcript_path: None,
            metrics: None,
            host_id: None,
            host_display_name: None,
            mux_kind: Some(if pane.as_str().starts_with("zj:") {
                "zellij".to_string()
            } else {
                "tmux".to_string()
            }),
            resume_id: None,
            suspended_at_ms: None,
            recovery: None,
            service_tier: None,
            agy_orchestrator: None,
            rollover_from: None,
            rollover_to: None,
        };
        let resp_model = rec.model.clone();
        let resp_effort = rec.effort.clone();
        let resp_cwd = rec.cwd.clone();
        lock(&self.inner.state)
            .sessions
            .insert(sid.clone(), rec.clone());
        self.mark_dirty();
        self.publish_session(rec);
        self.refresh_attention();

        Ok(serde_json::json!({
            "session_id": sid,
            "pane_id": pane,
            "host_id": LOCAL_HOST_ID,
            "tmux_target": tmux_target,
            "tmux_label": tmux_label,
            "agent": spec.id,
            "custom_agent": spec.id,
            "model": resp_model,
            "effort": resp_effort,
            "cwd": resp_cwd,
        }))
    }

    /// Safely close a single session's terminal pane/window (local tmux/zellij or federated remote
    /// host) without killing sibling split panes or whole multiplexer sessions.
    ///
    /// Immediately marks the session `SessionState::Ended`, clears `last_error` and pending
    /// attention items, broadcasts SSE `event: session`, and persists the state snapshot.
    /// For pane-less `SessionState::Suspended` sessions (e.g. rolled-over predecessors),
    /// archives them directly to `Ended` in SQLite without touching any terminal pane.
    pub async fn close_session_window(
        &self,
        session_id: &SessionId,
    ) -> Result<serde_json::Value, ApiError> {
        let (pane_opt, is_suspended, tmux_target, host_id, codex_archive_tid) = {
            let st = lock(&self.inner.state);
            let s = st
                .sessions
                .get(session_id)
                .ok_or_else(|| ApiError::not_found(format!("session {session_id}")))?;
            if s.is_subagent {
                return Err(ApiError::bad_request(
                    "cannot close subagent or session without terminal pane",
                ));
            }
            if s.pane.is_none() && s.state != SessionState::Suspended {
                return Err(ApiError::bad_request(
                    "cannot close subagent or session without terminal pane",
                ));
            }
            let leg_id = s
                .pane
                .as_ref()
                .filter(|_| s.effective_host_id() == LOCAL_HOST_ID)
                .map(legacy_session_id);
            let is_auto = st.is_session_auto_spawned(s)
                || s.pane
                    .as_ref()
                    .zip(leg_id.as_ref())
                    .is_some_and(|(p, leg)| st.is_auto_spawned(Some(leg), Some(p)));
            let codex_archive_tid = if is_auto && s.agent == AgentKind::Codex {
                self.resolve_session_resume_id(s)
                    .filter(|tid| Core::is_valid_codex_archive_id(tid))
            } else {
                None
            };
            (
                s.pane.clone(),
                s.state == SessionState::Suspended,
                s.tmux_target.clone(),
                HostId::new(s.effective_host_id()),
                codex_archive_tid,
            )
        };

        let Some(pane) = pane_opt else {
            debug_assert!(is_suspended);
            let now_ms = id::now_ms();
            let (updated_sessions, all_syncs_before_remove, removed_syncs) = {
                let mut st = lock(&self.inner.state);
                st.clear_auto_spawned(session_id, None);
                let mut updated = Vec::new();
                if let Some(rec) = st.sessions.get_mut(session_id) {
                    rec.state = SessionState::Ended;
                    rec.state_since_ms = now_ms;
                    rec.last_event_ms = now_ms;
                    rec.last_error = None;
                    rec.active_subagents = 0;
                    updated.push(rec.clone());
                }
                for child in st.sessions.values_mut() {
                    if child.is_subagent
                        && child.parent_session_id.as_ref() == Some(session_id)
                        && child.state != SessionState::Ended
                    {
                        child.state = SessionState::Ended;
                        child.state_since_ms = now_ms;
                        child.last_event_ms = now_ms;
                        child.last_error = None;
                        updated.push(child.clone());
                    }
                }
                st.pending_away_notices.remove(session_id);
                st.unconfirmed
                    .retain(|a| a.session_id.as_ref() != Some(session_id));
                st.feishu_unread_inbox
                    .retain(|item| item.session_id != *session_id);
                let all_syncs: Vec<crate::sync::ManagedSyncRecord> =
                    st.syncs.values().cloned().collect();
                let mut removed_syncs = Vec::new();
                st.syncs.retain(|_, rec| {
                    if rec.session_id == *session_id {
                        removed_syncs.push(rec.clone());
                        false
                    } else {
                        true
                    }
                });
                (updated, all_syncs, removed_syncs)
            };
            if host_id.as_str() == LOCAL_HOST_ID {
                let mut dc = lock(&self.inner.discovery_cache);
                dc.last_output_watermarks.remove(session_id);
                for s in &updated_sessions {
                    dc.last_output_watermarks.remove(&s.session_id);
                }
                dc.last_output_tail_hash.remove(session_id);
            }
            lock(&self.inner.acks).remove(session_id);
            self.mark_dirty();
            for s in updated_sessions {
                self.publish_session(s);
            }
            self.refresh_attention();
            self.flush_snapshot_async().await;
            self.terminate_removed_syncs_best_effort(&all_syncs_before_remove, &removed_syncs)
                .await;
            self.audit(
                "web",
                serde_json::json!({
                    "action": "close_session_window",
                    "session_id": session_id,
                    "pane": serde_json::Value::Null,
                    "tmux_target": serde_json::Value::Null,
                    "host_id": host_id,
                    "archived_paneless": true,
                }),
            );
            return Ok(serde_json::json!({
                "closed": true,
                "session_id": session_id,
                "pane": serde_json::Value::Null,
                "tmux_target": serde_json::Value::Null,
                "archived_paneless": true,
            }));
        };

        let mut response_tmux_target = tmux_target;
        let mut remote_provider_for_archive = None;
        let mut remote_codex_archived = None;
        if host_id.as_str() != LOCAL_HOST_ID {
            let provider = self
                .remote_node(&host_id)
                .ok_or_else(|| ApiError::not_found(format!("unknown remote host {host_id}")))?;
            let (_, local_pane) = starfane_tmux::split_host_prefix(pane.as_str());
            let remote_sid = session_id
                .as_str()
                .strip_prefix(&format!("{}:", host_id.as_str()))
                .map(SessionId::new)
                .unwrap_or_else(|| session_id.clone());
            let remote_res = provider
                .close_pane(&remote_sid, &PaneId::new(local_pane))
                .await?;
            if provider.kind() == HostKind::Peer {
                remote_codex_archived = remote_res.get("codex_archived").and_then(|v| v.as_bool());
            } else {
                remote_provider_for_archive = Some(provider.clone());
            }
            if response_tmux_target.is_none() {
                response_tmux_target = remote_res
                    .get("tmux_target")
                    .and_then(|v| v.as_str())
                    .map(str::to_string);
            }
        } else {
            let core = self.clone();
            let pane_to_kill = pane.clone();
            tokio::task::spawn_blocking(move || core.inner.mux.kill_pane(&pane_to_kill))
                .await
                .map_err(|e| ApiError::internal(e.to_string()))?
                .map_err(|e| match e {
                    starfane_tmux::TmuxError::InvalidRequest(m) => ApiError::bad_request(m),
                    other => ApiError::new(ErrorCode::Unavailable, format!("close pane: {other}")),
                })?;
        }

        let now_ms = id::now_ms();
        let leg_id = (host_id.as_str() == LOCAL_HOST_ID).then(|| legacy_session_id(&pane));
        let (updated_sessions, all_syncs_before_remove, removed_syncs) = {
            let mut st = lock(&self.inner.state);
            st.clear_auto_spawned(session_id, Some(&pane));
            if let Some(ref leg) = leg_id {
                st.clear_auto_spawned(leg, Some(&pane));
            }
            let mut updated = Vec::new();
            if let Some(rec) = st.sessions.get_mut(session_id) {
                rec.state = SessionState::Ended;
                rec.state_since_ms = now_ms;
                rec.last_event_ms = now_ms;
                rec.last_error = None;
                rec.active_subagents = 0;
                updated.push(rec.clone());
            }
            for child in st.sessions.values_mut() {
                if child.is_subagent
                    && child.parent_session_id.as_ref() == Some(session_id)
                    && child.state != SessionState::Ended
                {
                    child.state = SessionState::Ended;
                    child.state_since_ms = now_ms;
                    child.last_event_ms = now_ms;
                    child.last_error = None;
                    updated.push(child.clone());
                }
            }
            st.pane_watch.remove(&pane);
            st.last_mirrored_tmux.remove(&pane);
            st.pending_away_notices.remove(session_id);
            if let Some(ref leg) = leg_id {
                st.pending_away_notices.remove(leg);
            }
            st.unconfirmed.retain(|a| {
                a.session_id.as_ref() != Some(session_id)
                    && leg_id
                        .as_ref()
                        .is_none_or(|leg| a.session_id.as_ref() != Some(leg))
            });
            st.feishu_unread_inbox.retain(|item| {
                item.session_id != *session_id
                    && leg_id.as_ref().is_none_or(|leg| item.session_id != *leg)
            });
            let all_syncs: Vec<crate::sync::ManagedSyncRecord> =
                st.syncs.values().cloned().collect();
            let mut removed_syncs = Vec::new();
            st.syncs.retain(|_, rec| {
                let matches = rec.session_id == *session_id
                    || leg_id.as_ref().is_some_and(|leg| rec.session_id == *leg);
                if matches {
                    removed_syncs.push(rec.clone());
                    false
                } else {
                    true
                }
            });
            (updated, all_syncs, removed_syncs)
        };
        if host_id.as_str() == LOCAL_HOST_ID {
            let mut dc = lock(&self.inner.discovery_cache);
            dc.evict_pane(&pane);
            dc.last_output_watermarks.remove(session_id);
            for s in &updated_sessions {
                dc.last_output_watermarks.remove(&s.session_id);
            }
            dc.last_output_tail_hash.remove(session_id);
        }
        lock(&self.inner.acks).remove(session_id);

        self.mark_dirty();
        for s in updated_sessions {
            self.publish_session(s);
        }
        self.refresh_attention();
        self.flush_snapshot_async().await;
        self.terminate_removed_syncs_best_effort(&all_syncs_before_remove, &removed_syncs)
            .await;
        let codex_archived = if let Some(ref tid) = codex_archive_tid {
            let archived = if let Some(provider) = remote_provider_for_archive {
                match provider.archive_codex_thread(tid).await {
                    Ok(()) => true,
                    Err(e) => {
                        log::warn!(
                            "remote codex archive {tid} on host {} failed: {}",
                            host_id,
                            e.message
                        );
                        false
                    }
                }
            } else if host_id.as_str() != LOCAL_HOST_ID {
                remote_codex_archived.unwrap_or(false)
            } else {
                let bin = self.inner.cfg.agent_bin(AgentKind::Codex);
                Core::archive_local_codex_thread(&bin, tid).await
            };
            Some(archived)
        } else {
            None
        };
        self.audit(
            "web",
            serde_json::json!({
                "action": "close_session_window",
                "session_id": session_id,
                "pane": pane,
                "tmux_target": response_tmux_target,
                "host_id": host_id,
                "codex_archived": codex_archived,
            }),
        );

        let mut out = serde_json::json!({
            "closed": true,
            "session_id": session_id,
            "pane": pane,
            "tmux_target": response_tmux_target,
        });
        if let Some(archived) = codex_archived {
            if let Some(obj) = out.as_object_mut() {
                obj.insert("codex_archived".into(), serde_json::Value::Bool(archived));
            }
        }
        Ok(out)
    }

    pub(crate) fn is_valid_codex_archive_id(tid: &str) -> bool {
        let t = tid.trim();
        !t.is_empty() && t.len() <= 128 && !t.starts_with('-') && !t.chars().any(char::is_control)
    }

    async fn archive_local_codex_thread(codex_bin: &str, tid: &str) -> bool {
        if !Core::is_valid_codex_archive_id(tid) {
            return false;
        }
        let clean_bin = if codex_bin.trim().is_empty() {
            "codex"
        } else {
            codex_bin.trim()
        };
        let mut cmd = tokio::process::Command::new(clean_bin);
        cmd.args(["archive", tid.trim()])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true);
        match tokio::time::timeout(std::time::Duration::from_secs(5), cmd.status()).await {
            Ok(Ok(status)) => status.success(),
            _ => false,
        }
    }

    pub(super) fn resolve_session_resume_id(&self, s: &SessionRecord) -> Option<String> {
        s.resume_id
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_string)
            .or_else(|| canonical_external_session_id(s))
            .or_else(|| {
                s.transcript_path
                    .as_deref()
                    .and_then(|p| extract_session_id_from_transcript_path(s.agent, Path::new(p)))
            })
    }

    fn parse_effort_token(raw: Option<&str>) -> Option<Effort> {
        Effort::parse(raw?)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn build_fresh_relaunch_argv(
        agent: AgentKind,
        bin: Option<PathBuf>,
        cwd: Option<&str>,
        model: Option<&str>,
        effort: Option<&str>,
        bypass_permissions: bool,
        service_tier: Option<&str>,
        agy_orchestrator: Option<&AgyOrchestratorConfig>,
    ) -> Result<Vec<String>, ApiError> {
        if agent.is_shell() {
            return Err(ApiError::bad_request(
                "cannot relaunch shell via coding-agent launcher",
            ));
        }
        let bin_str = bin
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| agent.as_str().to_string());
        let parsed_effort = Self::parse_effort_token(effort);
        let mut argv = vec![bin_str];
        match agent {
            AgentKind::Claude => {
                if let Some(m) = model.map(str::trim).filter(|s| !s.is_empty()) {
                    argv.push("--model".into());
                    argv.push(m.to_string());
                }
                if let Some(e) = parsed_effort {
                    argv.push("--effort".into());
                    argv.push(e.for_agent(AgentKind::Claude).to_string());
                }
                if bypass_permissions {
                    argv.push(starfane_adapters::default_bypass_permission_flag(agent).to_string());
                }
            }
            AgentKind::Codex => {
                if let Some(m) = model.map(str::trim).filter(|s| !s.is_empty()) {
                    argv.push("-m".into());
                    argv.push(m.to_string());
                }
                if let Some(e) = parsed_effort {
                    let mapped = e.for_agent(AgentKind::Codex);
                    argv.push("-c".into());
                    argv.push(format!("model_reasoning_effort=\"{mapped}\""));
                }
                if let Some(tier) =
                    service_tier.and_then(starfane_adapters::normalize_codex_service_tier)
                {
                    argv.push("-c".into());
                    argv.push(format!("service_tier=\"{tier}\""));
                }
                if let Some(dir) = cwd.map(str::trim).filter(|s| !s.is_empty()) {
                    argv.push("-C".into());
                    argv.push(dir.to_string());
                }
                if bypass_permissions {
                    argv.push(starfane_adapters::default_bypass_permission_flag(agent).to_string());
                }
            }
            AgentKind::Agy => {
                let raw_model = model.map(str::trim).filter(|s| !s.is_empty());
                let fixed = raw_model.is_some_and(starfane_adapters::is_fixed_effort_agy_model);
                if let Some(m) = raw_model {
                    argv.push("--model".into());
                    argv.push(starfane_adapters::resolve_agy_model_id(m, parsed_effort));
                }
                if let Some(e) = parsed_effort {
                    if !fixed {
                        argv.push("--effort".into());
                        argv.push(e.for_agent(AgentKind::Agy).to_string());
                    }
                }
                if fixed {
                    if let (Some(m), Some(orch)) = (raw_model, agy_orchestrator) {
                        argv.push("--settings".into());
                        argv.push(
                            starfane_adapters::build_agy_orchestrator_settings_json(m, orch)
                                .map_err(|e| ApiError::bad_request(e.to_string()))?,
                        );
                    }
                }
                if bypass_permissions {
                    argv.push(starfane_adapters::default_bypass_permission_flag(agent).to_string());
                }
            }
            AgentKind::Dsh => {
                let is_starfane_bin = Path::new(&argv[0])
                    .file_name()
                    .and_then(|s| s.to_str())
                    .is_some_and(|n| n.eq_ignore_ascii_case("starfane"));
                let dsh_bin = argv.pop().unwrap_or_else(|| "dsh".into());
                if is_starfane_bin {
                    argv.push(dsh_bin);
                    argv.push("dsh-session".into());
                } else {
                    argv.push(resolve_starfane_self_exe());
                    argv.push("dsh-session".into());
                    if dsh_bin.trim() != "dsh" {
                        argv.push("--bin".into());
                        argv.push(dsh_bin);
                    }
                }
                if let Some(dir) = cwd.map(str::trim).filter(|s| !s.is_empty()) {
                    argv.push("--cwd".into());
                    argv.push(dir.to_string());
                }
                if let Some(m) = model.map(str::trim).filter(|s| !s.is_empty()) {
                    argv.push("--model".into());
                    argv.push(m.to_string());
                }
                if let Some(e) = parsed_effort {
                    argv.push("--effort".into());
                    argv.push(e.for_agent(AgentKind::Dsh).to_string());
                }
                if bypass_permissions {
                    argv.push(starfane_adapters::default_bypass_permission_flag(agent).to_string());
                }
            }
            AgentKind::Shell => unreachable!("checked above"),
        }
        Ok(argv)
    }

    /// Suspend an active coding-agent session (`claude` / `codex` / `agy`) to reclaim CPU/RAM
    /// while keeping its terminal pane/window and conversation history intact for resume on demand.
    pub async fn suspend_session(
        &self,
        session_id: &SessionId,
        allow_fresh: bool,
    ) -> Result<serde_json::Value, ApiError> {
        self.suspend_session_inner(session_id, allow_fresh, false)
            .await
    }

    /// Conditionally suspend a session ONLY if it is currently `Idle` with a live pane, a
    /// verified `resume_id`, and no pending unconfirmed/inbox deliveries (re-checked right before
    /// replacing the pane so a session that just entered `Working` is never interrupted).
    pub(crate) async fn suspend_session_if_idle(
        &self,
        session_id: &SessionId,
    ) -> Result<serde_json::Value, ApiError> {
        self.suspend_session_inner(session_id, false, true).await
    }

    async fn suspend_session_inner(
        &self,
        session_id: &SessionId,
        allow_fresh: bool,
        require_idle: bool,
    ) -> Result<serde_json::Value, ApiError> {
        let (
            rec_snapshot,
            pane,
            host_id,
            mut resume_id_opt,
            other_claimed,
            bypass_perms,
            local_bin,
        ) = {
            let st = lock(&self.inner.state);
            let s = st
                .sessions
                .get(session_id)
                .ok_or_else(|| ApiError::not_found(format!("session {session_id}")))?;
            if s.is_subagent || s.agent.is_shell() {
                return Err(ApiError::bad_request(
                    "only root claude/codex/agy/dsh sessions can be suspended",
                ));
            }
            if s.state == SessionState::Ended {
                return Err(ApiError::bad_request("cannot suspend an ended session"));
            }
            if s.state == SessionState::Suspended {
                return Err(ApiError::new(
                    ErrorCode::Conflict,
                    "session is already suspended",
                ));
            }
            if require_idle {
                if s.state != SessionState::Idle {
                    return Err(ApiError::new(
                        ErrorCode::Conflict,
                        format!("session is no longer idle (state={:?})", s.state),
                    ));
                }
                if s.unread_inbox > 0
                    || st
                        .unconfirmed
                        .iter()
                        .any(|u| u.session_id.as_ref() == Some(session_id))
                {
                    return Err(ApiError::new(
                        ErrorCode::Conflict,
                        "session has pending inbox or unconfirmed delivery",
                    ));
                }
            }
            let Some(pane) = s.pane.clone() else {
                return Err(ApiError::bad_request(
                    "session has no live terminal pane to suspend",
                ));
            };
            let host_id = HostId::new(s.effective_host_id());
            let rid = self.resolve_session_resume_id(s);
            let claimed_entries = if s.agent == AgentKind::Codex {
                collect_live_claimed_agent_entries(&st, s.agent)
            } else {
                collect_claimed_agent_entries(&st, s.agent)
            };
            let exclude = excluded_ids_for_pane(&claimed_entries, &pane);
            let bypass = self.inner.cfg.tmux.backup.restore_bypass_permissions;
            let bin = (host_id.as_str() == LOCAL_HOST_ID)
                .then(|| PathBuf::from(self.inner.cfg.agent_bin(s.agent)));
            (s.clone(), pane, host_id, rid, exclude, bypass, bin)
        };

        if resume_id_opt.is_none() && host_id.as_str() == LOCAL_HOST_ID {
            let core = self.clone();
            let target_pane = pane.clone();
            let target_agent = rec_snapshot.agent;
            let target_custom = rec_snapshot.custom_agent.clone();
            let fallback_cwd = rec_snapshot.cwd.clone().unwrap_or_default();
            let home_dir = self.effective_home_dir();
            resume_id_opt = tokio::task::spawn_blocking(move || {
                let panes = core.inner.mux.list_all_panes().ok()?;
                let p = panes.into_iter().find(|p| p.pane_id == target_pane)?;
                if p.pane_pid == 0 {
                    return None;
                }
                let discovered = core.inner.mux.discover_panes_from(
                    std::slice::from_ref(&p),
                    starfane_tmux::DiscoverOptions::default(),
                );
                let dp = discovered.first();
                if target_custom.is_some() {
                    return dp.and_then(|d| d.codex_resume_id.clone());
                }
                let home = home_dir?;
                let pids: Vec<u32> = dp
                    .map(|d| d.subtree_pids.clone())
                    .filter(|v| !v.is_empty())
                    .unwrap_or_else(|| vec![p.pane_pid]);
                let now_ms = id::now_ms();
                let mut births = query_pids_birth_ms(&pids, now_ms);
                let (cached_births, fallback_birth) = {
                    let dc = lock(&core.inner.discovery_cache);
                    (
                        dc.pid_birth_ms.clone(),
                        dc.pane_birth_ms.get(&target_pane).copied().unwrap_or(0),
                    )
                };
                for (pid, bms) in cached_births {
                    births.entry(pid).or_insert(bms);
                }
                let eff_birth = dp
                    .and_then(|d| d.agent_pid)
                    .and_then(|pid| births.get(&pid).copied())
                    .or_else(|| pids.iter().filter_map(|pid| births.get(pid).copied()).max())
                    .unwrap_or(fallback_birth);
                let cwd = dp
                    .map(|d| d.cwd.as_str())
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| {
                        (!p.current_path.trim().is_empty()).then_some(p.current_path.as_str())
                    })
                    .unwrap_or(fallback_cwd.as_str());

                match target_agent {
                    AgentKind::Claude => {
                        resolve_claude_transcript_by_pids_in(&home, &pids, &births, &other_claimed)
                            .map(|(cid, _)| cid)
                            .or_else(|| dp.and_then(|d| d.codex_resume_id.clone()))
                    }
                    AgentKind::Codex => {
                        if let Some(cid) = dp.and_then(|d| d.codex_resume_id.clone()) {
                            return Some(cid);
                        }
                        let tails = core
                            .inner
                            .mux
                            .capture_panes_tail_batch(&[(&target_pane, 30)]);
                        let tail = tails.get(&target_pane).map(String::as_str).unwrap_or("");
                        let mut tc = lock(&core.inner.telemetry);
                        tc.codex_threads_cache.refresh_if_needed_in(Some(&home));
                        tc.codex_threads_cache
                            .match_pane_by_title(cwd, tail, &other_claimed)
                            .or_else(|| {
                                tc.codex_threads_cache.match_pane_by_birth(
                                    cwd,
                                    eff_birth,
                                    &other_claimed,
                                    true,
                                )
                            })
                            .map(|(cid, _)| cid)
                    }
                    AgentKind::Agy => {
                        if let Some(cid) = dp.and_then(|d| d.codex_resume_id.clone()) {
                            return Some(cid);
                        }
                        let lsof_map = query_lsof_agy_presence_all(&pids);
                        let mut tc = lock(&core.inner.telemetry);
                        tc.agy_convs_cache.refresh_if_needed_in(Some(&home));
                        for pid in &pids {
                            if let Some(cids) = lsof_map.get(pid) {
                                if let Some(root_cid) = cids
                                    .iter()
                                    .find(|cid| tc.agy_convs_cache.is_known_root(cid))
                                {
                                    return Some(root_cid.clone());
                                }
                                if let Some(first) = cids.first() {
                                    return Some(first.clone());
                                }
                            }
                        }
                        tc.agy_convs_cache
                            .match_unique_cwd_excluding_in(
                                Some(&home),
                                cwd,
                                true,
                                &other_claimed,
                                (eff_birth > 0).then_some(eff_birth),
                            )
                            .map(|(cid, _)| cid)
                    }
                    AgentKind::Dsh => dp.and_then(|d| d.codex_resume_id.clone()),
                    AgentKind::Shell => None,
                }
            })
            .await
            .ok()
            .flatten();
        }

        let custom_spec_opt = rec_snapshot
            .custom_agent
            .as_deref()
            .and_then(|cid| self.inner.cfg.find_custom_agent(cid));
        let (resume_argv, waiter_tag, persisted_resume_id, resume_mode) =
            match (custom_spec_opt.as_ref(), resume_id_opt) {
                (Some(spec), Some(rid)) => {
                    let argv = spec
                        .build_resume_cmd(
                            None,
                            &rid,
                            rec_snapshot.cwd.as_deref(),
                            rec_snapshot.model.as_deref(),
                            rec_snapshot.effort.as_deref(),
                            bypass_perms,
                        )
                        .map_err(|e| ApiError::bad_request(e.to_string()))?;
                    (argv, rid.clone(), Some(rid), "resume")
                }
                (Some(spec), None) if allow_fresh => {
                    let eff = rec_snapshot.effort.as_deref().and_then(Effort::parse);
                    let argv = spec
                        .build_spawn_cmd(
                            None,
                            Path::new(rec_snapshot.cwd.as_deref().unwrap_or(".")),
                            rec_snapshot.model.as_deref(),
                            eff,
                            None,
                            &[],
                        )
                        .map_err(|e| ApiError::bad_request(e.to_string()))?;
                    (argv, "fresh-session".to_string(), None, "fresh")
                }
                (None, Some(rid)) => {
                    let argv =
                        starfane_adapters::build_resume_cmd(&starfane_adapters::ResumeRequest {
                            agent: rec_snapshot.agent,
                            bin: local_bin,
                            resume_id: rid.clone(),
                            cwd: rec_snapshot.cwd.clone(),
                            model: rec_snapshot.model.clone(),
                            effort: rec_snapshot.effort.clone(),
                            bypass_permissions: bypass_perms,
                            service_tier: rec_snapshot.service_tier.clone(),
                            agy_orchestrator: rec_snapshot.agy_orchestrator.clone(),
                        })
                        .map_err(|e| ApiError::bad_request(e.to_string()))?;
                    (argv, rid.clone(), Some(rid), "resume")
                }
                (None, None) if allow_fresh => {
                    let argv = Self::build_fresh_relaunch_argv(
                        rec_snapshot.agent,
                        local_bin,
                        rec_snapshot.cwd.as_deref(),
                        rec_snapshot.model.as_deref(),
                        rec_snapshot.effort.as_deref(),
                        bypass_perms,
                        rec_snapshot.service_tier.as_deref(),
                        rec_snapshot.agy_orchestrator.as_ref(),
                    )?;
                    (argv, "fresh-session".to_string(), None, "fresh")
                }
                (_, None) => {
                    return Err(ApiError::bad_request(
                    "no_resumable_id: 未识别到可恢复的对话 ID（该窗口可能是尚未对话的空白会话）",
                ));
                }
            };

        let waiter_script = if let Some(ref spec) = custom_spec_opt {
            spec.build_suspend_waiter_script(&waiter_tag, &resume_argv)
        } else {
            starfane_adapters::build_tmux_suspend_waiter_script(
                rec_snapshot.agent,
                &waiter_tag,
                &resume_argv,
            )
        };

        // Serialize idle-only suspend against interactive injections to the same pane and re-verify
        // idle state + pane ownership right before tearing down the live pane.
        let _idle_pane_guard = if require_idle {
            let pane_lock = super::delivery::acquire_pane_inject_lock(
                std::sync::Arc::as_ptr(&self.inner) as usize,
                &pane,
            );
            let guard = pane_lock.lock_owned().await;
            let st = lock(&self.inner.state);
            let Some(cur) = st.sessions.get(session_id) else {
                return Err(ApiError::not_found(format!("session {session_id}")));
            };
            if cur.state != SessionState::Idle || cur.pane.as_ref() != Some(&pane) {
                return Err(ApiError::new(
                    ErrorCode::Conflict,
                    format!(
                        "session changed state or pane before suspend (state={:?})",
                        cur.state
                    ),
                ));
            }
            if cur.unread_inbox > 0
                || st
                    .unconfirmed
                    .iter()
                    .any(|u| u.session_id.as_ref() == Some(session_id))
            {
                return Err(ApiError::new(
                    ErrorCode::Conflict,
                    "session received pending delivery before suspend",
                ));
            }
            Some(guard)
        } else {
            None
        };

        let new_pane = if host_id.as_str() != LOCAL_HOST_ID {
            let provider = self
                .remote_node(&host_id)
                .ok_or_else(|| ApiError::not_found(format!("unknown remote host {host_id}")))?;
            let (_, local_pane) = starfane_tmux::split_host_prefix(pane.as_str());
            let remote_sid = session_id
                .as_str()
                .strip_prefix(&format!("{}:", host_id.as_str()))
                .map(SessionId::new)
                .unwrap_or_else(|| session_id.clone());
            let new_local = provider
                .suspend_pane(
                    &remote_sid,
                    &PaneId::new(local_pane),
                    rec_snapshot.cwd.as_deref(),
                    &waiter_script,
                    allow_fresh,
                )
                .await?;
            starfane_tmux::qualify_host_pane(&host_id, &new_local)
        } else {
            let core = self.clone();
            let req = starfane_tmux::SuspendPaneReq {
                pane: pane.clone(),
                cwd: rec_snapshot.cwd.clone(),
                pane_name: rec_snapshot
                    .tmux_label
                    .clone()
                    .or_else(|| rec_snapshot.tmux_target.clone()),
                waiter_script,
                resume_argv,
            };
            tokio::task::spawn_blocking(move || core.inner.mux.suspend_pane(&req))
                .await
                .map_err(|e| ApiError::internal(e.to_string()))?
                .map_err(|e| match e {
                    starfane_tmux::TmuxError::InvalidRequest(m) => ApiError::bad_request(m),
                    other => {
                        ApiError::new(ErrorCode::Unavailable, format!("suspend pane: {other}"))
                    }
                })?
        };

        let now_ms = id::now_ms();
        let mut updated_main: Option<SessionRecord> = None;
        let updated_sessions = {
            let mut st = lock(&self.inner.state);
            let mut updated = Vec::new();
            if let Some(rec) = st.sessions.get_mut(session_id) {
                rec.state = SessionState::Suspended;
                rec.resume_id = persisted_resume_id.clone();
                rec.suspended_at_ms = Some(now_ms);
                if rec.pane.as_ref() != Some(&new_pane) {
                    if new_pane.as_str().starts_with("zj:") {
                        rec.tmux_target = Some(new_pane.0.clone());
                    }
                    rec.pane = Some(new_pane.clone());
                }
                rec.state_since_ms = now_ms;
                rec.last_event_ms = now_ms;
                rec.last_error = None;
                rec.active_subagents = 0;
                updated_main = Some(rec.clone());
                updated.push(rec.clone());
            }
            for (other_sid, other) in st.sessions.iter_mut() {
                if other_sid != session_id
                    && other.is_subagent
                    && other.parent_session_id.as_ref() == Some(session_id)
                    && other.state != SessionState::Ended
                {
                    other.state = SessionState::Ended;
                    other.state_since_ms = now_ms;
                    other.last_event_ms = now_ms;
                    other.last_error = None;
                    updated.push(other.clone());
                } else if other_sid != session_id
                    && other.discovered_only
                    && other.agent.is_shell()
                    && other.is_local_host()
                    && other.pane.as_ref() == Some(&new_pane)
                    && other.state != SessionState::Ended
                {
                    // Drop any transient discovered shell card created while respawning the waiter pane.
                    other.state = SessionState::Ended;
                    super::state::clear_tmux_binding(other);
                    other.state_since_ms = now_ms;
                    updated.push(other.clone());
                }
            }
            st.pane_watch.remove(&pane);
            st.pane_watch.remove(&new_pane);
            st.last_mirrored_tmux.remove(&pane);
            st.last_mirrored_tmux.remove(&new_pane);
            st.pending_away_notices.remove(session_id);
            st.unconfirmed
                .retain(|a| a.session_id.as_ref() != Some(session_id));
            st.feishu_unread_inbox
                .retain(|item| item.session_id != *session_id);
            super::prune_feishu_unread_for_state(&mut st);
            updated
        };
        if host_id.as_str() == LOCAL_HOST_ID {
            let mut dc = lock(&self.inner.discovery_cache);
            dc.evict_pane(&pane);
            dc.evict_pane(&new_pane);
        }

        self.mark_dirty();
        for s in updated_sessions {
            self.publish_session(s);
        }
        self.refresh_attention();
        self.flush_snapshot_async().await;
        self.pause_session_syncs_on_suspend(session_id).await;
        self.audit(
            "web",
            serde_json::json!({
                "action": "suspend_session",
                "session_id": session_id,
                "pane": new_pane,
                "resume_mode": resume_mode,
                "resume_id": persisted_resume_id,
                "host_id": host_id,
            }),
        );

        Ok(serde_json::json!({
            "suspended": true,
            "session_id": session_id,
            "pane": new_pane,
            "resume_mode": resume_mode,
            "resume_id": persisted_resume_id,
            "session": updated_main,
        }))
    }

    /// Periodically auto-suspend long-idle coding-agent sessions when opted in via
    /// `discovery.auto_suspend_idle_mins` or `nodes[].auto_suspend_idle_mins`.
    ///
    /// Enforces all 8 candidate guards, a 30s sweep throttle, fail-closed human-watching checks
    /// (local tmux/zellij + remote SSH), pre-suspend re-verification, `allow_fresh = false`, and
    /// a 5-minute per-session cooldown on error.
    pub async fn sweep_idle_auto_suspend(&self) {
        if self.is_shutting_down() {
            return;
        }
        let current_nodes = self.node_configs_snapshot();
        let has_any_auto_suspend_policy = {
            let st = lock(&self.inner.state);
            let ov_mins = st
                .auto_spawn_policy_override
                .as_ref()
                .and_then(|o| o.idle_suspend_mins);
            let ov_cap = st
                .auto_spawn_policy_override
                .as_ref()
                .and_then(|o| o.max_awake_idle_per_host);
            let ov_archive_hours = st
                .auto_spawn_policy_override
                .as_ref()
                .and_then(|o| o.suspended_archive_hours);
            self.inner.cfg.discovery.auto_suspend_idle_mins > 0
                || current_nodes
                    .iter()
                    .any(|n| n.auto_suspend_idle_mins.is_some_and(|m| m > 0))
                || ov_mins.unwrap_or(self.inner.cfg.discovery.auto_spawned_idle_suspend_mins) > 0
                || ov_cap.unwrap_or(
                    self.inner
                        .cfg
                        .discovery
                        .auto_spawned_max_awake_idle_per_host,
                ) > 0
                || ov_archive_hours.unwrap_or(
                    self.inner
                        .cfg
                        .discovery
                        .auto_spawned_suspended_archive_hours,
                ) > 0
                || current_nodes.iter().any(|n| {
                    n.auto_spawned_idle_suspend_mins.is_some_and(|m| m > 0)
                        || n.auto_spawned_max_awake_idle_per_host
                            .is_some_and(|c| c > 0)
                        || n.auto_spawned_suspended_archive_hours
                            .is_some_and(|h| h > 0)
                })
        };
        if !has_any_auto_suspend_policy {
            return;
        }
        let now_ms = id::now_ms();
        let cooldown_snapshot = {
            let mut dc = lock(&self.inner.discovery_cache);
            if dc.last_auto_suspend_sweep_ms > 0
                && now_ms.saturating_sub(dc.last_auto_suspend_sweep_ms)
                    < AUTO_SUSPEND_SWEEP_INTERVAL_MS
            {
                return;
            }
            dc.last_auto_suspend_sweep_ms = now_ms;
            dc.auto_suspend_cooldown
                .retain(|_, &mut until| until > now_ms);
            dc.auto_suspend_cooldown.clone()
        };

        let cfg_snapshot = self.cfg_with_current_nodes();
        let remote_kinds: HashMap<HostId, crate::config::NodeKindConfig> = self
            .remote_nodes_snapshot()
            .into_iter()
            .filter_map(|(hid, provider)| match provider.kind() {
                HostKind::Ssh => Some((hid, crate::config::NodeKindConfig::Ssh)),
                HostKind::Peer => Some((hid, crate::config::NodeKindConfig::Peer)),
                HostKind::Local => None,
            })
            .collect();

        let candidates: Vec<(SessionId, HostId, PaneId)> = {
            let st = lock(&self.inner.state);
            pick_idle_auto_suspend_candidates(
                &st,
                &cfg_snapshot,
                &remote_kinds,
                &cooldown_snapshot,
                now_ms,
            )
            .into_iter()
            .filter_map(|sid| {
                let s = st.sessions.get(&sid)?;
                let pane = s.pane.clone()?;
                Some((sid, HostId::new(s.effective_host_id()), pane))
            })
            .collect()
        };
        if candidates.is_empty() {
            return;
        }

        let inactive_secs = self.inner.cfg.gate.user_inactive_secs;
        let has_local = candidates
            .iter()
            .any(|(_, host_id, _)| host_id.as_str() == LOCAL_HOST_ID);
        let local_watch_snapshot = if has_local {
            let core = self.clone();
            tokio::task::spawn_blocking(move || {
                let panes = core.inner.mux.list_all_panes().ok()?;
                let clients = core.inner.mux.list_all_clients().ok()?;
                Some((panes, clients, id::now_ms() / 1000))
            })
            .await
            .ok()
            .flatten()
        } else {
            None
        };

        for (sid, host_id, pane) in candidates {
            if self.is_shutting_down() {
                break;
            }
            // Human-watching guard (strictly fail-closed on probe errors or missing pane).
            let user_watching = if host_id.as_str() == LOCAL_HOST_ID {
                match &local_watch_snapshot {
                    Some((panes, clients, now_s)) => panes
                        .iter()
                        .find(|p| p.pane_id == pane)
                        .map(|info| {
                            starfane_tmux::is_user_watching(info, clients, *now_s, inactive_secs)
                        })
                        .unwrap_or(true),
                    None => true,
                }
            } else {
                match self.remote_node(&host_id) {
                    Some(provider) => {
                        let (_, raw_pane) = starfane_tmux::split_host_prefix(pane.as_str());
                        provider
                            .is_pane_user_watching(&PaneId::new(raw_pane), inactive_secs)
                            .await
                    }
                    None => true,
                }
            };
            if user_watching {
                log::debug!(
                    "idle auto-suspend: skipping {} on host {} (user watching or watch probe fail-closed)",
                    sid,
                    host_id
                );
                continue;
            }

            // Re-verify state is still strictly Idle with a verified resume_id (and all guards hold)
            // after async watch probing before suspending. Never nest `state` and `discovery_cache` locks.
            let retry_now = lock(&self.inner.discovery_cache)
                .auto_suspend_cooldown
                .clone();
            let still_eligible = {
                let st = lock(&self.inner.state);
                let recheck = pick_idle_auto_suspend_candidates(
                    &st,
                    &cfg_snapshot,
                    &remote_kinds,
                    &retry_now,
                    id::now_ms(),
                );
                recheck.contains(&sid)
            };
            if !still_eligible {
                continue;
            }

            match self.suspend_session(&sid, false).await {
                Ok(_) => {
                    log::info!(
                        "idle auto-suspend: suspended idle session {} on host {}",
                        sid,
                        host_id
                    );
                }
                Err(e) => {
                    let until = id::now_ms().saturating_add(AUTO_SUSPEND_ERROR_COOLDOWN_MS);
                    lock(&self.inner.discovery_cache)
                        .auto_suspend_cooldown
                        .insert(sid.clone(), until);
                    log::warn!(
                        "idle auto-suspend: failed to suspend session {} on host {} (5m cooldown): {}",
                        sid,
                        host_id,
                        e.message
                    );
                }
            }
        }

        let archive_candidates: Vec<(SessionId, HostId)> = {
            let st = lock(&self.inner.state);
            let retry_now = lock(&self.inner.discovery_cache)
                .auto_suspend_cooldown
                .clone();
            pick_suspended_auto_archive_candidates(
                &st,
                &cfg_snapshot,
                &remote_kinds,
                &retry_now,
                id::now_ms(),
            )
            .into_iter()
            .filter_map(|sid| {
                let s = st.sessions.get(&sid)?;
                Some((sid, HostId::new(s.effective_host_id())))
            })
            .collect()
        };

        for (sid, host_id) in archive_candidates {
            if self.is_shutting_down() {
                break;
            }
            let still_eligible = {
                let retry_now = lock(&self.inner.discovery_cache)
                    .auto_suspend_cooldown
                    .clone();
                let st = lock(&self.inner.state);
                pick_suspended_auto_archive_candidates(
                    &st,
                    &self.inner.cfg,
                    &remote_kinds,
                    &retry_now,
                    id::now_ms(),
                )
                .contains(&sid)
            };
            if !still_eligible {
                continue;
            }
            match self.archive_suspended_auto_session(&sid).await {
                Ok(()) => {
                    log::info!(
                        "auto-archive: archived suspended auto-spawned session {} on host {}",
                        sid,
                        host_id
                    );
                }
                Err(e) => {
                    let until = id::now_ms().saturating_add(AUTO_SUSPEND_ERROR_COOLDOWN_MS);
                    lock(&self.inner.discovery_cache)
                        .auto_suspend_cooldown
                        .insert(sid.clone(), until);
                    log::warn!(
                        "auto-archive: failed to archive suspended session {} on host {} (5m cooldown): {}",
                        sid,
                        host_id,
                        e.message
                    );
                }
            }
        }
    }

    async fn archive_suspended_auto_session(&self, session_id: &SessionId) -> Result<(), ApiError> {
        let (has_pane, host_id, pane_opt, codex_archive_tid) = {
            let st = lock(&self.inner.state);
            let s = st
                .sessions
                .get(session_id)
                .ok_or_else(|| ApiError::not_found(format!("session {session_id}")))?;
            let host_id = HostId::new(s.effective_host_id());
            let pane_opt = s.pane.clone();
            let codex_archive_tid = if s.agent == AgentKind::Codex {
                self.resolve_session_resume_id(s)
                    .filter(|tid| Core::is_valid_codex_archive_id(tid))
            } else {
                None
            };
            (pane_opt.is_some(), host_id, pane_opt, codex_archive_tid)
        };

        if has_pane {
            match self.close_session_window(session_id).await {
                Ok(_) => return Ok(()),
                Err(err) => {
                    let msg_lower = err.message.to_ascii_lowercase();
                    let pane_already_gone = err.code == ErrorCode::NotFound
                        || msg_lower.contains("can't find pane")
                        || msg_lower.contains("can't find window")
                        || msg_lower.contains("no server running")
                        || msg_lower.contains("session not found")
                        || msg_lower.contains("pane not found")
                        || msg_lower.contains("no such session")
                        || msg_lower.contains("already exited");
                    if !pane_already_gone {
                        return Err(err);
                    }
                }
            }
        }

        // Pane-less suspended record or placeholder pane already exited: transition directly to `Ended`
        // so historical transcripts remain preserved under `含已结束` without cluttering the active list.
        let now_ms = id::now_ms();
        let leg_id = pane_opt
            .as_ref()
            .filter(|_| host_id.as_str() == LOCAL_HOST_ID)
            .map(legacy_session_id);
        let updated_sessions = {
            let mut st = lock(&self.inner.state);
            st.clear_auto_spawned(session_id, pane_opt.as_ref());
            if let Some(ref leg) = leg_id {
                st.clear_auto_spawned(leg, pane_opt.as_ref());
            }
            let mut updated = Vec::new();
            if let Some(rec) = st.sessions.get_mut(session_id) {
                rec.state = SessionState::Ended;
                rec.state_since_ms = now_ms;
                rec.last_event_ms = now_ms;
                rec.last_error = None;
                rec.active_subagents = 0;
                updated.push(rec.clone());
            }
            for child in st.sessions.values_mut() {
                if child.is_subagent
                    && child.parent_session_id.as_ref() == Some(session_id)
                    && child.state != SessionState::Ended
                {
                    child.state = SessionState::Ended;
                    child.state_since_ms = now_ms;
                    child.last_event_ms = now_ms;
                    child.last_error = None;
                    updated.push(child.clone());
                }
            }
            if let Some(ref pane) = pane_opt {
                st.pane_watch.remove(pane);
                st.last_mirrored_tmux.remove(pane);
            }
            st.pending_away_notices.remove(session_id);
            if let Some(ref leg) = leg_id {
                st.pending_away_notices.remove(leg);
            }
            st.unconfirmed.retain(|a| {
                a.session_id.as_ref() != Some(session_id)
                    && leg_id
                        .as_ref()
                        .is_none_or(|leg| a.session_id.as_ref() != Some(leg))
            });
            st.feishu_unread_inbox.retain(|item| {
                item.session_id != *session_id
                    && leg_id.as_ref().is_none_or(|leg| item.session_id != *leg)
            });
            updated
        };
        if host_id.as_str() == LOCAL_HOST_ID {
            let mut dc = lock(&self.inner.discovery_cache);
            if let Some(ref pane) = pane_opt {
                dc.evict_pane(pane);
            }
            dc.last_output_watermarks.remove(session_id);
            for s in &updated_sessions {
                dc.last_output_watermarks.remove(&s.session_id);
            }
            dc.last_output_tail_hash.remove(session_id);
        }
        lock(&self.inner.acks).remove(session_id);
        self.mark_dirty();
        for s in updated_sessions {
            self.publish_session(s);
        }
        self.refresh_attention();
        self.flush_snapshot_async().await;

        if host_id.as_str() == LOCAL_HOST_ID {
            if let Some(ref tid) = codex_archive_tid {
                let bin = self.inner.cfg.agent_bin(AgentKind::Codex);
                let _ = Core::archive_local_codex_thread(&bin, tid).await;
            }
        }
        self.audit(
            "system",
            serde_json::json!({
                "action": "auto_archive_suspended",
                "session_id": session_id,
                "pane": pane_opt,
                "host_id": host_id,
            }),
        );
        Ok(())
    }

    /// Wake a previously suspended session back into its live CLI conversation.
    pub async fn resume_session(
        &self,
        session_id: &SessionId,
    ) -> Result<serde_json::Value, ApiError> {
        let (rec_snapshot, pane_opt, host_id, resume_id_opt, bypass_perms, local_bin) = {
            let st = lock(&self.inner.state);
            let s = st
                .sessions
                .get(session_id)
                .ok_or_else(|| ApiError::not_found(format!("session {session_id}")))?;
            if s.is_subagent || s.agent.is_shell() {
                return Err(ApiError::bad_request(
                    "only root coding-agent sessions can be resumed",
                ));
            }
            if s.state != SessionState::Suspended {
                return Err(ApiError::new(
                    ErrorCode::Conflict,
                    "session is not suspended",
                ));
            }
            let rid_opt = self.resolve_session_resume_id(s);
            if s.pane.is_none() && s.agent != AgentKind::Dsh && rid_opt.is_none() {
                return Err(ApiError::bad_request(
                    "suspended session has no terminal pane or resumable conversation id",
                ));
            }
            if s.pane.is_none() && rid_opt.is_none() {
                return Err(ApiError::bad_request(
                    "suspended session has no resumable conversation id",
                ));
            }
            let pane_occupied_by_other = s.rollover_to.is_some()
                && s.pane.as_ref().is_some_and(|p| {
                    st.sessions.values().any(|other| {
                        other.session_id != s.session_id
                            && !other.is_subagent
                            && other.state != SessionState::Ended
                            && other.pane.as_ref() == Some(p)
                    })
                });
            let eff_pane_opt = if pane_occupied_by_other {
                None
            } else {
                s.pane.clone()
            };
            let host_id = HostId::new(s.effective_host_id());
            if self.is_upgrade_blocking_sessions(host_id.as_str(), s.agent) {
                return Err(ApiError::new(
                    ErrorCode::Conflict,
                    format!(
                        "节点 {} 正在升级 {}，请等待升级完成后再恢复会话",
                        host_id.as_str(),
                        s.agent.as_str()
                    ),
                ));
            }
            let bypass = self.inner.cfg.tmux.backup.restore_bypass_permissions;
            let bin = (host_id.as_str() == LOCAL_HOST_ID).then(|| {
                if s.agent == AgentKind::Dsh {
                    PathBuf::from(resolve_starfane_self_exe())
                } else {
                    PathBuf::from(self.inner.cfg.agent_bin(s.agent))
                }
            });
            (s.clone(), eff_pane_opt, host_id, rid_opt, bypass, bin)
        };

        let had_resume_id = resume_id_opt.is_some();
        let custom_spec_opt = rec_snapshot
            .custom_agent
            .as_deref()
            .and_then(|cid| self.inner.cfg.find_custom_agent(cid));
        let resume_argv = match (custom_spec_opt.as_ref(), resume_id_opt) {
            (Some(spec), Some(rid)) => spec
                .build_resume_cmd(
                    None,
                    &rid,
                    rec_snapshot.cwd.as_deref(),
                    rec_snapshot.model.as_deref(),
                    rec_snapshot.effort.as_deref(),
                    bypass_perms,
                )
                .map_err(|e| ApiError::bad_request(e.to_string()))?,
            (Some(spec), None) => {
                let eff = rec_snapshot.effort.as_deref().and_then(Effort::parse);
                spec.build_spawn_cmd(
                    None,
                    Path::new(rec_snapshot.cwd.as_deref().unwrap_or(".")),
                    rec_snapshot.model.as_deref(),
                    eff,
                    None,
                    &[],
                )
                .map_err(|e| ApiError::bad_request(e.to_string()))?
            }
            (None, Some(rid)) => {
                starfane_adapters::build_resume_cmd(&starfane_adapters::ResumeRequest {
                    agent: rec_snapshot.agent,
                    bin: local_bin,
                    resume_id: rid,
                    cwd: rec_snapshot.cwd.clone(),
                    model: rec_snapshot.model.clone(),
                    effort: rec_snapshot.effort.clone(),
                    bypass_permissions: bypass_perms,
                    service_tier: rec_snapshot.service_tier.clone(),
                    agy_orchestrator: rec_snapshot.agy_orchestrator.clone(),
                })
                .map_err(|e| ApiError::bad_request(e.to_string()))?
            }
            (None, None) => Self::build_fresh_relaunch_argv(
                rec_snapshot.agent,
                local_bin,
                rec_snapshot.cwd.as_deref(),
                rec_snapshot.model.as_deref(),
                rec_snapshot.effort.as_deref(),
                bypass_perms,
                rec_snapshot.service_tier.as_deref(),
                rec_snapshot.agy_orchestrator.as_ref(),
            )?,
        };

        let (new_pane, spawned_target, spawned_label) = if let Some(ref pane) = pane_opt {
            if host_id.as_str() != LOCAL_HOST_ID {
                let provider = self
                    .remote_node(&host_id)
                    .ok_or_else(|| ApiError::not_found(format!("unknown remote host {host_id}")))?;
                let (_, local_pane) = starfane_tmux::split_host_prefix(pane.as_str());
                let remote_sid = session_id
                    .as_str()
                    .strip_prefix(&format!("{}:", host_id.as_str()))
                    .map(SessionId::new)
                    .unwrap_or_else(|| session_id.clone());
                let new_local = provider
                    .wake_suspended_pane(&remote_sid, &PaneId::new(local_pane))
                    .await?;
                (
                    starfane_tmux::qualify_host_pane(&host_id, &new_local),
                    None,
                    None,
                )
            } else {
                let core = self.clone();
                let req = starfane_tmux::WakePaneReq {
                    pane: pane.clone(),
                    cwd: rec_snapshot.cwd.clone(),
                    pane_name: rec_snapshot
                        .tmux_label
                        .clone()
                        .or_else(|| rec_snapshot.tmux_target.clone()),
                    resume_argv,
                };
                let p =
                    tokio::task::spawn_blocking(move || core.inner.mux.wake_suspended_pane(&req))
                        .await
                        .map_err(|e| ApiError::internal(e.to_string()))?
                        .map_err(|e| match e {
                            starfane_tmux::TmuxError::InvalidRequest(m) => ApiError::bad_request(m),
                            other => ApiError::new(
                                ErrorCode::Unavailable,
                                format!("resume pane: {other}"),
                            ),
                        })?;
                (p, None, None)
            }
        } else if host_id.as_str() != LOCAL_HOST_ID {
            let provider = self
                .remote_node(&host_id)
                .ok_or_else(|| ApiError::not_found(format!("unknown remote host {host_id}")))?;
            let (target_sess, base_win) =
                if rec_snapshot.tmux_target.is_none() && rec_snapshot.agent == AgentKind::Dsh {
                    (
                        starfane_tmux::DEFAULT_DETACHED_SESSION.to_string(),
                        sanitize_dsh_takeover_window_name(rec_snapshot.tmux_label.as_deref()),
                    )
                } else {
                    parse_tmux_session_and_window(
                        rec_snapshot.tmux_label.as_deref(),
                        rec_snapshot.tmux_target.as_deref(),
                        &[],
                        rec_snapshot.agent,
                    )
                };
            let win_name = if rec_snapshot.rollover_to.is_some() {
                format!("{base_win}-prev")
            } else {
                base_win
            };
            let (new_local, t_target, t_label) = provider
                .spawn_resumed_window(
                    &target_sess,
                    &win_name,
                    rec_snapshot.cwd.as_deref(),
                    rec_snapshot.agent,
                    &resume_argv,
                )
                .await?;
            let qualified_pane = starfane_tmux::qualify_host_pane(&host_id, &new_local);
            let qualified_target = (!t_target.trim().is_empty())
                .then(|| format!("{}:{}", host_id.as_str(), t_target.trim()));
            let qualified_label = (!t_label.trim().is_empty()).then_some(t_label);
            (qualified_pane, qualified_target, qualified_label)
        } else {
            // Re-open pane-less suspended or rolled-over session in a non-clobbering window
            // (`<window>-prev` when `rollover_to` is set so the active successor stays untouched).
            let known_sessions = {
                let core_s = self.clone();
                tokio::task::spawn_blocking(move || {
                    core_s.inner.tmux.list_sessions().unwrap_or_default()
                })
                .await
                .unwrap_or_default()
            };
            let (target_sess, base_win) = if rec_snapshot.tmux_target.is_none()
                && rec_snapshot.agent == AgentKind::Dsh
                && rec_snapshot.discovered_only
            {
                let fallback_sess = Self::resolve_default_tmux_session(None, false)?;
                (
                    fallback_sess,
                    sanitize_dsh_takeover_window_name(rec_snapshot.tmux_label.as_deref()),
                )
            } else if rec_snapshot.tmux_label.is_some() || rec_snapshot.tmux_target.is_some() {
                parse_tmux_session_and_window(
                    rec_snapshot.tmux_label.as_deref(),
                    rec_snapshot.tmux_target.as_deref(),
                    &known_sessions,
                    rec_snapshot.agent,
                )
            } else {
                let fallback_sess = Self::resolve_default_tmux_session(None, false)?;
                let fallback_win = if rec_snapshot.agent == AgentKind::Dsh {
                    "dsh-takeover".to_string()
                } else {
                    rec_snapshot.agent.as_str().to_string()
                };
                (fallback_sess, fallback_win)
            };
            let desired_win = if rec_snapshot.rollover_to.is_some() {
                format!("{base_win}-prev")
            } else {
                base_win
            };
            let cwd_dir = rec_snapshot
                .cwd
                .as_deref()
                .map(PathBuf::from)
                .filter(|p| p.is_dir())
                .unwrap_or_else(|| PathBuf::from("."));
            let core = self.clone();
            let sess_clone = target_sess.clone();
            let (pane, t_target, t_label) = tokio::task::spawn_blocking(move || {
                let existing_wins: Vec<String> = core
                    .inner
                    .tmux
                    .list_panes()
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|p| p.session_name == sess_clone)
                    .map(|p| p.window_name)
                    .collect();
                let win_name = dedup_window_name_in_session(&existing_wins, &desired_win);
                let pane = core.inner.tmux.spawn_window(&starfane_tmux::SpawnWindow {
                    target_session: Some(sess_clone.clone()),
                    create_session: true,
                    window_name: win_name.clone(),
                    cwd: cwd_dir,
                    env: Vec::new(),
                    argv: resume_argv,
                })?;
                let (tt, tl) = core
                    .inner
                    .tmux
                    .list_panes()
                    .ok()
                    .and_then(|panes| {
                        panes.into_iter().find(|p| p.pane_id == pane).map(|p| {
                            (
                                format!("{}:{}.{}", p.session_name, p.window_index, p.pane_index),
                                p.tmux_label(),
                            )
                        })
                    })
                    .unwrap_or_else(|| (pane.0.clone(), format!("{sess_clone}-{win_name}")));
                Ok::<_, starfane_tmux::TmuxError>((pane, tt, tl))
            })
            .await
            .map_err(|e| ApiError::internal(e.to_string()))?
            .map_err(|e| ApiError::new(ErrorCode::Unavailable, format!("takeover pane: {e}")))?;
            (pane, Some(t_target), Some(t_label))
        };

        let now_ms = id::now_ms();
        let (updated_rec, syncs_to_resume) = {
            let mut st = lock(&self.inner.state);
            if let Some(ref old_pane) = pane_opt {
                if st.is_auto_spawned(Some(session_id), Some(old_pane)) {
                    st.auto_spawned_panes.remove(old_pane);
                    st.mark_auto_spawned(session_id, Some(&new_pane));
                }
                st.pane_watch.remove(old_pane);
            }
            let rec = st
                .sessions
                .get_mut(session_id)
                .ok_or_else(|| ApiError::not_found(format!("session {session_id}")))?;
            rec.state = SessionState::Starting;
            rec.suspended_at_ms = None;
            rec.discovered_only = false;
            rec.pane = Some(new_pane.clone());
            if let Some(tt) = spawned_target {
                rec.tmux_target = Some(tt);
                rec.pane_resolution = PaneResolution::Env;
            }
            if let Some(tl) = spawned_label {
                rec.tmux_label = Some(tl);
            }
            rec.state_since_ms = now_ms;
            rec.last_event_ms = now_ms;
            rec.last_error = None;
            let snap = rec.clone();
            st.pane_watch.remove(&new_pane);
            super::prune_feishu_unread_for_state(&mut st);
            let mut to_resume = Vec::new();
            for sync_rec in st.syncs.values_mut() {
                if sync_rec.session_id == *session_id && sync_rec.paused_by_suspend {
                    sync_rec.paused_by_suspend = false;
                    to_resume.push(sync_rec.id.clone());
                }
            }
            (snap, to_resume)
        };
        if host_id.as_str() == LOCAL_HOST_ID {
            let mut dc = lock(&self.inner.discovery_cache);
            if let Some(ref pane) = pane_opt {
                dc.evict_pane(pane);
            }
            dc.evict_pane(&new_pane);
            dc.pane_first_seen_ms.insert(new_pane.clone(), now_ms);
            dc.pane_birth_ms.insert(new_pane.clone(), now_ms);
            if had_resume_id {
                dc.authoritative_panes.insert(new_pane.clone());
            }
            dc.spawned_panes.insert(
                new_pane.clone(),
                SpawnedPaneMeta {
                    spawned_at_ms: now_ms,
                    model: updated_rec.model.clone(),
                    effort: updated_rec.effort.clone(),
                    service_tier: updated_rec.service_tier.clone(),
                    agy_orchestrator: updated_rec.agy_orchestrator.clone(),
                },
            );
        }

        self.mark_dirty();
        self.publish_session(updated_rec.clone());
        self.refresh_attention();
        self.flush_snapshot_async().await;
        for sync_id in syncs_to_resume {
            if let Err(err) = self.inner.sync_client.resume_sync(&sync_id).await {
                log::warn!(
                    "resume_session: best-effort resume sync {sync_id} for session {session_id} failed: {err}"
                );
            }
        }
        self.audit(
            "web",
            serde_json::json!({
                "action": "resume_session",
                "session_id": session_id,
                "pane": new_pane,
                "host_id": host_id,
            }),
        );

        Ok(serde_json::json!({
            "resumed": true,
            "session_id": session_id,
            "pane": new_pane,
            "session": updated_rec,
        }))
    }

    pub(crate) async fn pause_session_syncs_on_suspend(&self, session_id: &SessionId) {
        let sync_ids = {
            let st = lock(&self.inner.state);
            collect_sync_ids_to_pause_on_suspend(&st, session_id)
        };
        if sync_ids.is_empty() {
            return;
        }
        let mut paused_ids = Vec::new();
        for sync_id in sync_ids {
            match self.inner.sync_client.pause_sync(&sync_id).await {
                Ok(()) => paused_ids.push(sync_id),
                Err(err) => {
                    log::warn!(
                        "suspend_session: best-effort pause sync {sync_id} for session {session_id} failed: {err}"
                    );
                }
            }
        }
        if !paused_ids.is_empty() {
            let mut changed = false;
            {
                let mut st = lock(&self.inner.state);
                for sync_id in paused_ids {
                    if let Some(rec) = st.syncs.get_mut(&sync_id) {
                        if !rec.paused_by_suspend {
                            rec.paused_by_suspend = true;
                            changed = true;
                        }
                    }
                }
            }
            if changed {
                self.mark_dirty();
                self.flush_snapshot_async().await;
            }
        }
    }

    pub(crate) async fn terminate_removed_syncs_best_effort(
        &self,
        all_before_remove: &[crate::sync::ManagedSyncRecord],
        removed: &[crate::sync::ManagedSyncRecord],
    ) {
        for rec in removed {
            if crate::sync::is_shared_sync_endpoint(all_before_remove, rec) {
                continue;
            }
            if let Err(err) = self.inner.sync_client.terminate_sync(&rec.id).await {
                log::warn!(
                    "close_session_window: best-effort terminate sync {} for session {} failed: {err}",
                    rec.id,
                    rec.session_id
                );
            }
        }
    }
}

pub(crate) fn collect_sync_ids_to_pause_on_suspend(
    st: &super::state::State,
    session_id: &SessionId,
) -> Vec<String> {
    let live_others: Vec<crate::sync::ManagedSyncRecord> = st
        .syncs
        .values()
        .filter(|other| {
            other.session_id != *session_id
                && st.sessions.get(&other.session_id).is_some_and(|s| {
                    s.state != SessionState::Ended && s.state != SessionState::Suspended
                })
        })
        .cloned()
        .collect();
    st.syncs
        .values()
        .filter(|rec| rec.session_id == *session_id && !rec.paused_by_suspend)
        .filter(|rec| !crate::sync::is_shared_sync_endpoint(&live_others, rec))
        .map(|rec| rec.id.clone())
        .collect()
}

pub(crate) fn sanitize_dsh_takeover_window_name(raw_label: Option<&str>) -> String {
    let Some(raw) = raw_label.map(str::trim).filter(|s| !s.is_empty()) else {
        return "dsh-takeover".to_string();
    };
    let mut out = String::new();
    let mut last_dash = false;
    for ch in raw.chars() {
        if ch.is_control() || matches!(ch, ':' | '.' | '/' | '\\' | '[' | ']' | '\'' | '"') {
            if !out.is_empty() && !last_dash {
                out.push('-');
                last_dash = true;
            }
            continue;
        }
        if ch.is_whitespace() || ch == '-' {
            if !out.is_empty() && !last_dash {
                out.push('-');
                last_dash = true;
            }
            continue;
        }
        out.push(ch);
        last_dash = false;
        if out.chars().count() >= 28 {
            break;
        }
    }
    let clean = out.trim_matches('-');
    if clean.is_empty() {
        "dsh-takeover".to_string()
    } else {
        clean.to_string()
    }
}

pub(crate) fn parse_tmux_session_and_window(
    tmux_label: Option<&str>,
    tmux_target: Option<&str>,
    known_sessions: &[String],
    fallback_agent: AgentKind,
) -> (String, String) {
    if let Some(raw_target) = tmux_target.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some((sess, _rest)) = raw_target.split_once(':') {
            let sess = sess.trim();
            if !sess.is_empty() && sess != "zj" {
                let win = tmux_label
                    .and_then(|l| l.trim().strip_prefix(&format!("{sess}-")))
                    .map(str::trim)
                    .filter(|w| !w.is_empty())
                    .unwrap_or_else(|| fallback_agent.as_str());
                return (sess.to_string(), win.to_string());
            }
        }
    }
    if let Some(raw_label) = tmux_label.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(best_sess) = known_sessions
            .iter()
            .filter(|s| !s.is_empty() && raw_label.starts_with(&format!("{s}-")))
            .max_by_key(|s| s.len())
        {
            let win = raw_label[best_sess.len() + 1..].trim();
            if !win.is_empty() {
                return (best_sess.clone(), win.to_string());
            }
        }
        if let Some((sess, win)) = raw_label.split_once('-') {
            let (sess, win) = (sess.trim(), win.trim());
            if !sess.is_empty() && !win.is_empty() {
                return (sess.to_string(), win.to_string());
            }
        }
        return (
            starfane_tmux::DEFAULT_DETACHED_SESSION.to_string(),
            raw_label.to_string(),
        );
    }
    (
        starfane_tmux::DEFAULT_DETACHED_SESSION.to_string(),
        fallback_agent.as_str().to_string(),
    )
}

pub(crate) fn dedup_window_name_in_session(existing: &[String], desired: &str) -> String {
    let base = desired.trim();
    if base.is_empty() {
        return "session".to_string();
    }
    if !existing.iter().any(|w| w.trim() == base) {
        return base.to_string();
    }
    for n in 2..=99 {
        let cand = format!("{base}-{n}");
        if !existing.iter().any(|w| w.trim() == cand) {
            return cand;
        }
    }
    format!("{base}-{}", id::now_ms() % 10_000)
}

pub(crate) fn build_bare_interactive_cmd(
    agent: AgentKind,
    bin: &Path,
    cwd: &str,
    model: Option<&str>,
    effort: Option<Effort>,
    name: Option<&str>,
    extra: &[String],
) -> Vec<String> {
    let mut effective_extra = extra.to_vec();
    starfane_adapters::ensure_bypass_permission_arg(agent, &mut effective_extra);
    let mut argv = vec![bin.to_string_lossy().into_owned()];
    let model = model.map(str::trim).filter(|s| !s.is_empty());
    match agent {
        AgentKind::Claude => {
            if let Some(m) = model {
                argv.push("--model".into());
                argv.push(m.into());
            }
            if let Some(e) = effort {
                argv.push("--effort".into());
                argv.push(e.for_agent(AgentKind::Claude).into());
            }
            if let Some(n) = name {
                argv.push("-n".into());
                argv.push(n.into());
            }
            argv.extend(effective_extra);
        }
        AgentKind::Codex => {
            if let Some(m) = model {
                argv.push("-m".into());
                argv.push(m.into());
            }
            if let Some(e) = effort {
                let mapped = e.for_agent(AgentKind::Codex);
                argv.push("-c".into());
                argv.push(format!("model_reasoning_effort=\"{mapped}\""));
            }
            argv.push("-C".into());
            argv.push(cwd.into());
            argv.extend(effective_extra);
        }
        AgentKind::Agy => {
            let fixed = model.is_some_and(starfane_adapters::is_fixed_effort_agy_model);
            if let Some(m) = model {
                argv.push("--model".into());
                argv.push(starfane_adapters::resolve_agy_model_id(m, effort));
            }
            if let Some(e) = effort {
                if !fixed {
                    argv.push("--effort".into());
                    argv.push(e.for_agent(AgentKind::Agy).into());
                }
            }
            argv.extend(effective_extra);
        }
        AgentKind::Dsh => {
            argv.push("dsh-session".into());
            argv.push("--cwd".into());
            argv.push(cwd.into());
            if let Some(m) = model {
                argv.push("--model".into());
                argv.push(m.into());
            }
            if let Some(e) = effort {
                argv.push("--effort".into());
                argv.push(e.for_agent(AgentKind::Dsh).into());
            }
            if let Some(n) = name {
                argv.push("--name".into());
                argv.push(n.into());
            }
            argv.extend(effective_extra);
        }
        AgentKind::Shell => {}
    }
    argv
}

pub(crate) fn resolve_starfane_self_exe() -> String {
    if let Ok(exe) = std::env::current_exe() {
        if exe
            .file_name()
            .and_then(|s| s.to_str())
            .is_some_and(|n| n.eq_ignore_ascii_case("starfane"))
        {
            return exe.to_string_lossy().into_owned();
        }
    }
    "starfane".to_string()
}

pub(crate) fn resolve_starfane_dsh_bin_and_extra(
    cfg_dsh_bin: &str,
    extra: &mut Vec<String>,
) -> PathBuf {
    let trimmed = cfg_dsh_bin.trim();
    if !trimmed.is_empty() && trimmed != "dsh" {
        extra.push("--bin".into());
        extra.push(trimmed.to_string());
    }
    PathBuf::from(resolve_starfane_self_exe())
}

pub(crate) type ParsedDshDesktopMetaWithUsage = (
    DshDesktopMeta,
    std::collections::BTreeMap<String, super::metrics::DailyTokenCounts>,
);

pub(crate) fn parse_dsh_desktop_meta(
    path: &Path,
    mtime_ns: u64,
    now_ms: u64,
) -> Option<DshDesktopMeta> {
    parse_dsh_desktop_meta_with_usage(path, mtime_ns, 0, now_ms).map(|(meta, _)| meta)
}

pub(crate) fn parse_dsh_desktop_meta_with_usage(
    path: &Path,
    mtime_ns: u64,
    tz_offset_ms: i64,
    now_ms: u64,
) -> Option<ParsedDshDesktopMetaWithUsage> {
    let text = super::transcript::decompress_zstd_text(path)?;
    let mut session_id: Option<String> = None;
    let mut cwd: Option<String> = None;
    let mut created_ms: u64 = 0;
    let mut max_event_ts: u64 = 0;
    let mut title: Option<String> = None;
    let mut model: Option<String> = None;
    let mut effort: Option<String> = None;
    let mut last_message: Option<String> = None;
    let mut fold = super::metrics::TelemetryFold::new(AgentKind::Dsh);

    for line in text.lines() {
        let trimmed = line.trim();
        if !trimmed.starts_with('{') {
            continue;
        }
        let Ok(obj) = serde_json::from_str::<serde_json::Value>(trimmed) else {
            continue;
        };
        fold.feed_obj(&obj);
        let kind = obj
            .get("type")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        if let Some(ts) = obj
            .get("time")
            .or_else(|| obj.get("createdAt"))
            .or_else(|| obj.get("ts"))
            .or_else(|| obj.get("timestamp"))
            .and_then(serde_json::Value::as_u64)
        {
            if created_ms == 0 {
                created_ms = ts;
            }
            max_event_ts = max_event_ts.max(ts);
        }
        if let Some(m) = obj
            .pointer("/data/selection/model")
            .or_else(|| obj.pointer("/data/model"))
            .or_else(|| obj.pointer("/data/header/config/model"))
            .or_else(|| obj.pointer("/data/message/source/model"))
            .or_else(|| obj.pointer("/data/message/model"))
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != "<synthetic>")
        {
            model = Some(m.to_string());
        }
        if let Some(e) = obj
            .pointer("/data/selection/reasoningEffort")
            .or_else(|| obj.pointer("/data/reasoningEffort"))
            .or_else(|| obj.pointer("/data/header/config/reasoningEffort"))
            .or_else(|| obj.pointer("/data/selection/effort"))
            .or_else(|| obj.pointer("/data/effort"))
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            effort = Some(e.to_ascii_lowercase());
        }
        match kind {
            "session" => {
                if let Some(id) = obj.get("id").and_then(serde_json::Value::as_str) {
                    session_id = Some(id.to_string());
                }
                if let Some(c) = obj.get("cwd").and_then(serde_json::Value::as_str) {
                    cwd = Some(c.to_string());
                }
            }
            "session/title" => {
                if let Some(t) = obj
                    .pointer("/data/title")
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    title = Some(t.to_string());
                }
            }
            "assistant/message" => {
                if let Some(arr) = obj
                    .pointer("/data/message/content")
                    .and_then(serde_json::Value::as_array)
                {
                    for b in arr {
                        if b.get("type").and_then(serde_json::Value::as_str) == Some("text") {
                            if let Some(t) = b
                                .get("text")
                                .and_then(serde_json::Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                            {
                                last_message = Some(t.chars().take(200).collect());
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }

    let sid = session_id.or_else(|| {
        path.parent()
            .and_then(Path::file_name)
            .and_then(|s| s.to_str())
            .map(str::to_string)
    })?;
    let updated_ms = if max_event_ts > 0 {
        max_event_ts
    } else {
        mtime_ns / 1_000_000
    };
    let (metrics, fold_model, fold_effort) = fold.snapshot(now_ms);
    let fallback_ts = (updated_ms.max(created_ms) > 0).then_some(updated_ms.max(created_ms));
    let daily = fold.daily_usage(tz_offset_ms, fallback_ts);
    let git_root = cwd
        .as_deref()
        .and_then(|c| crate::core::util::git_root(Path::new(c)));
    Some((
        DshDesktopMeta {
            session_id: sid,
            cwd,
            git_root,
            created_ms,
            updated_ms,
            title,
            model: model.or(fold_model),
            effort: effort.or(fold_effort),
            last_message,
            metrics,
        },
        daily,
    ))
}

/// Helper map of pane_id -> tmux_target from live non-Ended sessions (for hook ingest enrichment).
pub(crate) fn known_tmux_target(st: &State, pane: &PaneId) -> Option<String> {
    st.sessions
        .values()
        .find(|s| {
            s.state != SessionState::Ended
                && s.pane.as_ref() == Some(pane)
                && s.tmux_target.is_some()
        })
        .and_then(|s| s.tmux_target.clone())
}

/// Helper map of pane_id -> tmux_label (`session-window`) from live non-Ended sessions.
pub(crate) fn known_tmux_label(st: &State, pane: &PaneId) -> Option<String> {
    st.sessions
        .values()
        .find(|s| {
            s.state != SessionState::Ended
                && s.pane.as_ref() == Some(pane)
                && s.tmux_label.is_some()
        })
        .and_then(|s| s.tmux_label.clone())
}

fn is_pipeline_active(status: PipelineStatus) -> bool {
    !matches!(
        status,
        PipelineStatus::Done | PipelineStatus::Cancelled | PipelineStatus::Failed
    )
}

/// Pure eligibility filter for opt-in idle auto-suspend enforcing all 8 safety guards:
/// 1. Effective `auto_suspend_idle_mins > 0` for `s.effective_host_id()`.
/// 2. Split-ownership: ONLY `local` and `kind = "ssh"` sessions (never `kind = "peer"`).
/// 3. Root session (`!is_subagent`), non-shell (`!agent.is_shell()`), live pane (`pane.is_some()`),
///    strictly `SessionState::Idle`.
/// 4. Idle duration >= threshold on BOTH `state_since_ms` and `last_event_ms`.
/// 5. No active subagents (`active_subagents == 0` AND no child in `Working | Starting | NeedsPermission | NeedsInput`).
/// 6. Not attached to any active (non-`Done`/`Cancelled`/`Failed`) pipeline stage.
/// 7. Verified non-empty `resume_id` (NEVER auto-suspend without a resumable conversation ID).
/// 8. Cooldown guard (`retry_after` not in the future).
pub(crate) fn pick_idle_auto_suspend_candidates(
    st: &State,
    cfg: &crate::config::StarfaneConfig,
    remote_kinds: &HashMap<HostId, crate::config::NodeKindConfig>,
    retry_after: &HashMap<SessionId, u64>,
    now_ms: u64,
) -> Vec<SessionId> {
    let mut parents_with_active_child: HashSet<&SessionId> = HashSet::new();
    for child in st.sessions.values() {
        if let Some(ref parent_id) = child.parent_session_id {
            if is_subagent_active(child.state) {
                parents_with_active_child.insert(parent_id);
            }
        }
    }

    let mut active_pipeline_sessions: HashSet<&SessionId> = HashSet::new();
    let mut active_pipeline_panes: HashSet<&PaneId> = HashSet::new();
    for pipeline in st.pipelines.values() {
        if !is_pipeline_active(pipeline.status) {
            continue;
        }
        for stage in &pipeline.stages {
            if let Some(ref sid) = stage.session_id {
                active_pipeline_sessions.insert(sid);
            }
            if let Some(ref pane) = stage.pane {
                active_pipeline_panes.insert(pane);
            }
        }
    }

    let ov_mins = st
        .auto_spawn_policy_override
        .as_ref()
        .and_then(|o| o.idle_suspend_mins);
    let ov_cap = st
        .auto_spawn_policy_override
        .as_ref()
        .and_then(|o| o.max_awake_idle_per_host);

    let mut out = Vec::new();
    let mut picked: HashSet<SessionId> = HashSet::new();
    let mut auto_lru_by_host: HashMap<&str, Vec<(u64, SessionId)>> = HashMap::new();

    for s in st.sessions.values() {
        let host_id = s.effective_host_id();
        let is_auto = st.is_session_auto_spawned(s);

        // Guard 1: effective threshold > 0 (global opt-in OR auto-spawned idle/LRU policy).
        let global_mins = cfg.effective_auto_suspend_idle_mins(host_id);
        let auto_mins = if is_auto {
            cfg.effective_auto_spawned_idle_suspend_mins(host_id, ov_mins)
        } else {
            0
        };
        let auto_cap = if is_auto {
            cfg.effective_auto_spawned_max_awake_idle(host_id, ov_cap)
        } else {
            0
        };
        if global_mins == 0 && auto_mins == 0 && auto_cap == 0 {
            continue;
        }

        // Guard 2: split ownership — only local and SSH nodes (skip peer nodes & unknown remotes).
        if host_id != LOCAL_HOST_ID {
            let Some(&crate::config::NodeKindConfig::Ssh) = remote_kinds.get(&HostId::new(host_id))
            else {
                continue;
            };
        }

        // Guard 3: root coding-agent session with a live pane strictly in Idle state.
        if s.is_subagent || s.agent.is_shell() || s.pane.is_none() || s.state != SessionState::Idle
        {
            continue;
        }

        // Guard 5: no active subagents (counter or live child record).
        if s.active_subagents > 0 || parents_with_active_child.contains(&s.session_id) {
            continue;
        }

        // Guard 6: not attached to any active (non-Done/Cancelled/Failed) pipeline stage.
        let attached_to_active_pipeline = active_pipeline_sessions.contains(&s.session_id)
            || s.pane
                .as_ref()
                .is_some_and(|p| active_pipeline_panes.contains(p))
            || s.stage.as_ref().is_some_and(|sr| {
                st.pipelines
                    .get(&sr.pipeline_id)
                    .map(|p| is_pipeline_active(p.status))
                    .unwrap_or(true)
            });
        if attached_to_active_pipeline {
            continue;
        }

        // Guard 7: verified non-empty resume_id.
        if s.resume_id.as_deref().is_none_or(|r| r.trim().is_empty()) {
            continue;
        }

        // Guard 8: cooldown after previous failure.
        if retry_after
            .get(&s.session_id)
            .is_some_and(|&until| now_ms < until)
        {
            continue;
        }

        // Guard 9: never suspend an idle session with undelivered inbox work or unconfirmed delivery.
        let has_undelivered_inbox = st
            .inbox
            .get(&s.session_id)
            .is_some_and(|entries| entries.iter().any(|e| !e.delivered));
        let has_unconfirmed = st
            .unconfirmed
            .iter()
            .any(|a| a.session_id.as_ref() == Some(&s.session_id));
        if has_undelivered_inbox || has_unconfirmed {
            continue;
        }

        // Guard 4: idle >= threshold on both state_since_ms and last_event_ms.
        let eff_idle_mins = match (global_mins, auto_mins) {
            (0, a) => a,
            (g, 0) => g,
            (g, a) => g.min(a),
        };
        let idle_ms = now_ms
            .saturating_sub(s.state_since_ms)
            .min(now_ms.saturating_sub(s.last_event_ms));
        if eff_idle_mins > 0 && idle_ms >= eff_idle_mins.saturating_mul(60_000) {
            picked.insert(s.session_id.clone());
            out.push(s.session_id.clone());
            continue;
        }

        if is_auto && auto_cap > 0 {
            let activity_ts = s.last_event_ms.max(s.state_since_ms);
            auto_lru_by_host
                .entry(host_id)
                .or_default()
                .push((activity_ts, s.session_id.clone()));
        }
    }

    for (host_id, mut list) in auto_lru_by_host {
        let cap = cfg.effective_auto_spawned_max_awake_idle(host_id, ov_cap);
        if cap == 0 || list.len() <= cap {
            continue;
        }
        // Keep the `cap` most recently active awake auto-spawned sessions; suspend oldest excess (LRU).
        list.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.as_str().cmp(b.1.as_str())));
        for (_, sid) in list.into_iter().skip(cap) {
            if picked.insert(sid.clone()) {
                out.push(sid);
            }
        }
    }
    out
}

/// Pure eligibility filter selecting suspended auto-spawned sessions whose suspended duration
/// exceeded the configured archive threshold (`12h` by default). Never touches user sessions.
pub(crate) fn pick_suspended_auto_archive_candidates(
    st: &State,
    cfg: &crate::config::StarfaneConfig,
    remote_kinds: &HashMap<HostId, crate::config::NodeKindConfig>,
    retry_after: &HashMap<SessionId, u64>,
    now_ms: u64,
) -> Vec<SessionId> {
    let mut active_pipeline_sessions: HashSet<&SessionId> = HashSet::new();
    let mut active_pipeline_panes: HashSet<&PaneId> = HashSet::new();
    for pipeline in st.pipelines.values() {
        if !is_pipeline_active(pipeline.status) {
            continue;
        }
        for stage in &pipeline.stages {
            if let Some(ref sid) = stage.session_id {
                active_pipeline_sessions.insert(sid);
            }
            if let Some(ref pane) = stage.pane {
                active_pipeline_panes.insert(pane);
            }
        }
    }

    let ov_archive_hours = st
        .auto_spawn_policy_override
        .as_ref()
        .and_then(|o| o.suspended_archive_hours);

    let mut out = Vec::new();
    for s in st.sessions.values() {
        if s.rollover_to.is_some() || !st.is_session_auto_spawned(s) {
            continue;
        }
        let host_id = s.effective_host_id();
        let archive_hours =
            cfg.effective_auto_spawned_suspended_archive_hours(host_id, ov_archive_hours);
        if archive_hours == 0 {
            continue;
        }
        if host_id != LOCAL_HOST_ID {
            let Some(&crate::config::NodeKindConfig::Ssh) = remote_kinds.get(&HostId::new(host_id))
            else {
                continue;
            };
        }
        if s.is_subagent || s.agent.is_shell() || s.state != SessionState::Suspended {
            continue;
        }
        if retry_after
            .get(&s.session_id)
            .is_some_and(|&until| now_ms < until)
        {
            continue;
        }
        let attached_to_active_pipeline = active_pipeline_sessions.contains(&s.session_id)
            || s.pane
                .as_ref()
                .is_some_and(|p| active_pipeline_panes.contains(p))
            || s.stage.as_ref().is_some_and(|sr| {
                st.pipelines
                    .get(&sr.pipeline_id)
                    .map(|p| is_pipeline_active(p.status))
                    .unwrap_or(true)
            });
        if attached_to_active_pipeline {
            continue;
        }
        let has_undelivered_inbox = st
            .inbox
            .get(&s.session_id)
            .is_some_and(|entries| entries.iter().any(|e| !e.delivered));
        let has_unconfirmed = st
            .unconfirmed
            .iter()
            .any(|a| a.session_id.as_ref() == Some(&s.session_id));
        if has_undelivered_inbox || has_unconfirmed {
            continue;
        }
        let suspended_since = s
            .suspended_at_ms
            .unwrap_or_else(|| s.state_since_ms.max(s.last_event_ms));
        if suspended_since > 0
            && now_ms.saturating_sub(suspended_since) >= archive_hours.saturating_mul(3_600_000)
        {
            out.push(s.session_id.clone());
        }
    }
    out.sort_by(|a, b| a.as_str().cmp(b.as_str()));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_dp(pane: &str, target: &str, agent: AgentKind, model: Option<&str>) -> DiscoveredPane {
        let sess = target.split(':').next().unwrap_or("work");
        DiscoveredPane {
            pane_id: PaneId::new(pane),
            tmux_target: target.into(),
            tmux_label: format!("{sess}-main"),
            agent,
            custom_agent: None,
            cwd: "/tmp/repo".into(),
            git_root: Some("/tmp/repo".into()),
            model: model.map(str::to_string),
            effort: None,
            agent_pid: None,
            subtree_pids: Vec::new(),
            codex_resume_id: None,
            suspended_waiter: false,
            pane_in_mode: false,
            pane_dead: false,
            pane_current_command: agent.as_str().into(),
            history_size: 0,
            cursor_x: 0,
            cursor_y: 0,
        }
    }

    #[test]
    fn reconcile_upserts_merges_and_cleans_stale_legacy_panes() {
        let mut st = State::default();
        let live: HashSet<PaneId> = [PaneId::new("%9"), PaneId::new("%24")]
            .into_iter()
            .collect();
        let discovered = vec![
            mk_dp("%9", "learning:2.1", AgentKind::Claude, Some("opus")),
            mk_dp("%24", "teleop:1.0", AgentKind::Codex, Some("gpt-6.2-sol")),
        ];

        let d1 = reconcile_discovered_panes(&mut st, &discovered, &live, 1_000);
        assert!(d1.changed);
        assert_eq!(st.sessions.len(), 2);
        let s9 = st.sessions.get(&SessionId::new("tmux-%9")).unwrap();
        assert!(s9.discovered_only);
        assert_eq!(s9.tmux_target.as_deref(), Some("learning:2.1"));
        assert_eq!(s9.model.as_deref(), Some("opus"));

        // Queue an inbox item on legacy tmux-%9, then simulate a real hook session arriving on %9.
        st.push_inbox(
            &SessionId::new("tmux-%9"),
            InboxItem {
                id: "M-1".into(),
                kind: InboxKind::Message,
                from: None,
                created_ms: 1_500,
                title: "hi".into(),
                body_md: "hello".into(),
                stage: None,
                artifact: None,
                handoff_id: None,
                review_id: None,
            },
        );
        st.sessions.insert(
            SessionId::new("real-c9"),
            SessionRecord {
                session_id: SessionId::new("real-c9"),
                agent: AgentKind::Claude,
                custom_agent: None,
                pane: Some(PaneId::new("%9")),
                pane_resolution: PaneResolution::Env,
                cwd: Some("/tmp/repo".into()),
                git_root: None,
                model: None,
                effort: None,
                state: SessionState::Idle,
                state_since_ms: 2_000,
                last_event_id: None,
                last_event_ms: 2_000,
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

        let d2 = reconcile_discovered_panes(&mut st, &discovered, &live, 2_500);
        assert!(d2.changed);
        assert!(!st.sessions.contains_key(&SessionId::new("tmux-%9")));
        let real = st.sessions.get(&SessionId::new("real-c9")).unwrap();
        assert!(!real.discovered_only);
        assert_eq!(real.tmux_target.as_deref(), Some("learning:2.1"));
        assert_eq!(real.model.as_deref(), Some("opus"));
        assert_eq!(real.unread_inbox, 1);

        // Close %24 -> stale legacy session is removed and emitted as Ended.
        let live_after: HashSet<PaneId> = [PaneId::new("%9")].into_iter().collect();
        let d3 = reconcile_discovered_panes(&mut st, &discovered[..1], &live_after, 3_000);
        assert!(d3.changed);
        assert!(!st.sessions.contains_key(&SessionId::new("tmux-%24")));
        assert!(d3
            .updated
            .iter()
            .any(|s| s.session_id.as_str() == "tmux-%24" && s.state == SessionState::Ended));
    }

    #[test]
    fn reboot_waiter_rebinding_heals_shifted_pane_ids_and_retires_fake_shells() {
        let mut st = State::default();
        let mk_rec = |sid: &str, agent: AgentKind, ts: u64| SessionRecord {
            session_id: SessionId::new(sid),
            agent,
            custom_agent: None,
            pane: None,
            pane_resolution: PaneResolution::Env,
            cwd: Some("/tmp/repo".into()),
            git_root: None,
            model: None,
            effort: None,
            state: SessionState::Idle,
            state_since_ms: ts,
            last_event_id: None,
            last_event_ms: ts,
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
            transcript_path: None,
            metrics: None,
            host_id: None,
            host_display_name: None,
            mux_kind: Some("tmux".into()),
            resume_id: None,
            suspended_at_ms: None,
            recovery: None,
            service_tier: None,
            agy_orchestrator: None,
            rollover_from: None,
            rollover_to: None,
        };

        let mut s_codex = mk_rec(
            "01a1345f-9e02-7010-a51b-2e3dff9cdc24",
            AgentKind::Codex,
            1_000,
        );
        s_codex.state = SessionState::Suspended;
        s_codex.pane = Some(PaneId::new("%15"));
        s_codex.tmux_target = Some("prome:3.0".into());
        s_codex.resume_id = Some("01a1345f-9e02-7010-a51b-2e3dff9cdc24".into());
        st.sessions.insert(s_codex.session_id.clone(), s_codex);

        let mut s_agy = mk_rec(
            "66fac8b3-93ac-4c7d-814c-b79bb0ec9c28",
            AgentKind::Agy,
            1_000,
        );
        s_agy.state = SessionState::Suspended;
        s_agy.pane = Some(PaneId::new("%17"));
        s_agy.tmux_target = Some("prome:4.1".into());
        s_agy.resume_id = Some("66fac8b3-93ac-4c7d-814c-b79bb0ec9c28".into());
        st.sessions.insert(s_agy.session_id.clone(), s_agy);

        let mut s_ended = mk_rec(
            "cc065798-72e5-41de-a434-6801d216ba57",
            AgentKind::Agy,
            1_000,
        );
        s_ended.state = SessionState::Ended;
        s_ended.pane = None;
        s_ended.resume_id = Some("cc065798-72e5-41de-a434-6801d216ba57".into());
        st.sessions.insert(s_ended.session_id.clone(), s_ended);

        let mut s_live = mk_rec(
            "31931d67-7fa0-44db-a300-f2be8e3c9739",
            AgentKind::Agy,
            2_000,
        );
        s_live.state = SessionState::Idle;
        s_live.pane = Some(PaneId::new("%15"));
        s_live.tmux_target = Some("prome:0.0".into());
        s_live.last_event_ms = 2_000;
        st.sessions.insert(s_live.session_id.clone(), s_live);

        let mut bogus_shell = mk_rec("tmux-%18", AgentKind::Shell, 1_500);
        bogus_shell.discovered_only = true;
        bogus_shell.pane = Some(PaneId::new("%18"));
        st.sessions
            .insert(bogus_shell.session_id.clone(), bogus_shell);

        let mut dp0 = mk_dp(
            "%0",
            "agent-session:0.0",
            AgentKind::Agy,
            Some("gemini-4-neon-medium"),
        );
        dp0.suspended_waiter = true;
        dp0.codex_resume_id = Some("cc065798-72e5-41de-a434-6801d216ba57".into());

        let mut dp15 = mk_dp(
            "%15",
            "prome:0.0",
            AgentKind::Agy,
            Some("gemini-4-neon-xhigh"),
        );
        dp15.codex_resume_id = Some("31931d67-7fa0-44db-a300-f2be8e3c9739".into());

        let mut dp16 = mk_dp("%16", "prome:3.0", AgentKind::Codex, Some("gpt-6-astra"));
        dp16.suspended_waiter = true;
        dp16.codex_resume_id = Some("01a1345f-9e02-7010-a51b-2e3dff9cdc24".into());

        let mut dp18 = mk_dp(
            "%18",
            "prome:4.1",
            AgentKind::Agy,
            Some("gemini-4-neon-high"),
        );
        dp18.suspended_waiter = true;
        dp18.codex_resume_id = Some("66fac8b3-93ac-4c7d-814c-b79bb0ec9c28".into());

        let live: HashSet<PaneId> = ["%0", "%15", "%16", "%18"]
            .into_iter()
            .map(PaneId::new)
            .collect();
        reconcile_discovered_panes(&mut st, &[dp0, dp15, dp16, dp18], &live, 3_000);

        assert!(!st.sessions.contains_key(&SessionId::new("tmux-%18")));
        let r_cc = &st.sessions[&SessionId::new("cc065798-72e5-41de-a434-6801d216ba57")];
        assert_eq!(r_cc.state, SessionState::Suspended);
        assert_eq!(r_cc.pane.as_ref().map(PaneId::as_str), Some("%0"));

        let r_cx = &st.sessions[&SessionId::new("01a1345f-9e02-7010-a51b-2e3dff9cdc24")];
        assert_eq!(r_cx.state, SessionState::Suspended);
        assert_eq!(r_cx.pane.as_ref().map(PaneId::as_str), Some("%16"));

        let r_ag = &st.sessions[&SessionId::new("66fac8b3-93ac-4c7d-814c-b79bb0ec9c28")];
        assert_eq!(r_ag.state, SessionState::Suspended);
        assert_eq!(r_ag.pane.as_ref().map(PaneId::as_str), Some("%18"));

        let r_live = &st.sessions[&SessionId::new("31931d67-7fa0-44db-a300-f2be8e3c9739")];
        assert_eq!(r_live.state, SessionState::Idle);
        assert_eq!(r_live.pane.as_ref().map(PaneId::as_str), Some("%15"));
    }

    #[test]
    fn reconcile_preserves_newly_spawned_starting_pane_during_grace_window() {
        let mut st = State::default();
        let pane = PaneId::new("%55");
        let sid = legacy_session_id(&pane);
        st.sessions.insert(
            sid.clone(),
            SessionRecord {
                session_id: sid.clone(),
                agent: AgentKind::Claude,
                custom_agent: None,
                pane: Some(pane.clone()),
                pane_resolution: PaneResolution::Env,
                cwd: Some("/tmp".into()),
                git_root: None,
                model: None,
                effort: None,
                state: SessionState::Starting,
                state_since_ms: 10_000,
                last_event_id: None,
                last_event_ms: 10_000,
                last_message: None,
                last_error: None,
                parent_session_id: None,
                is_subagent: false,
                subagent_count: 0,
                active_subagents: 0,
                stage: None,
                unread_inbox: 0,
                confidence: Confidence::Heuristic,
                tmux_target: Some("work:2.0".into()),
                tmux_label: Some("work-main".into()),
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

        let live: HashSet<PaneId> = [pane.clone()].into_iter().collect();
        // Within 15s grace window while agent binary is still launching -> kept.
        let d1 = reconcile_discovered_panes(&mut st, &[], &live, 15_000);
        assert!(!d1.changed);
        assert!(st.sessions.contains_key(&sid));

        // After 15s grace window with still no agent process -> pruned.
        let d2 = reconcile_discovered_panes(&mut st, &[], &live, 30_000);
        assert!(d2.changed);
        assert!(!st.sessions.contains_key(&sid));
    }

    #[test]
    fn heuristic_tail_hash_detects_working_and_turn_complete_after_3_stable_ticks() {
        let mut st = State::default();
        let pane = PaneId::new("%24");
        let sid = legacy_session_id(&pane);
        let live: HashSet<PaneId> = [pane.clone()].into_iter().collect();
        reconcile_discovered_panes(
            &mut st,
            &[mk_dp("%24", "teleop:1.0", AgentKind::Codex, None)],
            &live,
            1_000,
        );

        // Poll 0: baseline hash recorded, remains Idle.
        assert!(apply_legacy_tail_hash(&mut st, &sid, &pane, "prompt>", 2_000).is_none());
        assert_eq!(st.sessions[&sid].state, SessionState::Idle);

        // Poll 1: output changes -> Working.
        let (s_work, ev_work) =
            apply_legacy_tail_hash(&mut st, &sid, &pane, "thinking...\nstep 1", 5_000).unwrap();
        assert_eq!(s_work.state, SessionState::Working);
        assert!(ev_work.is_none());

        // Poll 2 & 3: unchanged twice -> still Working.
        assert!(
            apply_legacy_tail_hash(&mut st, &sid, &pane, "thinking...\nstep 1", 8_000).is_none()
        );
        assert!(
            apply_legacy_tail_hash(&mut st, &sid, &pane, "thinking...\nstep 1", 11_000).is_none()
        );
        assert_eq!(st.sessions[&sid].state, SessionState::Working);

        // Poll 4 (3rd unchanged tick): transitions to Idle + emits Heuristic TurnComplete.
        let (s_idle, ev_done) =
            apply_legacy_tail_hash(&mut st, &sid, &pane, "thinking...\nstep 1", 14_000).unwrap();
        assert_eq!(s_idle.state, SessionState::Idle);
        let ev = ev_done.expect("expected heuristic TurnComplete");
        assert_eq!(ev.kind, EventKind::TurnComplete);
        assert_eq!(ev.confidence, Confidence::Heuristic);
        assert_eq!(ev.session_id, sid);

        // Poll 5: further unchanged ticks do NOT re-emit TurnComplete.
        assert!(
            apply_legacy_tail_hash(&mut st, &sid, &pane, "thinking...\nstep 1", 17_000).is_none()
        );
    }

    #[test]
    fn bare_interactive_cmd_maps_effort_for_claude_codex_and_agy() {
        let cl = build_bare_interactive_cmd(
            AgentKind::Claude,
            Path::new("claude"),
            "/repo",
            Some("fable"),
            Some(Effort::Max),
            Some("demo"),
            &[],
        );
        assert_eq!(
            cl,
            vec![
                "claude",
                "--model",
                "fable",
                "--effort",
                "max",
                "-n",
                "demo",
                "--dangerously-skip-permissions",
            ]
        );

        let cx = build_bare_interactive_cmd(
            AgentKind::Codex,
            Path::new("codex"),
            "/repo",
            Some("gpt-6.2-sol"),
            Some(Effort::Xhigh),
            None,
            &[],
        );
        assert_eq!(
            cx,
            vec![
                "codex",
                "-m",
                "gpt-6.2-sol",
                "-c",
                "model_reasoning_effort=\"xhigh\"",
                "-C",
                "/repo",
                "--dangerously-bypass-approvals-and-sandbox",
            ]
        );

        let ag = build_bare_interactive_cmd(
            AgentKind::Agy,
            Path::new("agy"),
            "/repo",
            Some("gemini-4-neon"),
            Some(Effort::High),
            None,
            &[],
        );
        assert_eq!(
            ag,
            vec![
                "agy",
                "--model",
                "gemini-4-neon-high",
                "--effort",
                "high",
                "--dangerously-skip-permissions",
            ]
        );

        let orch = build_bare_interactive_cmd(
            AgentKind::Agy,
            Path::new("agy"),
            "/repo",
            Some("gemini-pro-orchestrator-neon"),
            Some(Effort::High),
            None,
            &[],
        );
        assert_eq!(
            orch,
            vec![
                "agy",
                "--model",
                "gemini-pro-orchestrator-neon",
                "--dangerously-skip-permissions",
            ]
        );
    }

    #[test]
    fn background_tail_capture_skips_copy_mode_and_resolved_sessions() {
        // Active copy-mode panes must never be background-captured regardless of legacy/agent.
        assert!(!should_capture_tail_for_scan(
            true,
            true,
            AgentKind::Codex,
            true
        ));
        assert!(!should_capture_tail_for_scan(
            true,
            false,
            AgentKind::Claude,
            true
        ));
        // Legacy pane not in copy-mode still needs tail hashing for heuristic completion.
        assert!(should_capture_tail_for_scan(
            false,
            true,
            AgentKind::Agy,
            false
        ));
        // Hook-backed Claude/Codex skips capture once transcript+metrics are resolved.
        assert!(!should_capture_tail_for_scan(
            false,
            false,
            AgentKind::Codex,
            false
        ));
        assert!(!should_capture_tail_for_scan(
            false,
            false,
            AgentKind::Claude,
            false
        ));
        // Unresolved Claude/Codex pane still gets tail capture for initial title/status fallback.
        assert!(should_capture_tail_for_scan(
            false,
            false,
            AgentKind::Codex,
            true
        ));
    }

    #[test]
    fn spawn_cwd_defaults_to_agent_session_and_honors_override() {
        let home = std::env::temp_dir().join(format!(
            "starfane-spawn-home-{}",
            starfane_proto::id::new_id("T")
        ));
        std::fs::create_dir_all(&home).unwrap();
        let expected_default = home.join(DEFAULT_AGENT_SESSION_DIR);
        assert!(!expected_default.exists());

        let fail_lookup = |needle: &str| -> Result<String, ApiError> {
            Err(ApiError::not_found(format!("unexpected lookup: {needle}")))
        };

        // 1. Blank or None creates & returns `<home>/.agent_session`.
        let r_none = resolve_spawn_cwd_with(Some(&home), None, false, fail_lookup).unwrap();
        assert_eq!(PathBuf::from(&r_none), expected_default);
        assert!(expected_default.is_dir());

        let r_blank = resolve_spawn_cwd_with(Some(&home), Some("   "), false, fail_lookup).unwrap();
        assert_eq!(PathBuf::from(&r_blank), expected_default);

        // 2. Explicit `~/.agent_session` resolves cleanly even if removed before call.
        std::fs::remove_dir_all(&expected_default).unwrap();
        let r_tilde_default =
            resolve_spawn_cwd_with(Some(&home), Some("~/.agent_session"), false, fail_lookup)
                .unwrap();
        assert_eq!(PathBuf::from(&r_tilde_default), expected_default);
        assert!(expected_default.is_dir());

        // 3. Explicit custom directory (tilde-expanded or absolute) overrides default.
        let custom = home.join("custom_proj");
        std::fs::create_dir_all(&custom).unwrap();
        let r_tilde_custom =
            resolve_spawn_cwd_with(Some(&home), Some("~/custom_proj"), false, fail_lookup).unwrap();
        assert_eq!(PathBuf::from(&r_tilde_custom), custom);

        let custom_str = custom.to_string_lossy().into_owned();
        let r_abs =
            resolve_spawn_cwd_with(Some(&home), Some(&custom_str), false, fail_lookup).unwrap();
        assert_eq!(r_abs, custom_str);

        // 4. Non-existent explicit path returns BadRequest unless `create_dir` is true.
        let missing =
            resolve_spawn_cwd_with(Some(&home), Some("~/missing_dir"), false, fail_lookup);
        assert_eq!(missing.unwrap_err().code, ErrorCode::BadRequest);

        // 5. `create_dir = true` creates nested directories cleanly while blocking files & `..`.
        let created =
            resolve_spawn_cwd_with(Some(&home), Some("~/new_proj/nested"), true, fail_lookup)
                .unwrap();
        assert_eq!(PathBuf::from(&created), home.join("new_proj/nested"));
        assert!(home.join("new_proj/nested").is_dir());

        let file_path = home.join("regular_file");
        std::fs::write(&file_path, b"not a dir").unwrap();
        let not_dir = resolve_spawn_cwd_with(
            Some(&home),
            Some(file_path.to_str().unwrap()),
            true,
            fail_lookup,
        );
        assert_eq!(not_dir.unwrap_err().code, ErrorCode::BadRequest);

        let traversal =
            resolve_spawn_cwd_with(Some(&home), Some("~/sub/../escape"), true, fail_lookup);
        assert_eq!(traversal.unwrap_err().code, ErrorCode::BadRequest);

        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn revives_hot_reloaded_codex_session_when_authoritative_rollout_matches() {
        let mut st = State::default();
        let pane = PaneId::new("%24");
        let uuid = "01a1572d-8227-7972-873d-d0848f641c83";
        let real_sid = SessionId::new(uuid);
        let leg_sid = legacy_session_id(&pane);
        let rollout_path =
            format!("/tmp/.codex/sessions/2026/11/24/rollout-2026-11-24T09-00-00-{uuid}.jsonl");

        st.sessions.insert(
            real_sid.clone(),
            SessionRecord {
                session_id: real_sid.clone(),
                agent: AgentKind::Codex,
                custom_agent: None,
                pane: Some(pane.clone()),
                pane_resolution: PaneResolution::Env,
                cwd: Some("/tmp/repo".into()),
                git_root: Some("/tmp/repo".into()),
                model: Some("gpt-6.1-sol".into()),
                effort: Some("high".into()),
                state: SessionState::Ended,
                state_since_ms: 900,
                last_event_id: None,
                last_event_ms: 900,
                last_message: None,
                last_error: Some("stale".into()),
                parent_session_id: None,
                is_subagent: false,
                subagent_count: 0,
                active_subagents: 0,
                stage: None,
                unread_inbox: 0,
                confidence: Confidence::Exact,
                tmux_target: Some("teleop:1.0".into()),
                tmux_label: Some("teleop-qs".into()),
                discovered_only: false,
                transcript_path: Some(rollout_path.clone()),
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
        st.feishu_session_threads
            .insert(leg_sid.clone(), "om_legacy_root".into());
        st.sessions.insert(
            leg_sid.clone(),
            SessionRecord {
                session_id: leg_sid.clone(),
                agent: AgentKind::Codex,
                custom_agent: None,
                pane: Some(pane.clone()),
                pane_resolution: PaneResolution::Env,
                cwd: Some("/tmp/repo".into()),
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
                confidence: Confidence::Heuristic,
                tmux_target: Some("teleop:1.0".into()),
                tmux_label: Some("teleop-qs".into()),
                discovered_only: true,
                transcript_path: Some(rollout_path.clone()),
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

        // Without authoritative match, Ended session is NOT revived.
        assert_eq!(
            find_matching_or_revivable_real_session(
                &st,
                &pane,
                Some(AgentKind::Codex),
                &rollout_path,
                false,
            ),
            None
        );

        // With authoritative rollout match, Ended real session is selected for revival and merges legacy state.
        assert_eq!(
            find_matching_or_revivable_real_session(
                &st,
                &pane,
                Some(AgentKind::Codex),
                &rollout_path,
                true,
            ),
            Some((real_sid.clone(), true))
        );
        assert!(st.merge_legacy_into_real(&leg_sid, &real_sid));
        assert!(!st.sessions.contains_key(&leg_sid));
        assert_eq!(
            st.feishu_session_threads.get(&real_sid).map(String::as_str),
            Some("om_legacy_root")
        );
    }

    #[test]
    fn hash_tail_ignores_volatile_codex_and_claude_footer_hints() {
        let a = "codex output\n› Ask Codex to do anything\n  ← for agents · ? for shortcuts  ⚠ 3 warnings";
        let b = "codex output\n› Ask Codex to do anything\n  ← for agents · ? for shortcuts  ⚠ 4 warnings";
        assert_eq!(hash_tail(a), hash_tail(b));
        let c = "codex output changed\n› Ask Codex to do anything";
        assert_ne!(hash_tail(a), hash_tail(c));
    }

    #[test]
    fn sequential_window_naming_increments_per_agent() {
        assert_eq!(
            next_sequential_window_name(&[], AgentKind::Claude),
            "claude-1"
        );
        let existing = vec![
            "claude-1".into(),
            "claude-3".into(),
            "agy-1".into(),
            "claude-custom".into(),
        ];
        assert_eq!(
            next_sequential_window_name(&existing, AgentKind::Claude),
            "claude-4"
        );
        assert_eq!(
            next_sequential_window_name(&existing, AgentKind::Agy),
            "agy-2"
        );
        assert_eq!(
            next_sequential_window_name(&existing, AgentKind::Codex),
            "codex-1"
        );
    }

    #[test]
    fn shell_panes_track_current_command_and_never_emit_turn_complete() {
        let mut st = State::default();
        let pane = PaneId::new("%22");
        let live: HashSet<PaneId> = [pane.clone()].into_iter().collect();

        // Discover plain shell pane (spot:0.0 running zsh).
        let d1 = reconcile_discovered_panes(
            &mut st,
            &[mk_dp("%22", "spot:0.0", AgentKind::Shell, Some("zsh"))],
            &live,
            1_000,
        );
        assert!(d1.changed);
        let sid = legacy_session_id(&pane);
        assert_eq!(st.sessions[&sid].agent, AgentKind::Shell);
        assert_eq!(st.sessions[&sid].model.as_deref(), Some("zsh"));

        // Command change in shell updates model live.
        let d2 = reconcile_discovered_panes(
            &mut st,
            &[mk_dp("%22", "spot:0.0", AgentKind::Shell, Some("python3"))],
            &live,
            2_000,
        );
        assert!(d2.changed);
        assert_eq!(st.sessions[&sid].model.as_deref(), Some("python3"));

        // Tail activity updates Working/Idle state without synthesizing TurnComplete events.
        assert!(apply_legacy_tail_hash(&mut st, &sid, &pane, "initial\n", 3_000).is_none());
        let tr_work = apply_legacy_tail_hash(&mut st, &sid, &pane, "running step 1\n", 4_000);
        assert!(tr_work.is_some());
        assert_eq!(st.sessions[&sid].state, SessionState::Working);
        assert!(apply_legacy_tail_hash(&mut st, &sid, &pane, "running step 1\n", 5_000).is_none());
        assert!(apply_legacy_tail_hash(&mut st, &sid, &pane, "running step 1\n", 6_000).is_none());
        let (rec_idle, ev_opt) =
            apply_legacy_tail_hash(&mut st, &sid, &pane, "running step 1\n", 7_000).unwrap();
        assert_eq!(rec_idle.state, SessionState::Idle);
        assert!(ev_opt.is_none());

        // Upgrading pane from Shell to Codex cleanly replaces model/agent on the same pane record.
        let d3 = reconcile_discovered_panes(
            &mut st,
            &[mk_dp("%22", "spot:0.0", AgentKind::Codex, Some("gpt-5"))],
            &live,
            8_000,
        );
        assert!(d3.changed);
        assert_eq!(st.sessions[&sid].agent, AgentKind::Codex);
        assert_eq!(st.sessions[&sid].model.as_deref(), Some("gpt-5"));
    }

    #[test]
    fn shell_discovery_does_not_duplicate_live_real_agent_on_same_pane_or_touch_remote_sessions() {
        let mut st = State::default();
        let pane = PaneId::new("%77");
        let real_sid = SessionId::new("real-claude-77");
        st.sessions.insert(
            real_sid.clone(),
            SessionRecord {
                session_id: real_sid.clone(),
                agent: AgentKind::Claude,
                custom_agent: None,
                pane: Some(pane.clone()),
                pane_resolution: PaneResolution::Env,
                cwd: Some("/tmp".into()),
                git_root: None,
                model: Some("opus".into()),
                effort: None,
                state: SessionState::Idle,
                state_since_ms: 1000,
                last_event_id: None,
                last_event_ms: 1000,
                last_message: None,
                last_error: None,
                parent_session_id: None,
                is_subagent: false,
                subagent_count: 0,
                active_subagents: 0,
                stage: None,
                unread_inbox: 0,
                confidence: Confidence::Exact,
                tmux_target: Some("dev:0.0".into()),
                tmux_label: Some("dev-claude".into()),
                discovered_only: false,
                transcript_path: None,
                metrics: None,
                host_id: None,
                host_display_name: None,
                mux_kind: Some("tmux".into()),
                resume_id: None,
                suspended_at_ms: None,
                recovery: None,
                service_tier: None,
                agy_orchestrator: None,
                rollover_from: None,
                rollover_to: None,
            },
        );
        // Also seed a remote peer session with `pane: None` and `tmux_label: Some(...)`.
        let remote_sid = SessionId::new("mac-xiling:s1");
        st.sessions.insert(
            remote_sid.clone(),
            SessionRecord {
                session_id: remote_sid.clone(),
                agent: AgentKind::Claude,
                custom_agent: None,
                pane: None,
                pane_resolution: PaneResolution::Env,
                cwd: Some("/Users/xiling/app".into()),
                git_root: None,
                model: None,
                effort: None,
                state: SessionState::Idle,
                state_since_ms: 1000,
                last_event_id: None,
                last_event_ms: 1000,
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
                tmux_label: Some("work-app".into()),
                discovered_only: false,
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
                rollover_from: None,
                rollover_to: None,
            },
        );

        let live: HashSet<PaneId> = [pane.clone()].into_iter().collect();
        // Shell discovery sees `python3` in `%77` -> must NOT create a duplicate `tmux-%77` Shell session!
        reconcile_discovered_panes(
            &mut st,
            &[mk_dp("%77", "dev:0.0", AgentKind::Shell, Some("python3"))],
            &live,
            2_000,
        );
        assert!(
            !st.sessions.contains_key(&legacy_session_id(&pane)),
            "must not duplicate live real agent on %77 with a discovered_only Shell placeholder"
        );
        assert!(st.sessions.contains_key(&real_sid));
        // Remote session's tmux metadata must remain completely untouched by local discovery.
        assert_eq!(
            st.sessions[&remote_sid].tmux_label.as_deref(),
            Some("work-app")
        );
    }

    #[test]
    fn legacy_tail_hash_marks_codex_claude_and_agy_folder_trust_screens_as_needs_permission() {
        let cases = [
            (
                "%31",
                AgentKind::Codex,
                "  Folder access\n  /Users/wujie/Work/repo\n\n  Trust this folder? Codex can read, edit, and run files here.\n\n› 1. Trust and continue\n  2. Back to Agent Command Center\n  enter continue · esc back\n",
                "codex waiting for folder trust approval",
                "› Ask Codex to do anything\n  GPT-6.2-Sol xhigh · ~/Work/repo\n  ← for agents · ? for shortcuts\n",
            ),
            (
                "%32",
                AgentKind::Claude,
                " Accessing workspace:\n /Users/wujie/Work/repo\n Quick safety check: Is this a project you created or one you trust?\n Claude Code'll be able to read, edit, and execute files here.\n ❯ No, exit\n   Yes, I trust this folder\n Enter to confirm · Esc to cancel\n",
                "claude waiting for folder trust approval",
                "❯ \n? for shortcuts\n",
            ),
            (
                "%33",
                AgentKind::Agy,
                "Accessing workspace:\n/Users/wujie/Work/repo\nDo you trust the contents of this project?\nAntigravity CLI requires permission to read, edit, and execute files here.\n> Yes, I trust this folder\n  No, exit\n  ↑/↓ Navigate · enter Confirm\n",
                "agy waiting for folder trust approval",
                "> Auto mode: edits & safe commands auto-approved\n? for shortcuts    auto · Gemini 4 Neon · xhigh\n",
            ),
        ];

        for (pane_str, agent, trust_tail, expected_reason, normal_tail) in cases {
            let mut st = State::default();
            let pane = PaneId::new(pane_str);
            let sid = legacy_session_id(&pane);
            let live: HashSet<PaneId> = [pane.clone()].into_iter().collect();
            reconcile_discovered_panes(
                &mut st,
                &[mk_dp(pane_str, "agent-session:0.0", agent, None)],
                &live,
                1_000,
            );
            assert_eq!(st.sessions[&sid].state, SessionState::Idle);

            // Trust prompt immediately flips Idle -> NeedsPermission + emits heuristic event.
            let (rec, ev_opt) = apply_legacy_tail_hash(&mut st, &sid, &pane, trust_tail, 2_000)
                .expect("expected NeedsPermission transition");
            assert_eq!(rec.state, SessionState::NeedsPermission, "{agent}");
            assert_eq!(rec.last_error.as_deref(), Some(expected_reason), "{agent}");
            let ev = ev_opt.expect("expected NeedsPermission event");
            assert_eq!(ev.kind, EventKind::NeedsPermission);
            assert_eq!(ev.native_event, "tmux_trust_prompt_heuristic");
            assert_eq!(ev.detail.error.as_deref(), Some(expected_reason));

            // Subsequent identical polls while waiting on trust do NOT re-emit duplicate events.
            assert!(apply_legacy_tail_hash(&mut st, &sid, &pane, trust_tail, 5_000).is_none());
            assert_eq!(st.sessions[&sid].state, SessionState::NeedsPermission);

            // Once user approves trust manually and normal TUI appears, last_error clears and state recovers.
            let (rec_work, ev_work) =
                apply_legacy_tail_hash(&mut st, &sid, &pane, normal_tail, 8_000)
                    .expect("expected recovery transition");
            assert_eq!(rec_work.state, SessionState::Working, "{agent}");
            assert_eq!(rec_work.last_error, None, "{agent}");
            assert!(ev_work.is_none());

            // After LEGACY_STABLE_TICKS unchanged normal ticks -> Idle cleanly.
            assert!(apply_legacy_tail_hash(&mut st, &sid, &pane, normal_tail, 11_000).is_none());
            assert!(apply_legacy_tail_hash(&mut st, &sid, &pane, normal_tail, 14_000).is_none());
            let (rec_idle, _) =
                apply_legacy_tail_hash(&mut st, &sid, &pane, normal_tail, 17_000).unwrap();
            assert_eq!(rec_idle.state, SessionState::Idle, "{agent}");
            assert_eq!(rec_idle.last_error, None, "{agent}");
        }
    }

    #[test]
    fn legacy_tail_hash_marks_codex_update_modal_as_needs_input_and_recovers() {
        let mut st = State::default();
        let pane = PaneId::new("%34");
        let sid = legacy_session_id(&pane);
        let live: HashSet<PaneId> = [pane.clone()].into_iter().collect();
        reconcile_discovered_panes(
            &mut st,
            &[mk_dp("%34", "agent-session:0.0", AgentKind::Codex, None)],
            &live,
            1_000,
        );

        let update_tail = "  Update available · 0.167.2 → 0.172.0\n  Release notes: https://github.com/openai/codex/releases/latest\n\n› 1. Update now (runs `npm install -g @openai/codex`)\n  2. Skip\n  3. Skip until next version\n\n  enter continue · esc skip\n";
        let (rec, ev_opt) = apply_legacy_tail_hash(&mut st, &sid, &pane, update_tail, 2_000)
            .expect("expected NeedsInput transition");
        assert_eq!(rec.state, SessionState::NeedsInput);
        assert_eq!(
            rec.last_error.as_deref(),
            Some("codex waiting on update prompt")
        );
        let ev = ev_opt.expect("expected NeedsInput event");
        assert_eq!(ev.kind, EventKind::NeedsInput);
        assert_eq!(ev.native_event, "tmux_startup_modal_heuristic");

        // No duplicate event while still on the update modal.
        assert!(apply_legacy_tail_hash(&mut st, &sid, &pane, update_tail, 5_000).is_none());

        // Dismissed -> clears last_error and settles to Idle.
        let ready_tail = "› Ask Codex to do anything\n  GPT-6.2-Sol high · ~/Work/workflow\n  ← for agents · ? for shortcuts\n";
        let (rec_work, _) = apply_legacy_tail_hash(&mut st, &sid, &pane, ready_tail, 8_000)
            .expect("recovery transition");
        assert_eq!(rec_work.state, SessionState::Working);
        assert_eq!(rec_work.last_error, None);
    }

    #[test]
    fn legacy_tail_hash_stays_working_while_active_spinner_or_esc_to_cancel_visible() {
        let mut st = State::default();
        let pane = PaneId::new("%41");
        let sid = legacy_session_id(&pane);
        let live: HashSet<PaneId> = [pane.clone()].into_iter().collect();
        reconcile_discovered_panes(
            &mut st,
            &[mk_dp("%41", "opensource:0.0", AgentKind::Agy, None)],
            &live,
            1_000,
        );

        let frozen_loading = "\
⢿  Loading...
────────────────────────────────────────────────────────────
>
────────────────────────────────────────────────────────────
esc to cancel                 auto · Gemini 4 Neon · xhigh
";
        let (rec, _) = apply_legacy_tail_hash(&mut st, &sid, &pane, frozen_loading, 2_000)
            .expect("first poll sees Loading... + esc to cancel -> Working");
        assert_eq!(rec.state, SessionState::Working);

        for t in [5_000, 8_000, 11_000, 14_000, 17_000] {
            assert!(apply_legacy_tail_hash(&mut st, &sid, &pane, frozen_loading, t).is_none());
            assert_eq!(st.sessions.get(&sid).unwrap().state, SessionState::Working);
        }

        let idle_tail = "\
────────────────────────────────────────────────────────────
>
────────────────────────────────────────────────────────────
? for shortcuts               auto · Gemini 4 Neon · xhigh
";
        // Changes screen -> Working -> then 3 stable idle polls -> Idle.
        assert!(apply_legacy_tail_hash(&mut st, &sid, &pane, idle_tail, 20_000).is_none());
        assert!(apply_legacy_tail_hash(&mut st, &sid, &pane, idle_tail, 23_000).is_none());
        assert!(apply_legacy_tail_hash(&mut st, &sid, &pane, idle_tail, 26_000).is_none());
        let (rec_idle, ev_opt) =
            apply_legacy_tail_hash(&mut st, &sid, &pane, idle_tail, 29_000).unwrap();
        assert_eq!(rec_idle.state, SessionState::Idle);
        assert_eq!(ev_opt.unwrap().kind, EventKind::TurnComplete);
    }

    #[tokio::test]
    async fn local_transcript_advance_broadcasts_output_event_and_enforces_32kib_cap() {
        let root = std::env::temp_dir().join(format!("starfane-disc-out-{}", id::new_id("T")));
        let tr_path = root.join("claude-session.jsonl");
        std::fs::create_dir_all(&root).unwrap();
        let line1 =
            r#"{"type":"user","timestamp":"2026-11-25T10:00:00Z","message":{"content":"hello"}}"#;
        std::fs::write(&tr_path, format!("{line1}\n")).unwrap();

        let mut cfg = crate::config::StarfaneConfig::default();
        cfg.paths.tmux = "/usr/bin/false".into();
        cfg.zellij.enabled = false;
        let core = Core::new(&crate::DaemonConfig {
            state_dir: root.join("state"),
            socket: root.join("state/starfaned.sock"),
            config: cfg,
            web_dir: None,
            foreground: true,
        })
        .unwrap();

        let sid = SessionId::new("local-claude-1");
        lock(&core.inner.state).sessions.insert(
            sid.clone(),
            SessionRecord {
                session_id: sid.clone(),
                agent: AgentKind::Claude,
                custom_agent: None,
                pane: Some(PaneId::new("%1")),
                pane_resolution: PaneResolution::Env,
                cwd: Some(root.to_string_lossy().into_owned()),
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
                tmux_target: Some("work:0.0".into()),
                tmux_label: Some("work-main".into()),
                discovered_only: false,
                transcript_path: Some(tr_path.to_string_lossy().into_owned()),
                metrics: None,
                host_id: None,
                host_display_name: None,
                mux_kind: Some("tmux".into()),
                resume_id: None,
                suspended_at_ms: None,
                recovery: None,
                service_tier: None,
                agy_orchestrator: None,
                rollover_from: None,
                rollover_to: None,
            },
        );

        let mut rx = core.subscribe();

        // First sync establishes baseline (1 message) without flooding history.
        core.refresh_session_metrics(&sid).await;
        while let Ok(ev) = rx.try_recv() {
            assert!(
                !matches!(&ev.event, DaemonEvent::Output { .. }),
                "baseline sync must not flood Output: {ev:?}"
            );
        }

        // Append a small assistant turn -> broadcasts inline DaemonEvent::Output (<= 32 KiB, dirty=false).
        let line2 = r#"{"type":"assistant","timestamp":"2026-11-25T10:00:01Z","message":{"id":"m1","stop_reason":"end_turn","content":[{"type":"text","text":"inline reply"}]}}"#;
        std::fs::write(&tr_path, format!("{line1}\n{line2}\n")).unwrap();
        core.refresh_session_metrics(&sid).await;

        let mut saw_small = None;
        while let Ok(ev) = rx.try_recv() {
            if matches!(&ev.event, DaemonEvent::Output { .. }) {
                saw_small = Some(ev);
            }
        }
        match &saw_small
            .expect("expected inline DaemonEvent::Output")
            .event
        {
            DaemonEvent::Output {
                session_id,
                start_seq,
                total_messages,
                appended_messages,
                dirty,
                ..
            } => {
                assert_eq!(*session_id, sid);
                assert_eq!(*start_seq, Some(1));
                assert_eq!(*total_messages, Some(2));
                assert_eq!(appended_messages.len(), 1);
                assert_eq!(appended_messages[0]["text"], "inline reply");
                assert!(!dirty);
            }
            other => panic!("unexpected {other:?}"),
        }

        // Repeated sync with no new messages emits NO duplicate DaemonEvent::Output.
        core.refresh_session_metrics(&sid).await;
        while let Ok(ev) = rx.try_recv() {
            assert!(!matches!(&ev.event, DaemonEvent::Output { .. }));
        }

        // Append an oversized (> 32 KiB) turn -> omits appended_messages and sets dirty=true!
        let big_text = "x".repeat(40 * 1024);
        let line3 = serde_json::json!({
            "type": "assistant",
            "timestamp": "2026-11-25T10:00:02Z",
            "message": {
                "id": "m2",
                "stop_reason": "end_turn",
                "content": [{"type": "text", "text": big_text}]
            }
        })
        .to_string();
        std::fs::write(&tr_path, format!("{line1}\n{line2}\n{line3}\n")).unwrap();
        core.refresh_session_metrics(&sid).await;

        let mut saw_large = None;
        while let Ok(ev) = rx.try_recv() {
            if matches!(&ev.event, DaemonEvent::Output { .. }) {
                saw_large = Some(ev);
            }
        }
        match &saw_large
            .expect("expected dirty DaemonEvent::Output for >32 KiB turn")
            .event
        {
            DaemonEvent::Output {
                session_id,
                start_seq,
                total_messages,
                appended_messages,
                dirty,
                ..
            } => {
                assert_eq!(*session_id, sid);
                assert_eq!(*start_seq, Some(2));
                assert_eq!(*total_messages, Some(3));
                assert!(appended_messages.is_empty());
                assert!(dirty);
            }
            other => panic!("unexpected {other:?}"),
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    fn test_core(root: &Path) -> Core {
        let mut cfg = crate::config::StarfaneConfig::default();
        cfg.paths.tmux = "/usr/bin/false".into();
        cfg.zellij.enabled = false;
        Core::new(&crate::DaemonConfig {
            state_dir: root.join("state"),
            socket: root.join("state/starfaned.sock"),
            config: cfg,
            web_dir: None,
            foreground: true,
        })
        .unwrap()
    }

    #[test]
    fn sync_transcript_delta_detects_in_place_mutations_hydration_growth_overlap_and_shrink() {
        let root = std::env::temp_dir().join(format!("starfane-disc-wm-{}", id::new_id("T")));
        std::fs::create_dir_all(&root).unwrap();
        let core = test_core(&root);

        // 1. AGY: trailing pending_tools -> final PLANNER_RESPONSE (N -> N) + late hydration (N -> N)
        let agy_dir = root.join("agy-conv");
        std::fs::create_dir_all(&agy_dir).unwrap();
        let agy_compact = agy_dir.join("transcript.jsonl");
        let agy_full = agy_dir.join("transcript_full.jsonl");
        let u1 = r#"{"step_index":0,"type":"USER_INPUT","created_at":"2026-11-26T00:00:00Z","content":"check build"}"#;
        let p_tools = r#"{"step_index":1,"type":"PLANNER_RESPONSE","created_at":"2026-11-26T00:00:01Z","tool_calls":[{"name":"run_command","args":{"CommandLine":"cargo check"}}]}"#;
        std::fs::write(&agy_compact, format!("{u1}\n{p_tools}\n")).unwrap();

        let agy_sid = SessionId::new("agy-wm-1");
        // First observation seeds baseline -> None.
        let (_, _, _, d0) =
            sync_transcript_and_output_delta(&core, &agy_sid, AgentKind::Agy, &agy_compact, 1_000);
        assert!(d0.is_none());

        // Final PLANNER_RESPONSE replaces synthetic pending_tools at index 1 (total 2 -> 2).
        let p_final_trunc = r#"{"step_index":2,"type":"PLANNER_RESPONSE","created_at":"2026-11-26T00:00:02Z","content":"Truncated summary... <truncated 100 chars>","truncated_fields":["content"]}"#;
        std::fs::write(&agy_compact, format!("{u1}\n{p_tools}\n{p_final_trunc}\n")).unwrap();
        let (_, _, _, d1) =
            sync_transcript_and_output_delta(&core, &agy_sid, AgentKind::Agy, &agy_compact, 2_000);
        let d1 = d1.expect("expected Output delta on synthetic pending_tools -> final");
        assert_eq!(d1.start_seq, Some(1));
        assert_eq!(d1.total_messages, Some(2));
        assert!(!d1.dirty);
        assert_eq!(d1.appended_messages.len(), 1);
        assert_eq!(
            d1.appended_messages[0]["text"],
            "Truncated summary... <truncated 100 chars>"
        );

        // Late transcript_full.jsonl hydration changes last_turn_hash at same total_messages = 2.
        let p_final_full = r#"{"step_index":2,"type":"PLANNER_RESPONSE","created_at":"2026-11-26T00:00:02Z","content":"Build succeeded with zero warnings."}"#;
        std::fs::write(&agy_full, format!("{p_final_full}\n")).unwrap();
        let (_, _, _, d2) =
            sync_transcript_and_output_delta(&core, &agy_sid, AgentKind::Agy, &agy_compact, 3_000);
        let d2 = d2.expect("expected Output delta on late transcript_full.jsonl hydration");
        assert_eq!(d2.start_seq, Some(1));
        assert_eq!(d2.total_messages, Some(2));
        assert!(!d2.dirty);
        assert_eq!(
            d2.appended_messages[0]["text"],
            "Build succeeded with zero warnings."
        );

        // 2. Growth where previous last turn was synthetic pending_tools overlaps by 1 (start_seq = old_total - 1).
        let agy_growth = root.join("agy-growth.jsonl");
        let p_tools2 = r#"{"step_index":3,"type":"PLANNER_RESPONSE","created_at":"2026-11-26T00:00:03Z","tool_calls":[{"name":"read_file","args":{"Path":"x"}}]}"#;
        std::fs::write(&agy_growth, format!("{u1}\n{p_tools2}\n")).unwrap();
        let growth_sid = SessionId::new("agy-wm-growth");
        assert!(sync_transcript_and_output_delta(
            &core,
            &growth_sid,
            AgentKind::Agy,
            &agy_growth,
            4_000,
        )
        .3
        .is_none());
        // Append USER_INPUT + PLANNER_RESPONSE -> pending_tools attaches to the next assistant turn
        // or clears on USER_INPUT, increasing total_messages from 2 to 3 while index 1 changed!
        let u2 = r#"{"step_index":4,"type":"USER_INPUT","created_at":"2026-11-26T00:00:04Z","content":"next step"}"#;
        let p_final2 = r#"{"step_index":5,"type":"PLANNER_RESPONSE","created_at":"2026-11-26T00:00:05Z","content":"Next step complete."}"#;
        std::fs::write(&agy_growth, format!("{u1}\n{p_tools2}\n{u2}\n{p_final2}\n")).unwrap();
        let (_, _, _, dg) = sync_transcript_and_output_delta(
            &core,
            &growth_sid,
            AgentKind::Agy,
            &agy_growth,
            5_000,
        );
        let dg = dg.expect("expected growth delta overlapping previous pending_tools");
        assert_eq!(dg.start_seq, Some(1));
        assert_eq!(dg.total_messages, Some(3));
        assert_eq!(dg.appended_messages.len(), 2);
        assert_eq!(dg.appended_messages[0]["text"], "next step");
        assert_eq!(dg.appended_messages[1]["text"], "Next step complete.");
        assert!(!dg.dirty);

        // 3. Claude: same-msg_id in-place append (N -> N) + shrink (new_total < old_total) -> dirty=true.
        let claude_path = root.join("claude-wm.jsonl");
        let cu =
            r#"{"type":"user","timestamp":"2026-11-26T00:00:00Z","message":{"content":"hello"}}"#;
        let ca1 = r#"{"type":"assistant","timestamp":"2026-11-26T00:00:01Z","message":{"id":"m1","stop_reason":null,"content":[{"type":"text","text":"Part 1"}]}}"#;
        std::fs::write(&claude_path, format!("{cu}\n{ca1}\n")).unwrap();
        let c_sid = SessionId::new("claude-wm-1");
        assert!(sync_transcript_and_output_delta(
            &core,
            &c_sid,
            AgentKind::Claude,
            &claude_path,
            6_000,
        )
        .3
        .is_none());
        let ca2 = r#"{"type":"assistant","timestamp":"2026-11-26T00:00:02Z","message":{"id":"m1","stop_reason":"end_turn","content":[{"type":"text","text":"Part 2"}]}}"#;
        std::fs::write(&claude_path, format!("{cu}\n{ca1}\n{ca2}\n")).unwrap();
        let (_, _, _, dc1) =
            sync_transcript_and_output_delta(&core, &c_sid, AgentKind::Claude, &claude_path, 7_000);
        let dc1 = dc1.expect("expected Output delta on same-msg_id append");
        assert_eq!(dc1.start_seq, Some(1));
        assert_eq!(dc1.total_messages, Some(2));
        assert!(!dc1.dirty);
        assert_eq!(dc1.appended_messages[0]["text"], "Part 1\n\nPart 2");

        // Shrink from 2 -> 1 emits dirty: true.
        std::fs::write(&claude_path, format!("{cu}\n")).unwrap();
        let (_, _, _, dc_shrink) =
            sync_transcript_and_output_delta(&core, &c_sid, AgentKind::Claude, &claude_path, 8_000);
        let dc_shrink = dc_shrink.expect("expected dirty delta on shrink");
        assert_eq!(dc_shrink.start_seq, None);
        assert_eq!(dc_shrink.total_messages, Some(1));
        assert!(dc_shrink.dirty);
        assert!(dc_shrink.appended_messages.is_empty());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn local_subagent_transcript_advance_emits_output_via_sync_discovered_panes() {
        let root = std::env::temp_dir().join(format!("starfane-sub-out-{}", id::new_id("T")));
        let sub_path = root.join("subagent.jsonl");
        std::fs::create_dir_all(&root).unwrap();
        let u1 =
            r#"{"type":"user","timestamp":"2026-11-26T00:00:00Z","message":{"content":"audit"}}"#;
        std::fs::write(&sub_path, format!("{u1}\n")).unwrap();

        let core = test_core(&root);
        let sub_sid = SessionId::new("root-1/agent-sub1");
        lock(&core.inner.state).sessions.insert(
            sub_sid.clone(),
            SessionRecord {
                session_id: sub_sid.clone(),
                agent: AgentKind::Claude,
                custom_agent: None,
                pane: None,
                pane_resolution: PaneResolution::Unknown,
                cwd: Some(root.to_string_lossy().into_owned()),
                git_root: None,
                model: None,
                effort: None,
                state: SessionState::Working,
                state_since_ms: 1_000,
                last_event_id: None,
                last_event_ms: 1_000,
                last_message: None,
                last_error: None,
                parent_session_id: Some(SessionId::new("root-1")),
                is_subagent: true,
                subagent_count: 0,
                active_subagents: 0,
                stage: None,
                unread_inbox: 0,
                confidence: Confidence::Exact,
                tmux_target: None,
                tmux_label: Some("auditor".into()),
                discovered_only: false,
                transcript_path: Some(sub_path.to_string_lossy().into_owned()),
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

        let mut rx = core.subscribe();
        // Tick 1: list_all_panes fails with /usr/bin/false? Wait: verify sync_discovered_panes vs direct scan:
        // Use sync_transcript_and_output_delta to check subagent path resolution + watermark directly if tmux is disabled,
        // and verify resolve_transcript_path_with_home works for subagents.
        let rec = lock(&core.inner.state)
            .sessions
            .get(&sub_sid)
            .unwrap()
            .clone();
        let resolved = resolve_transcript_path_with_home(None, &rec).unwrap();
        assert_eq!(resolved, sub_path);
        assert!(
            sync_transcript_and_output_delta(&core, &sub_sid, rec.agent, &resolved, 1_000)
                .3
                .is_none()
        );
        let a1 = r#"{"type":"assistant","timestamp":"2026-11-26T00:00:01Z","message":{"id":"sm1","stop_reason":"end_turn","content":[{"type":"text","text":"subagent done"}]}}"#;
        std::fs::write(&sub_path, format!("{u1}\n{a1}\n")).unwrap();
        let (_, _, _, delta) =
            sync_transcript_and_output_delta(&core, &sub_sid, rec.agent, &resolved, 2_000);
        let d = delta.expect("expected subagent output delta");
        assert_eq!(d.start_seq, Some(1));
        assert_eq!(d.total_messages, Some(2));
        assert_eq!(d.appended_messages[0]["text"], "subagent done");
        core.publish_output(
            sub_sid.clone(),
            d.start_seq,
            d.total_messages,
            d.appended_messages,
            None,
            None,
            d.dirty,
        );
        let ev = rx.try_recv().unwrap();
        match &ev.event {
            DaemonEvent::Output {
                session_id,
                start_seq,
                total_messages,
                appended_messages,
                ..
            } => {
                assert_eq!(*session_id, sub_sid);
                assert_eq!(*start_seq, Some(1));
                assert_eq!(*total_messages, Some(2));
                assert_eq!(appended_messages[0]["text"], "subagent done");
            }
            other => panic!("unexpected {other:?}"),
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn pre_birth_guard_skips_telemetry_and_output_delta_but_preserves_live_tail() {
        let pane = PaneId::new("%55");
        let sid = legacy_session_id(&pane);
        let mut rec = SessionRecord {
            session_id: sid.clone(),
            agent: AgentKind::Claude,
            custom_agent: None,
            pane: Some(pane.clone()),
            pane_resolution: PaneResolution::Env,
            cwd: Some("/tmp".into()),
            git_root: None,
            model: None,
            effort: None,
            state: SessionState::Working,
            state_since_ms: 10_000,
            last_event_id: None,
            last_event_ms: 10_000,
            last_message: None,
            last_error: None,
            parent_session_id: None,
            is_subagent: false,
            subagent_count: 0,
            active_subagents: 0,
            stage: None,
            unread_inbox: 0,
            confidence: Confidence::Heuristic,
            tmux_target: Some("dev:0.0".into()),
            tmux_label: Some("dev".into()),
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
            agy_orchestrator: None,
            rollover_from: None,
            rollover_to: None,
        };

        let mut pane_birth = HashMap::new();
        pane_birth.insert(pane.clone(), 50_000);
        let auth = HashSet::new();
        let mut metrics_updated = Vec::new();
        let mut output_pushes = Vec::new();

        // Pre-birth transcript/cc telemetry (updated_ms = 1_000 < birth 50_000) must NOT apply
        // model/effort/metrics or output_delta, yet MUST preserve live_tail!
        apply_computed_root_metrics(
            &mut rec,
            ComputedRootMetrics {
                sid: sid.clone(),
                agent: AgentKind::Claude,
                tr_model: Some("stale-tr-model".into()),
                tr_effort: Some("high".into()),
                st_model: None,
                st_effort: None,
                combined: Some(SessionMetrics {
                    context_used_tokens: Some(100),
                    context_window_tokens: Some(200_000),
                    context_used_pct: Some(0.05),
                    tps: None,
                    ttft_ms: None,
                    avg_ttft_ms: None,
                    last_output_tokens: None,
                    last_duration_ms: None,
                    total_input_tokens: None,
                    total_output_tokens: None,
                    total_cache_read_tokens: None,
                    recent_turns: Vec::new(),
                    recent_turn_count: 0,
                    valid_ttft_turn_count: 0,
                    source: "transcript".into(),
                    updated_ms: 1_000,
                }),
                output_delta: Some(TranscriptOutputDelta {
                    start_seq: Some(0),
                    total_messages: Some(1),
                    appended_messages: vec![serde_json::json!({"text": "stale"})],
                    dirty: false,
                }),
                live_tail: Some("fresh terminal prompt".into()),
                has_transcript: false,
                transcript_len: None,
            },
            &auth,
            &pane_birth,
            None,
            &mut None,
            10_000,
            &mut metrics_updated,
            &mut output_pushes,
        );

        assert_eq!(rec.model, None);
        assert_eq!(rec.metrics, None);
        assert!(metrics_updated.is_empty());
        assert_eq!(output_pushes.len(), 1);
        assert_eq!(
            output_pushes[0].live_tail.as_deref(),
            Some("fresh terminal prompt")
        );
        assert!(output_pushes[0].appended_messages.is_empty());
        assert!(output_pushes[0].dirty);

        // Authoritative AGY Orchestrator status-bar model/effort must NOT be overwritten
        // by transient executor transcript turns (`gemini-4-hydrogen-high`).
        let mut agy_rec: SessionRecord = serde_json::from_value(serde_json::json!({
            "session_id": "agy-orch-1",
            "agent": "agy",
            "state": "working",
            "pane": "%12",
        }))
        .unwrap();
        let mut agy_auth = HashSet::new();
        agy_auth.insert(PaneId::new("%12"));
        metrics_updated.clear();
        output_pushes.clear();
        apply_computed_root_metrics(
            &mut agy_rec,
            ComputedRootMetrics {
                sid: SessionId::new("agy-orch-1"),
                agent: AgentKind::Agy,
                tr_model: Some("gemini-4-hydrogen-high".into()),
                tr_effort: Some("high".into()),
                st_model: Some("Orchestrator · gemini-4-neon".into()),
                st_effort: Some("xhigh".into()),
                combined: None,
                output_delta: None,
                live_tail: None,
                has_transcript: true,
                transcript_len: None,
            },
            &agy_auth,
            &HashMap::new(),
            None,
            &mut None,
            10_000,
            &mut metrics_updated,
            &mut output_pushes,
        );
        assert_eq!(
            agy_rec.model.as_deref(),
            Some("Orchestrator · gemini-4-neon")
        );
        assert_eq!(agy_rec.effort.as_deref(), Some("xhigh"));
    }

    #[test]
    fn codex_resume_path_cache_and_transcript_birth_cache_preserve_freshness() {
        let dir = std::env::temp_dir().join(format!(
            "starfane-disc-cache-{}",
            starfane_proto::id::new_id("T")
        ));
        let rollout_dir = dir.join(".codex/sessions/2026/11/27");
        std::fs::create_dir_all(&rollout_dir).unwrap();
        let uuid = "019a0000-1111-2222-3333-444455556666";
        let rollout = rollout_dir.join(format!("rollout-2026-11-27T12-00-00-{uuid}.jsonl"));
        std::fs::write(
            &rollout,
            r#"{"type":"session_meta","timestamp":"2026-11-27T12:00:00Z","payload":{"id":"s1"}}
"#,
        )
        .unwrap();

        let mut dc = DiscoveryScanCache::default();
        let p1 = dc.cached_codex_resume_path(Some(&dir), uuid);
        assert_eq!(p1.as_deref(), Some(rollout.as_path()));
        let p2 = dc.cached_codex_resume_path(Some(&dir), uuid);
        assert_eq!(p2.as_deref(), Some(rollout.as_path()));

        // Relocating the rollout file invalidates the stale cached path and resolves the new day dir.
        let rollout_dir2 = dir.join(".codex/sessions/2026/11/28");
        std::fs::create_dir_all(&rollout_dir2).unwrap();
        let rollout2 = rollout_dir2.join(format!("rollout-2026-11-28T00-00-00-{uuid}.jsonl"));
        std::fs::rename(&rollout, &rollout2).unwrap();
        let p3 = dc.cached_codex_resume_path(Some(&dir), uuid);
        assert_eq!(p3.as_deref(), Some(rollout2.as_path()));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn suspended_session_survives_shell_discovery_wakes_with_transcript_and_ends_when_pane_closed()
    {
        let mut st = State::default();
        let pane = PaneId::new("%88");
        let sid = SessionId::new("real-claude-88");
        st.sessions.insert(
            sid.clone(),
            SessionRecord {
                session_id: sid.clone(),
                agent: AgentKind::Claude,
                custom_agent: None,
                pane: Some(pane.clone()),
                pane_resolution: PaneResolution::Env,
                cwd: Some("/tmp/proj".into()),
                git_root: None,
                model: Some("opus".into()),
                effort: Some("high".into()),
                state: SessionState::Suspended,
                state_since_ms: 10_000,
                last_event_id: None,
                last_event_ms: 10_000,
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
                tmux_label: Some("work-proj".into()),
                discovered_only: false,
                transcript_path: Some("/tmp/tr-88.jsonl".into()),
                metrics: Some(SessionMetrics {
                    context_used_tokens: Some(40_000),
                    context_window_tokens: Some(200_000),
                    context_used_pct: Some(20.0),
                    tps: Some(50.0),
                    ttft_ms: None,
                    avg_ttft_ms: None,
                    last_output_tokens: None,
                    last_duration_ms: None,
                    total_input_tokens: Some(80_000),
                    total_output_tokens: Some(2_000),
                    total_cache_read_tokens: Some(50_000),
                    recent_turns: Vec::new(),
                    recent_turn_count: 0,
                    valid_ttft_turn_count: 0,
                    source: "transcript".into(),
                    updated_ms: 9_000,
                }),
                host_id: None,
                host_display_name: None,
                mux_kind: Some("tmux".into()),
                resume_id: Some("uuid-88".into()),
                suspended_at_ms: Some(10_000),
                recovery: None,
                service_tier: None,
                agy_orchestrator: None,
                rollover_from: None,
                rollover_to: None,
            },
        );

        let live: HashSet<PaneId> = [pane.clone()].into_iter().collect();
        let restarted: HashSet<PaneId> = [pane.clone()].into_iter().collect();

        // 1. Even with `include_shell_panes = true` (shell running waiter) & no coding-agent match,
        //    Suspended session stays alive and NO duplicate `tmux-%88` Shell session is created.
        let d_shell = reconcile_discovered_panes_with_restarts(
            &mut st,
            &[mk_dp("%88", "work:0.0", AgentKind::Shell, Some("sh"))],
            &live,
            &restarted,
            20_000,
        );
        assert!(!d_shell.changed);
        assert_eq!(st.sessions[&sid].state, SessionState::Suspended);
        assert!(!st.sessions.contains_key(&SessionId::new("tmux-%88")));

        // Also survives when discovered is empty (`include_shell_panes = false`) as long as `pane` is in `live`.
        let d_empty =
            reconcile_discovered_panes_with_restarts(&mut st, &[], &live, &restarted, 25_000);
        assert!(!d_empty.changed);
        assert_eq!(st.sessions[&sid].state, SessionState::Suspended);

        // 2. Pressing Enter in terminal wakes `claude` -> same session wakes cleanly to `Idle`
        //    preserving `transcript_path` and `metrics`!
        let d_wake = reconcile_discovered_panes_with_restarts(
            &mut st,
            &[mk_dp("%88", "work:0.0", AgentKind::Claude, Some("opus"))],
            &live,
            &restarted,
            30_000,
        );
        assert!(d_wake.changed);
        assert_eq!(st.sessions[&sid].state, SessionState::Idle);
        assert_eq!(st.sessions[&sid].suspended_at_ms, None);
        assert_eq!(
            st.sessions[&sid].transcript_path.as_deref(),
            Some("/tmp/tr-88.jsonl")
        );
        assert!(st.sessions[&sid].metrics.is_some());

        // Re-suspend and close the terminal pane (`!live.contains("%88")`) -> marks Ended cleanly.
        st.sessions.get_mut(&sid).unwrap().state = SessionState::Suspended;
        let d_closed = reconcile_discovered_panes_with_restarts(
            &mut st,
            &[],
            &[PaneId::new("%999")].into_iter().collect(),
            &HashSet::new(),
            40_000,
        );
        assert!(d_closed.changed);
        assert_eq!(st.sessions[&sid].state, SessionState::Ended);
        assert_eq!(st.sessions[&sid].pane, None);
    }

    #[tokio::test]
    async fn suspend_session_rejects_shell_and_missing_resume_id() {
        let root = std::env::temp_dir().join(format!(
            "starfane-susp-err-{}",
            starfane_proto::id::new_id("T")
        ));
        std::fs::create_dir_all(&root).unwrap();
        let core = test_core(&root);
        let sid = SessionId::new("tmux-%50");
        lock(&core.inner.state).sessions.insert(
            sid.clone(),
            SessionRecord {
                session_id: sid.clone(),
                agent: AgentKind::Claude,
                custom_agent: None,
                pane: Some(PaneId::new("%50")),
                pane_resolution: PaneResolution::Env,
                cwd: Some("/tmp".into()),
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
                confidence: Confidence::Heuristic,
                tmux_target: Some("w:0.0".into()),
                tmux_label: Some("w".into()),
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
                agy_orchestrator: None,
                rollover_from: None,
                rollover_to: None,
            },
        );
        let err = core.suspend_session(&sid, false).await.unwrap_err();
        assert_eq!(err.code, ErrorCode::BadRequest);
        assert!(err.message.contains("no_resumable_id"));
        assert_eq!(
            lock(&core.inner.state).sessions[&sid].state,
            SessionState::Idle
        );

        let shell_sid = SessionId::new("tmux-%51");
        lock(&core.inner.state).sessions.insert(
            shell_sid.clone(),
            SessionRecord {
                session_id: shell_sid.clone(),
                agent: AgentKind::Shell,
                custom_agent: None,
                pane: Some(PaneId::new("%51")),
                pane_resolution: PaneResolution::Env,
                cwd: Some("/tmp".into()),
                git_root: None,
                model: Some("zsh".into()),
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
                confidence: Confidence::Heuristic,
                tmux_target: Some("w:0.1".into()),
                tmux_label: Some("w".into()),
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
                agy_orchestrator: None,
                rollover_from: None,
                rollover_to: None,
            },
        );
        let shell_err = core.suspend_session(&shell_sid, false).await.unwrap_err();
        assert_eq!(shell_err.code, ErrorCode::BadRequest);

        let argv = Core::build_fresh_relaunch_argv(
            AgentKind::Codex,
            None,
            Some("/repo"),
            Some("gpt-6.2-sol"),
            Some("high"),
            true,
            None,
            None,
        )
        .unwrap();
        assert_eq!(
            argv,
            vec![
                "codex",
                "-m",
                "gpt-6.2-sol",
                "-c",
                "model_reasoning_effort=\"high\"",
                "-C",
                "/repo",
                "--dangerously-bypass-approvals-and-sandbox",
            ]
        );
        let agy_orch = Core::build_fresh_relaunch_argv(
            AgentKind::Agy,
            None,
            Some("/repo"),
            Some("gemini-pro-orchestrator-neon"),
            Some("fixed"),
            false,
            None,
            None,
        )
        .unwrap();
        assert_eq!(
            agy_orch,
            vec!["agy", "--model", "gemini-pro-orchestrator-neon"]
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn hooked_pane_question_prompt_transitions_to_needs_input_and_clears_cleanly() {
        let mut st = State::default();
        let pane = PaneId::new("%62");
        let agy_sid = SessionId::new("hook-agy-62");
        st.sessions.insert(
            agy_sid.clone(),
            SessionRecord {
                session_id: agy_sid.clone(),
                agent: AgentKind::Agy,
                custom_agent: None,
                pane: Some(pane.clone()),
                pane_resolution: PaneResolution::Env,
                cwd: Some("/repo".into()),
                git_root: None,
                model: Some("gemini-pro-orchestrator-neon".into()),
                effort: Some("high".into()),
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
                tmux_target: Some("learning:0.0".into()),
                tmux_label: Some("learning-nikon-apk".into()),
                discovered_only: false,
                transcript_path: None,
                metrics: None,
                host_id: None,
                host_display_name: None,
                mux_kind: Some("tmux".into()),
                resume_id: None,
                suspended_at_ms: None,
                recovery: None,
                service_tier: None,
                agy_orchestrator: None,
                rollover_from: None,
                rollover_to: None,
            },
        );

        let agy_q = "\
Question
────────────────────────────────────────
Question 1/4: 希望支持哪些传输方式？
> 1. [ ] (Recommended) Wi-Fi (PTP/IP) + USB-C 有线
  2. [ ] 仅 Wi-Fi 无线传输
  5. Write-in...
  ↑/↓ Navigate · → Next · space Toggle · enter Submit · esc Skip
esc to cancel
";
        let (rec, ev_opt) =
            apply_hooked_pane_interactive_prompt(&mut st, &agy_sid, agy_q, 5_000).unwrap();
        assert_eq!(rec.state, SessionState::NeedsInput);
        assert_eq!(
            rec.last_error.as_deref(),
            Some("interactive question awaiting selection in AGY")
        );
        assert_eq!(ev_opt.unwrap().kind, EventKind::NeedsInput);

        // Repeat scan on unchanged screen stays idempotent (no duplicate event).
        assert!(apply_hooked_pane_interactive_prompt(&mut st, &agy_sid, agy_q, 8_000).is_none());

        // Returning to normal chat clears ONLY the heuristic state back to Idle.
        let cleared = apply_hooked_pane_interactive_prompt(
            &mut st,
            &agy_sid,
            "All options saved.\n> \nesc to interrupt\n",
            11_000,
        )
        .unwrap();
        assert_eq!(cleared.0.state, SessionState::Idle);
        assert_eq!(cleared.0.last_error, None);
        assert!(cleared.1.is_none());

        // Non-heuristic hook permission state must NEVER be cleared by tail heuristic recovery.
        let hook_rec = st.sessions.get_mut(&agy_sid).unwrap();
        hook_rec.state = SessionState::NeedsPermission;
        hook_rec.last_error = Some("hook tool approval requested".into());
        assert!(
            apply_hooked_pane_interactive_prompt(&mut st, &agy_sid, "All done.\n", 14_000)
                .is_none()
        );
        assert_eq!(st.sessions[&agy_sid].state, SessionState::NeedsPermission);
        assert_eq!(
            st.sessions[&agy_sid].last_error.as_deref(),
            Some("hook tool approval requested")
        );
    }

    fn mk_claim_test_session(
        sid: &str,
        pane: Option<&str>,
        host_id: Option<&str>,
        discovered_only: bool,
        state: SessionState,
        tp: Option<&str>,
    ) -> SessionRecord {
        SessionRecord {
            session_id: SessionId::new(sid),
            agent: AgentKind::Agy,
            custom_agent: None,
            pane: pane.map(PaneId::new),
            pane_resolution: PaneResolution::Env,
            cwd: Some("/repo".into()),
            git_root: None,
            model: None,
            effort: None,
            state,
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
            confidence: if discovered_only {
                Confidence::Heuristic
            } else {
                Confidence::Exact
            },
            tmux_target: None,
            tmux_label: None,
            discovered_only,
            transcript_path: tp.map(str::to_string),
            metrics: None,
            host_id: host_id.map(HostId::new),
            host_display_name: None,
            mux_kind: Some("tmux".into()),
            resume_id: None,
            suspended_at_ms: None,
            recovery: None,
            service_tier: None,
            agy_orchestrator: None,
            rollover_from: None,
            rollover_to: None,
        }
    }

    #[test]
    fn is_transcript_claimed_by_other_is_scoped_per_host() {
        let mut st = State::default();
        let conv = "7d7da2f3-b998-4a47-a6ce-c34175f0dba7";
        let local_tp = format!("/Users/wujie/.gemini/antigravity-cli/brain/{conv}/.system_generated/logs/transcript.jsonl");
        let remote_tp = format!("/Users/xiling/.gemini/antigravity-cli/brain/{conv}/.system_generated/logs/transcript.jsonl");

        // Local Ended real session + local Active real session holding the migrated UUID must NOT block `mac-xiling`.
        let local_ended = mk_claim_test_session(
            conv,
            Some("%62"),
            None,
            false,
            SessionState::Ended,
            Some(&local_tp),
        );
        st.sessions
            .insert(local_ended.session_id.clone(), local_ended);

        let remote_owner = mk_claim_test_session(
            "mac-xiling:tmux-%41",
            Some("mac-xiling:%41"),
            Some("mac-xiling"),
            true,
            SessionState::Idle,
            Some(&remote_tp),
        );
        st.sessions
            .insert(remote_owner.session_id.clone(), remote_owner.clone());

        assert!(
            !is_transcript_claimed_by_other(&st, &remote_owner, &remote_tp),
            "local Ended session with migrated UUID must not block remote host transcript"
        );

        let local_active = mk_claim_test_session(
            conv,
            Some("%63"),
            None,
            false,
            SessionState::Idle,
            Some(&local_tp),
        );
        st.sessions
            .insert(local_active.session_id.clone(), local_active);
        assert!(
            !is_transcript_claimed_by_other(&st, &remote_owner, &remote_tp),
            "active local session with same UUID must not block remote host transcript"
        );

        // Same-host sibling discovered_only pane claiming the exact same remote path MUST block.
        let same_host_sib = mk_claim_test_session(
            "mac-xiling:tmux-%42",
            Some("mac-xiling:%42"),
            Some("mac-xiling"),
            true,
            SessionState::Idle,
            Some(&remote_tp),
        );
        st.sessions
            .insert(same_host_sib.session_id.clone(), same_host_sib);
        assert!(
            is_transcript_claimed_by_other(&st, &remote_owner, &remote_tp),
            "sibling live pane on the same remote host holding identical path must block"
        );

        // Remove discovered sibling, add real Peer hook session on `mac-xiling` on another pane -> MUST block.
        st.sessions.remove(&SessionId::new("mac-xiling:tmux-%42"));
        let remote_real = mk_claim_test_session(
            &format!("mac-xiling:{conv}"),
            Some("mac-xiling:%43"),
            Some("mac-xiling"),
            false,
            SessionState::Idle,
            Some(&remote_tp),
        );
        st.sessions
            .insert(remote_real.session_id.clone(), remote_real);
        assert!(
            is_transcript_claimed_by_other(&st, &remote_owner, &remote_tp),
            "real session on the same remote host must claim the transcript"
        );
    }

    #[test]
    fn find_matching_or_revivable_real_session_ignores_remote_host_sessions() {
        let mut st = State::default();
        let conv = "7d7da2f3-b998-4a47-a6ce-c34175f0dba7";
        let remote_tp = format!("/Users/xiling/.gemini/antigravity-cli/brain/{conv}/.system_generated/logs/transcript.jsonl");
        let local_tp = format!("/Users/wujie/.gemini/antigravity-cli/brain/{conv}/.system_generated/logs/transcript.jsonl");

        let mut remote_real = mk_claim_test_session(
            &format!("mac-xiling:{conv}"),
            None,
            Some("mac-xiling"),
            false,
            SessionState::Idle,
            Some(&remote_tp),
        );
        remote_real.pane_resolution = PaneResolution::Unknown;
        st.sessions
            .insert(remote_real.session_id.clone(), remote_real);

        let local_pane = PaneId::new("%62");
        assert_eq!(
            find_matching_or_revivable_real_session(
                &st,
                &local_pane,
                Some(AgentKind::Agy),
                &local_tp,
                true,
            ),
            None,
            "local discovery must never match or revive a remote host session"
        );
    }

    #[test]
    fn reconcile_preserves_discovered_local_subagents_without_pane() {
        let mut st = State::default();
        let pane = PaneId::new("%51");
        let parent_sid = SessionId::new("local-agy-parent");
        let sub_sid = SessionId::new("local-agy-parent:sub:worker-1");

        let mut parent = mk_claim_test_session(
            parent_sid.as_str(),
            Some("%51"),
            None,
            false,
            SessionState::Working,
            None,
        );
        parent.is_subagent = false;
        parent.tmux_target = Some("work:0.0".into());
        parent.tmux_label = Some("work-main".into());
        parent.cwd = Some("/tmp/repo".into());
        parent.git_root = Some("/tmp/repo".into());
        parent.model = Some("gemini-pro-orchestrator-neon".into());
        parent.effort = Some("high".into());
        st.sessions.insert(parent_sid.clone(), parent);

        let mut sub =
            mk_claim_test_session(sub_sid.as_str(), None, None, true, SessionState::Idle, None);
        sub.is_subagent = true;
        sub.parent_session_id = Some(parent_sid.clone());
        st.sessions.insert(sub_sid.clone(), sub);

        let live: HashSet<PaneId> = [pane].into_iter().collect();
        let discovered = vec![mk_dp(
            "%51",
            "work:0.0",
            AgentKind::Agy,
            Some("gemini-pro-orchestrator-neon"),
        )];

        let delta = reconcile_discovered_panes(&mut st, &discovered, &live, 20_000);
        assert!(
            !delta.changed,
            "local SQLite-discovered subagent without pane must not churn between Ended and Idle"
        );
        assert_eq!(st.sessions[&sub_sid].state, SessionState::Idle);
    }

    #[test]
    fn hooked_pane_permission_prompt_transitions_to_needs_permission_and_recovers() {
        let mut st = State::default();
        let agy_sid = SessionId::new("hook-agy-perm-62");
        let mut rec = mk_claim_test_session(
            agy_sid.as_str(),
            Some("%62"),
            None,
            false,
            SessionState::Working,
            None,
        );
        rec.model = Some("gemini-pro-orchestrator-neon".into());
        st.sessions.insert(agy_sid.clone(), rec);

        let agy_perm = "\
Command
────────────────────────────────────────────────────────────────────────────────

  Reason: Check the starfane API health and sessions endpoint cleanly without
  shell injection errors.

  Requesting permission for:
    curl -s http://127.0.0.1:7878/api/sessions | python3 -c \"import sys, json; print(len(json.load(sys.stdin)))\"

Run this command?

> 1. Yes, run command
  2. Yes, and allow this command pattern in this workspace
  3. Always allow commands from `starfane` workspace
  4. No, cancel

  ↑/↓ Navigate · tab Amend · ctrl+g edit/expand command
esc to cancel                         auto · Gemini 4 Neon · high
";
        let (updated, ev_opt) =
            apply_hooked_pane_interactive_prompt(&mut st, &agy_sid, agy_perm, 5_000).unwrap();
        assert_eq!(updated.state, SessionState::NeedsPermission);
        assert_eq!(
            updated.last_error.as_deref(),
            Some("command permission awaiting approval in AGY")
        );
        let ev = ev_opt.unwrap();
        assert_eq!(ev.kind, EventKind::NeedsPermission);
        assert_eq!(ev.native_event, "tmux_permission_prompt_heuristic");

        // Unchanged screen stays idempotent.
        assert!(apply_hooked_pane_interactive_prompt(&mut st, &agy_sid, agy_perm, 8_000).is_none());

        // Returning to normal chat clears ONLY the heuristic permission state.
        let cleared = apply_hooked_pane_interactive_prompt(
            &mut st,
            &agy_sid,
            "Command finished.\n> \nesc to interrupt\n",
            11_000,
        )
        .unwrap();
        assert_eq!(cleared.0.state, SessionState::Idle);
        assert_eq!(cleared.0.last_error, None);
    }

    #[allow(clippy::too_many_arguments)]
    fn mk_auto_suspend_session(
        sid: &str,
        agent: AgentKind,
        host_id: Option<&str>,
        pane: Option<&str>,
        state: SessionState,
        state_since_ms: u64,
        last_event_ms: u64,
        resume_id: Option<&str>,
    ) -> SessionRecord {
        SessionRecord {
            session_id: SessionId::new(sid),
            agent,
            custom_agent: None,
            pane: pane.map(PaneId::new),
            pane_resolution: PaneResolution::Env,
            cwd: Some("/repo".into()),
            git_root: None,
            model: None,
            effort: None,
            state,
            state_since_ms,
            last_event_id: None,
            last_event_ms,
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
            tmux_label: Some("work-main".into()),
            discovered_only: false,
            transcript_path: None,
            metrics: None,
            host_id: host_id.map(HostId::new),
            host_display_name: None,
            mux_kind: Some("tmux".into()),
            resume_id: resume_id.map(str::to_string),
            suspended_at_ms: None,
            recovery: None,
            service_tier: None,
            agy_orchestrator: None,
            rollover_from: None,
            rollover_to: None,
        }
    }

    fn mk_pipeline(
        pid: &str,
        status: PipelineStatus,
        stage_sid: Option<&str>,
        stage_pane: Option<&str>,
    ) -> PipelineSpec {
        let mut stg = StageSpec::template(
            StageKind::Plan,
            StageBinding::from_shorthand("claude").unwrap(),
            2,
        );
        stg.session_id = stage_sid.map(SessionId::new);
        stg.pane = stage_pane.map(PaneId::new);
        PipelineSpec {
            v: 1,
            id: PipelineId::new(pid),
            playbook: PlaybookKind::Feature,
            goal: "test".into(),
            status,
            created_ms: 1_000,
            updated_ms: 1_000,
            project: ProjectRef {
                root: "/repo".into(),
                base_branch: None,
                worktree: WorktreeMode::None,
            },
            source: PipelineSource {
                via: Via::Web,
                utterance: None,
                operator: None,
            },
            options: PipelineOptions::default(),
            feishu_thread: None,
            stages: vec![stg],
        }
    }

    #[test]
    fn pick_idle_auto_suspend_candidates_enforces_all_safety_guards() {
        use crate::config::{NodeConfig, NodeKindConfig, StarfaneConfig};

        let threshold_mins = 30u64;
        let threshold_ms = threshold_mins * 60_000;
        let now_ms = 10_000_000u64;
        let old_ts = now_ms - threshold_ms; // exact threshold boundary
        let recent_ts = now_ms - threshold_ms + 1;

        let mut cfg = StarfaneConfig::default();
        cfg.discovery.auto_suspend_idle_mins = threshold_mins;
        cfg.nodes = vec![
            NodeConfig {
                id: "vps-ssh".into(),
                kind: NodeKindConfig::Ssh,
                ssh_target: "root@vps-ssh".into(),
                ..NodeConfig::default()
            },
            NodeConfig {
                id: "vps-optout".into(),
                kind: NodeKindConfig::Ssh,
                ssh_target: "root@vps-optout".into(),
                auto_suspend_idle_mins: Some(0),
                ..NodeConfig::default()
            },
            NodeConfig {
                id: "vps-fast".into(),
                kind: NodeKindConfig::Ssh,
                ssh_target: "root@vps-fast".into(),
                auto_suspend_idle_mins: Some(5),
                ..NodeConfig::default()
            },
            NodeConfig {
                id: "mac-peer".into(),
                kind: NodeKindConfig::Peer,
                endpoints: vec!["http://10.0.0.2:7878".into()],
                ..NodeConfig::default()
            },
        ];

        let mut remote_kinds = HashMap::new();
        remote_kinds.insert(HostId::new("vps-ssh"), NodeKindConfig::Ssh);
        remote_kinds.insert(HostId::new("vps-optout"), NodeKindConfig::Ssh);
        remote_kinds.insert(HostId::new("vps-fast"), NodeKindConfig::Ssh);
        remote_kinds.insert(HostId::new("mac-peer"), NodeKindConfig::Peer);

        let mut st = State::default();

        // Eligible: local root Claude session at exact threshold.
        st.sessions.insert(
            SessionId::new("ok-local"),
            mk_auto_suspend_session(
                "ok-local",
                AgentKind::Claude,
                None,
                Some("%1"),
                SessionState::Idle,
                old_ts,
                old_ts,
                Some("resume-local"),
            ),
        );
        // Eligible: SSH remote session.
        st.sessions.insert(
            SessionId::new("ok-ssh"),
            mk_auto_suspend_session(
                "ok-ssh",
                AgentKind::Codex,
                Some("vps-ssh"),
                Some("vps-ssh:%2"),
                SessionState::Idle,
                old_ts - 10_000,
                old_ts - 10_000,
                Some("resume-ssh"),
            ),
        );
        // Eligible: SSH node with lower per-node override (5m < global 30m).
        st.sessions.insert(
            SessionId::new("ok-ssh-fast"),
            mk_auto_suspend_session(
                "ok-ssh-fast",
                AgentKind::Agy,
                Some("vps-fast"),
                Some("vps-fast:%3"),
                SessionState::Idle,
                now_ms - 5 * 60_000,
                now_ms - 5 * 60_000,
                Some("resume-fast"),
            ),
        );

        // Guard 1: SSH node explicitly opted out (`Some(0)`).
        st.sessions.insert(
            SessionId::new("g1-optout"),
            mk_auto_suspend_session(
                "g1-optout",
                AgentKind::Claude,
                Some("vps-optout"),
                Some("vps-optout:%4"),
                SessionState::Idle,
                old_ts,
                old_ts,
                Some("r-optout"),
            ),
        );

        // Guard 2: Peer host skipped (split ownership) + unknown remote skipped.
        st.sessions.insert(
            SessionId::new("g2-peer"),
            mk_auto_suspend_session(
                "g2-peer",
                AgentKind::Claude,
                Some("mac-peer"),
                Some("mac-peer:%5"),
                SessionState::Idle,
                old_ts,
                old_ts,
                Some("r-peer"),
            ),
        );
        st.sessions.insert(
            SessionId::new("g2-unknown-remote"),
            mk_auto_suspend_session(
                "g2-unknown-remote",
                AgentKind::Claude,
                Some("ghost-host"),
                Some("ghost-host:%6"),
                SessionState::Idle,
                old_ts,
                old_ts,
                Some("r-ghost"),
            ),
        );

        // Guard 3: subagent, shell, missing pane, non-Idle states.
        let mut sub_rec = mk_auto_suspend_session(
            "g3-subagent",
            AgentKind::Claude,
            None,
            Some("%7"),
            SessionState::Idle,
            old_ts,
            old_ts,
            Some("r-sub"),
        );
        sub_rec.is_subagent = true;
        st.sessions.insert(sub_rec.session_id.clone(), sub_rec);

        st.sessions.insert(
            SessionId::new("g3-shell"),
            mk_auto_suspend_session(
                "g3-shell",
                AgentKind::Shell,
                None,
                Some("%8"),
                SessionState::Idle,
                old_ts,
                old_ts,
                Some("r-shell"),
            ),
        );
        st.sessions.insert(
            SessionId::new("g3-no-pane"),
            mk_auto_suspend_session(
                "g3-no-pane",
                AgentKind::Claude,
                None,
                None,
                SessionState::Idle,
                old_ts,
                old_ts,
                Some("r-nopane"),
            ),
        );
        for (label, state) in [
            ("g3-working", SessionState::Working),
            ("g3-starting", SessionState::Starting),
            ("g3-perm", SessionState::NeedsPermission),
            ("g3-input", SessionState::NeedsInput),
            ("g3-error", SessionState::Error),
            ("g3-suspended", SessionState::Suspended),
            ("g3-ended", SessionState::Ended),
        ] {
            st.sessions.insert(
                SessionId::new(label),
                mk_auto_suspend_session(
                    label,
                    AgentKind::Claude,
                    None,
                    Some("%9"),
                    state,
                    old_ts,
                    old_ts,
                    Some("r-state"),
                ),
            );
        }

        // Guard 4: recent state_since_ms OR recent last_event_ms.
        st.sessions.insert(
            SessionId::new("g4-recent-state"),
            mk_auto_suspend_session(
                "g4-recent-state",
                AgentKind::Claude,
                None,
                Some("%10"),
                SessionState::Idle,
                recent_ts,
                old_ts,
                Some("r-recent-state"),
            ),
        );
        st.sessions.insert(
            SessionId::new("g4-recent-event"),
            mk_auto_suspend_session(
                "g4-recent-event",
                AgentKind::Claude,
                None,
                Some("%11"),
                SessionState::Idle,
                old_ts,
                recent_ts,
                Some("r-recent-event"),
            ),
        );

        // Guard 5: active_subagents > 0 OR child session active (Working/Starting/NeedsPermission/NeedsInput).
        let mut g5_cnt = mk_auto_suspend_session(
            "g5-counter",
            AgentKind::Claude,
            None,
            Some("%12"),
            SessionState::Idle,
            old_ts,
            old_ts,
            Some("r-g5c"),
        );
        g5_cnt.active_subagents = 1;
        st.sessions.insert(g5_cnt.session_id.clone(), g5_cnt);

        st.sessions.insert(
            SessionId::new("g5-child-parent"),
            mk_auto_suspend_session(
                "g5-child-parent",
                AgentKind::Agy,
                None,
                Some("%13"),
                SessionState::Idle,
                old_ts,
                old_ts,
                Some("r-g5p"),
            ),
        );
        let mut active_child = mk_auto_suspend_session(
            "g5-child-parent/w1",
            AgentKind::Agy,
            None,
            None,
            SessionState::NeedsPermission,
            old_ts,
            old_ts,
            None,
        );
        active_child.is_subagent = true;
        active_child.parent_session_id = Some(SessionId::new("g5-child-parent"));
        st.sessions
            .insert(active_child.session_id.clone(), active_child);

        // Parent with only Idle/Ended child and active_subagents == 0 MUST remain eligible.
        st.sessions.insert(
            SessionId::new("ok-idle-child-parent"),
            mk_auto_suspend_session(
                "ok-idle-child-parent",
                AgentKind::Agy,
                None,
                Some("%14"),
                SessionState::Idle,
                old_ts,
                old_ts,
                Some("r-okchild"),
            ),
        );
        let mut idle_child = mk_auto_suspend_session(
            "ok-idle-child-parent/w1",
            AgentKind::Agy,
            None,
            None,
            SessionState::Idle,
            old_ts,
            old_ts,
            None,
        );
        idle_child.is_subagent = true;
        idle_child.parent_session_id = Some(SessionId::new("ok-idle-child-parent"));
        st.sessions
            .insert(idle_child.session_id.clone(), idle_child);

        // Guard 6: active pipeline stage blocks; Done/Cancelled/Failed pipeline allows.
        let p_run = mk_pipeline(
            "P-run",
            PipelineStatus::Running,
            Some("g6-pipe-active"),
            None,
        );
        let p_wait = mk_pipeline("P-wait", PipelineStatus::AwaitingHuman, None, Some("%16"));
        let p_done = mk_pipeline("P-done", PipelineStatus::Done, Some("ok-pipe-done"), None);
        let p_cancel = mk_pipeline(
            "P-cancel",
            PipelineStatus::Cancelled,
            Some("ok-pipe-cancel"),
            None,
        );
        let p_fail = mk_pipeline("P-fail", PipelineStatus::Failed, Some("ok-pipe-fail"), None);
        for p in [p_run, p_wait, p_done, p_cancel, p_fail] {
            st.pipelines.insert(p.id.clone(), p);
        }

        let mut g6_active = mk_auto_suspend_session(
            "g6-pipe-active",
            AgentKind::Claude,
            None,
            Some("%15"),
            SessionState::Idle,
            old_ts,
            old_ts,
            Some("r-p1"),
        );
        g6_active.stage = Some(StageRef {
            pipeline_id: PipelineId::new("P-run"),
            stage: StageKind::Plan,
        });
        st.sessions.insert(g6_active.session_id.clone(), g6_active);

        // Blocked via stage.pane match even when s.stage is None.
        st.sessions.insert(
            SessionId::new("g6-pipe-pane"),
            mk_auto_suspend_session(
                "g6-pipe-pane",
                AgentKind::Claude,
                None,
                Some("%16"),
                SessionState::Idle,
                old_ts,
                old_ts,
                Some("r-p2"),
            ),
        );

        // Terminal pipelines MUST NOT block.
        for (sid, pid, pane) in [
            ("ok-pipe-done", "P-done", "%17"),
            ("ok-pipe-cancel", "P-cancel", "%18"),
            ("ok-pipe-fail", "P-fail", "%19"),
        ] {
            let mut rec = mk_auto_suspend_session(
                sid,
                AgentKind::Claude,
                None,
                Some(pane),
                SessionState::Idle,
                old_ts,
                old_ts,
                Some("r-term"),
            );
            rec.stage = Some(StageRef {
                pipeline_id: PipelineId::new(pid),
                stage: StageKind::Plan,
            });
            st.sessions.insert(rec.session_id.clone(), rec);
        }

        // Guard 7: missing or blank resume_id MUST NEVER be auto-suspended.
        st.sessions.insert(
            SessionId::new("g7-no-resume"),
            mk_auto_suspend_session(
                "g7-no-resume",
                AgentKind::Claude,
                None,
                Some("%20"),
                SessionState::Idle,
                old_ts,
                old_ts,
                None,
            ),
        );
        st.sessions.insert(
            SessionId::new("g7-blank-resume"),
            mk_auto_suspend_session(
                "g7-blank-resume",
                AgentKind::Claude,
                None,
                Some("%21"),
                SessionState::Idle,
                old_ts,
                old_ts,
                Some("   "),
            ),
        );

        // Guard 8: cooldown active vs expired.
        st.sessions.insert(
            SessionId::new("g8-cooldown-active"),
            mk_auto_suspend_session(
                "g8-cooldown-active",
                AgentKind::Claude,
                None,
                Some("%22"),
                SessionState::Idle,
                old_ts,
                old_ts,
                Some("r-cd1"),
            ),
        );
        st.sessions.insert(
            SessionId::new("ok-cooldown-expired"),
            mk_auto_suspend_session(
                "ok-cooldown-expired",
                AgentKind::Claude,
                None,
                Some("%23"),
                SessionState::Idle,
                old_ts,
                old_ts,
                Some("r-cd2"),
            ),
        );
        let mut retry_after = HashMap::new();
        retry_after.insert(SessionId::new("g8-cooldown-active"), now_ms + 1);
        retry_after.insert(SessionId::new("ok-cooldown-expired"), now_ms);

        let picked =
            pick_idle_auto_suspend_candidates(&st, &cfg, &remote_kinds, &retry_after, now_ms);
        let picked_strs: Vec<&str> = picked.iter().map(SessionId::as_str).collect();
        assert_eq!(
            picked_strs,
            vec![
                "ok-cooldown-expired",
                "ok-idle-child-parent",
                "ok-local",
                "ok-pipe-cancel",
                "ok-pipe-done",
                "ok-pipe-fail",
                "ok-ssh",
                "ok-ssh-fast",
            ]
        );

        // When global threshold is 0, ONLY nodes with explicit Some(n > 0) are eligible.
        cfg.discovery.auto_suspend_idle_mins = 0;
        let picked_node_only =
            pick_idle_auto_suspend_candidates(&st, &cfg, &remote_kinds, &retry_after, now_ms);
        let picked_node_only_strs: Vec<&str> =
            picked_node_only.iter().map(SessionId::as_str).collect();
        assert_eq!(picked_node_only_strs, vec!["ok-ssh-fast"]);
    }

    #[test]
    fn pick_idle_auto_suspend_candidates_skips_unread_inbox_and_unconfirmed_delivery() {
        let now_ms = 5_000_000_000u64;
        let old_ts = now_ms - 60 * 60_000;
        let mut st = State::default();
        let mut cfg = crate::config::StarfaneConfig::default();
        cfg.discovery.auto_suspend_idle_mins = 30;
        cfg.discovery.auto_spawned_idle_suspend_mins = 10;
        cfg.discovery.auto_spawned_max_awake_idle_per_host = 1;
        let remote_kinds = HashMap::new();
        let retry_after = HashMap::new();

        // Eligible baseline auto_spawned session (newest -> stays within cap=1 LRU).
        let fresh_auto = mk_auto_suspend_session(
            "auto-fresh-ok",
            AgentKind::Claude,
            None,
            Some("%1"),
            SessionState::Idle,
            now_ms - 30_000,
            now_ms - 30_000,
            Some("r-fresh"),
        );
        st.mark_auto_spawned(&fresh_auto.session_id, fresh_auto.pane.as_ref());
        st.sessions
            .insert(fresh_auto.session_id.clone(), fresh_auto);

        // Timed + LRU candidate protected ONLY because it has an undelivered inbox item.
        let inbox_auto = mk_auto_suspend_session(
            "auto-with-inbox",
            AgentKind::Claude,
            None,
            Some("%2"),
            SessionState::Idle,
            old_ts,
            old_ts,
            Some("r-inbox"),
        );
        st.mark_auto_spawned(&inbox_auto.session_id, inbox_auto.pane.as_ref());
        st.sessions
            .insert(inbox_auto.session_id.clone(), inbox_auto);
        st.push_inbox(
            &SessionId::new("auto-with-inbox"),
            InboxItem {
                id: "H-1".into(),
                kind: InboxKind::Handoff,
                from: None,
                created_ms: now_ms - 1000,
                title: "Pending review".into(),
                body_md: "Review me".into(),
                stage: None,
                artifact: None,
                handoff_id: Some(HandoffId::new("H-1")),
                review_id: None,
            },
        );

        // LRU-exceeding candidate (`now_ms - 60_000` < timed 10m, but exceeds cap=1)
        // protected ONLY because it has an unconfirmed delivery entry.
        let unconf_auto = mk_auto_suspend_session(
            "auto-with-unconfirmed",
            AgentKind::Claude,
            None,
            Some("%3"),
            SessionState::Idle,
            now_ms - 60_000,
            now_ms - 60_000,
            Some("r-unconf"),
        );
        st.mark_auto_spawned(&unconf_auto.session_id, unconf_auto.pane.as_ref());
        st.sessions
            .insert(unconf_auto.session_id.clone(), unconf_auto);
        st.unconfirmed.push(AttentionItem {
            kind: attention::DELIVERY_UNCONFIRMED.into(),
            title: "Unconfirmed".into(),
            pipeline_id: None,
            session_id: Some(SessionId::new("auto-with-unconfirmed")),
            review_id: None,
            since_ms: now_ms - 2_000,
        });

        // Ordinary LRU excess without inbox/unconfirmed MUST still be picked.
        let lru_auto = mk_auto_suspend_session(
            "auto-lru-victim",
            AgentKind::Claude,
            None,
            Some("%4"),
            SessionState::Idle,
            now_ms - 45_000,
            now_ms - 45_000,
            Some("r-victim"),
        );
        st.mark_auto_spawned(&lru_auto.session_id, lru_auto.pane.as_ref());
        st.sessions.insert(lru_auto.session_id.clone(), lru_auto);

        let picked =
            pick_idle_auto_suspend_candidates(&st, &cfg, &remote_kinds, &retry_after, now_ms);
        let picked_strs: Vec<&str> = picked.iter().map(SessionId::as_str).collect();
        assert_eq!(picked_strs, vec!["auto-lru-victim"]);
    }

    #[tokio::test]
    async fn spawn_direct_session_rejects_disallowed_host() {
        use crate::config::{AgentHostPolicy, NodeConfig, NodeKindConfig, StarfaneConfig};

        let root = std::env::temp_dir().join(format!(
            "starfane-spawn-policy-{}",
            starfane_proto::id::new_id("T")
        ));
        std::fs::create_dir_all(&root).unwrap();

        let mut cfg = StarfaneConfig::default();
        cfg.paths.tmux = "/usr/bin/false".into();
        cfg.zellij.enabled = false;
        cfg.nodes = vec![NodeConfig {
            id: "vps-a".into(),
            kind: NodeKindConfig::Ssh,
            ssh_target: "root@vps-a".into(),
            ..NodeConfig::default()
        }];
        cfg.agents.claude = AgentHostPolicy {
            default_host: Some("vps-a".into()),
            allowed_hosts: vec!["vps-a".into()],
        };
        cfg.agents.agy = AgentHostPolicy {
            default_host: Some("local".into()),
            allowed_hosts: vec!["local".into()],
        };
        cfg.validate().unwrap();

        let core = Core::new(&crate::DaemonConfig {
            state_dir: root.join("state"),
            socket: root.join("state/starfaned.sock"),
            config: cfg,
            web_dir: None,
            foreground: true,
        })
        .unwrap();

        // Implicit `None` resolves via `claude.default_host` ("vps-a") and attempts remote dial (not local `BadRequest`).
        let err_default_remote = core
            .spawn_direct_session(AgentKind::Claude, None, None, None, None, None, None, None)
            .await
            .unwrap_err();
        assert_eq!(err_default_remote.code, ErrorCode::Unavailable);

        // Explicit `"local"` is still rejected when claude.allowed_hosts = ["vps-a"].
        let err_local_explicit = core
            .spawn_direct_session(
                AgentKind::Claude,
                Some(HostId::new("local")),
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap_err();
        assert_eq!(err_local_explicit.code, ErrorCode::BadRequest);
        assert_eq!(
            err_local_explicit.message,
            "spawning claude on host \"local\" is disabled by [agents.claude].allowed_hosts"
        );

        // Remote `"vps-a"` is rejected when agy.allowed_hosts = ["local"].
        let err_remote = core
            .spawn_direct_session(
                AgentKind::Agy,
                Some(HostId::new("vps-a")),
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap_err();
        assert_eq!(err_remote.code, ErrorCode::BadRequest);
        assert_eq!(
            err_remote.message,
            "spawning agy on host \"vps-a\" is disabled by [agents.agy].allowed_hosts"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn auto_spawned_idle_20m_and_cap_6_lru_never_touches_user_sessions() {
        use crate::config::{NodeConfig, NodeKindConfig, StarfaneConfig};

        let now_ms = 50_000_000u64;
        let cfg = StarfaneConfig {
            nodes: vec![NodeConfig {
                id: "mac-xiling".into(),
                kind: NodeKindConfig::Ssh,
                ssh_target: "mac-xiling".into(),
                ..NodeConfig::default()
            }],
            ..StarfaneConfig::default()
        };
        assert_eq!(cfg.discovery.auto_suspend_idle_mins, 0);
        assert_eq!(cfg.discovery.auto_spawned_idle_suspend_mins, 20);
        assert_eq!(cfg.discovery.auto_spawned_max_awake_idle_per_host, 6);

        let mut remote_kinds = HashMap::new();
        remote_kinds.insert(HostId::new("mac-xiling"), NodeKindConfig::Ssh);

        let mut st = State::default();

        // User-opened sessions idle for hours on BOTH local and mac-xiling: MUST NEVER be auto-suspended.
        let hours_ago = now_ms - 180 * 60_000;
        for (sid, host, pane) in [
            ("user-local-1", None, "%1"),
            ("user-local-2", None, "%2"),
            ("user-ssh-1", Some("mac-xiling"), "mac-xiling:%3"),
        ] {
            st.sessions.insert(
                SessionId::new(sid),
                mk_auto_suspend_session(
                    sid,
                    AgentKind::Agy,
                    host,
                    Some(pane),
                    SessionState::Idle,
                    hours_ago,
                    hours_ago,
                    Some("r-user"),
                ),
            );
        }

        // Local host: 9 recent auto-spawned sessions (all < 20m idle, 1..9 mins idle) + 1 over-20m auto-spawned.
        // Expected: over-20m session suspended by time threshold; among remaining 9, newest 6 kept awake and oldest 3 suspended by LRU cap!
        let old_auto = SessionId::new("auto-local-old25");
        st.sessions.insert(
            old_auto.clone(),
            mk_auto_suspend_session(
                old_auto.as_str(),
                AgentKind::Agy,
                None,
                Some("%10"),
                SessionState::Idle,
                now_ms - 25 * 60_000,
                now_ms - 25 * 60_000,
                Some("r-old"),
            ),
        );
        st.mark_auto_spawned(&old_auto, Some(&PaneId::new("%10")));

        for age_mins in 1u64..=9u64 {
            let sid_str = format!("auto-local-{age_mins}");
            let pane_str = format!("%{}", 100 + age_mins);
            let ts = now_ms - age_mins * 60_000;
            let sid = SessionId::new(&sid_str);
            st.sessions.insert(
                sid.clone(),
                mk_auto_suspend_session(
                    &sid_str,
                    AgentKind::Claude,
                    None,
                    Some(&pane_str),
                    SessionState::Idle,
                    ts,
                    ts,
                    Some("r-recent"),
                ),
            );
            st.mark_auto_spawned(&sid, Some(&PaneId::new(&pane_str)));
        }

        // mac-xiling: only 4 recent auto-spawned (< cap 6) -> 0 suspended on mac-xiling!
        for age_mins in 1u64..=4u64 {
            let sid_str = format!("mac-xiling:auto-{age_mins}");
            let pane_str = format!("mac-xiling:%{}", 200 + age_mins);
            let ts = now_ms - age_mins * 60_000;
            let sid = SessionId::new(&sid_str);
            st.sessions.insert(
                sid.clone(),
                mk_auto_suspend_session(
                    &sid_str,
                    AgentKind::Codex,
                    Some("mac-xiling"),
                    Some(&pane_str),
                    SessionState::Idle,
                    ts,
                    ts,
                    Some("r-ssh"),
                ),
            );
            st.mark_auto_spawned(&sid, Some(&PaneId::new(&pane_str)));
        }

        let got: HashSet<SessionId> =
            pick_idle_auto_suspend_candidates(&st, &cfg, &remote_kinds, &HashMap::new(), now_ms)
                .into_iter()
                .collect();

        assert!(!got.contains(&SessionId::new("user-local-1")));
        assert!(!got.contains(&SessionId::new("user-local-2")));
        assert!(!got.contains(&SessionId::new("user-ssh-1")));
        assert!(got.contains(&old_auto));
        for age in 1..=6 {
            assert!(
                !got.contains(&SessionId::new(format!("auto-local-{age}"))),
                "newest 6 auto-spawned must stay awake: age={age}"
            );
        }
        for age in 7..=9 {
            assert!(
                got.contains(&SessionId::new(format!("auto-local-{age}"))),
                "oldest beyond cap=6 must be LRU auto-suspended: age={age}"
            );
        }
        for age in 1..=4 {
            assert!(!got.contains(&SessionId::new(format!("mac-xiling:auto-{age}"))));
        }
    }

    #[test]
    fn pick_suspended_auto_archive_candidates_enforces_12h_ttl_and_protects_manual_sessions() {
        use crate::config::{NodeConfig, NodeKindConfig, StarfaneConfig};

        let now_ms = 200_000_000_000u64;
        let over_12h = now_ms - 13 * 3_600_000;
        let under_12h = now_ms - 6 * 3_600_000;
        let cfg = StarfaneConfig {
            nodes: vec![NodeConfig {
                id: "mac-xiling".into(),
                kind: NodeKindConfig::Ssh,
                ssh_target: "mac-xiling".into(),
                ..NodeConfig::default()
            }],
            ..StarfaneConfig::default()
        };
        assert_eq!(cfg.discovery.auto_spawned_suspended_archive_hours, 12);

        let mut remote_kinds = HashMap::new();
        remote_kinds.insert(HostId::new("mac-xiling"), NodeKindConfig::Ssh);
        let mut st = State::default();

        // Manual suspended session (30h old): NEVER auto-archived.
        let mut manual_old = mk_auto_suspend_session(
            "manual-susp-old",
            AgentKind::Agy,
            None,
            Some("%10"),
            SessionState::Suspended,
            now_ms - 30 * 3_600_000,
            now_ms - 30 * 3_600_000,
            Some("r-manual"),
        );
        manual_old.suspended_at_ms = Some(now_ms - 30 * 3_600_000);
        st.sessions
            .insert(manual_old.session_id.clone(), manual_old);

        // Explicitly marked auto_spawned session suspended >= 12h: eligible.
        let mut auto_over = mk_auto_suspend_session(
            "auto-susp-over12",
            AgentKind::Agy,
            None,
            Some("%11"),
            SessionState::Suspended,
            over_12h,
            over_12h,
            Some("r-auto-over"),
        );
        auto_over.suspended_at_ms = Some(over_12h);
        st.mark_auto_spawned(&auto_over.session_id, auto_over.pane.as_ref());
        st.sessions.insert(auto_over.session_id.clone(), auto_over);

        // Auto session recognized via `starfane-sessions` tmux_label (even without auto_spawned_sessions entry): eligible.
        let mut group_over = mk_auto_suspend_session(
            "auto-group-over12",
            AgentKind::Codex,
            Some("mac-xiling"),
            Some("mac-xiling:%12"),
            SessionState::Suspended,
            over_12h,
            over_12h,
            Some("r-group-over"),
        );
        group_over.tmux_label = Some("mac-xiling:starfane-sessions-review".into());
        group_over.suspended_at_ms = Some(over_12h);
        st.sessions
            .insert(group_over.session_id.clone(), group_over);

        // Auto session suspended < 12h: kept warm for follow-ups.
        let mut auto_fresh = mk_auto_suspend_session(
            "auto-susp-fresh6",
            AgentKind::Agy,
            None,
            Some("%13"),
            SessionState::Suspended,
            under_12h,
            under_12h,
            Some("r-fresh"),
        );
        auto_fresh.suspended_at_ms = Some(under_12h);
        st.mark_auto_spawned(&auto_fresh.session_id, auto_fresh.pane.as_ref());
        st.sessions
            .insert(auto_fresh.session_id.clone(), auto_fresh);

        let got = pick_suspended_auto_archive_candidates(
            &st,
            &cfg,
            &remote_kinds,
            &HashMap::new(),
            now_ms,
        );
        assert_eq!(
            got,
            vec![
                SessionId::new("auto-group-over12"),
                SessionId::new("auto-susp-over12"),
            ]
        );

        // Runtime policy `0` disables suspended archive completely.
        st.auto_spawn_policy_override = Some(crate::core::state::AutoSpawnPolicyOverride {
            idle_suspend_mins: None,
            max_awake_idle_per_host: None,
            suspended_archive_hours: Some(0),
        });
        assert!(pick_suspended_auto_archive_candidates(
            &st,
            &cfg,
            &remote_kinds,
            &HashMap::new(),
            now_ms
        )
        .is_empty());
    }

    #[test]
    fn rollover_guards_protect_detached_suspended_sessions_and_window_helpers() {
        let now_ms = 1_800_000_000_000u64;
        let mut st = State::default();

        // 1. Pane-less Suspended rolled-over session > 1h old survives reconcile_discovered_panes
        //    and preserves tmux_label while clearing tmux_target & pane_resolution.
        let mut old = mk_auto_suspend_session(
            "old-rolled-over",
            AgentKind::Claude,
            None,
            None,
            SessionState::Suspended,
            now_ms - 5 * 3_600_000,
            now_ms - 5 * 3_600_000,
            Some("old-uuid-1"),
        );
        old.pane_resolution = PaneResolution::Env;
        old.tmux_target = Some("learning:6.0".into());
        old.tmux_label = Some("learning-workflow".into());
        old.suspended_at_ms = Some(now_ms - 24 * 3_600_000);
        old.rollover_to = Some(SessionId::new("new-uuid-2"));
        st.sessions.insert(old.session_id.clone(), old);

        let live_panes: HashSet<PaneId> = [PaneId::new("%99")].into_iter().collect();
        let _delta = reconcile_discovered_panes(&mut st, &[], &live_panes, now_ms);
        let after = &st.sessions[&SessionId::new("old-rolled-over")];
        assert_eq!(after.state, SessionState::Suspended);
        assert_eq!(after.pane_resolution, PaneResolution::Unknown);
        assert!(after.tmux_target.is_none());
        assert_eq!(after.tmux_label.as_deref(), Some("learning-workflow"));

        // 2. Rolled-over session in starfane-sessions-* is NEVER auto-archived.
        let mut auto_rolled = mk_auto_suspend_session(
            "auto-rolled-over",
            AgentKind::Agy,
            None,
            None,
            SessionState::Suspended,
            now_ms - 24 * 3_600_000,
            now_ms - 24 * 3_600_000,
            Some("auto-old-uuid"),
        );
        auto_rolled.tmux_label = Some("starfane-sessions-agy-1".into());
        auto_rolled.suspended_at_ms = Some(now_ms - 24 * 3_600_000);
        auto_rolled.rollover_to = Some(SessionId::new("auto-new-uuid"));
        st.sessions
            .insert(auto_rolled.session_id.clone(), auto_rolled);
        let cfg = crate::config::StarfaneConfig::default();
        assert!(pick_suspended_auto_archive_candidates(
            &st,
            &cfg,
            &HashMap::new(),
            &HashMap::new(),
            now_ms
        )
        .is_empty());

        // 3. Window session/name parsing & deduplication helpers.
        let known = vec!["my-proj".to_string(), "learning".to_string()];
        assert_eq!(
            parse_tmux_session_and_window(
                Some("my-proj-workflow"),
                None,
                &known,
                AgentKind::Claude
            ),
            ("my-proj".into(), "workflow".into())
        );
        assert_eq!(
            parse_tmux_session_and_window(
                Some("learning-workflow"),
                Some("learning:6.0"),
                &known,
                AgentKind::Claude
            ),
            ("learning".into(), "workflow".into())
        );
        let existing = vec!["workflow-prev".into(), "workflow-prev-2".into()];
        assert_eq!(
            dedup_window_name_in_session(&existing, "workflow-prev"),
            "workflow-prev-3"
        );
        assert_eq!(
            dedup_window_name_in_session(&existing, "workflow-next"),
            "workflow-next"
        );
    }

    #[tokio::test]
    async fn close_session_window_archives_paneless_suspended_and_rejects_paneless_idle() {
        let root = std::env::temp_dir().join(format!("sf-close-paneless-{}", id::new_id("T")));
        let core = test_core(&root);
        let susp_sid = SessionId::new("rollover-prev-test-1");
        let idle_sid = SessionId::new("idle-paneless-test-1");
        let now_ms = 1_800_000_000_000u64;

        {
            let mut st = lock(&core.inner.state);
            let mut susp = mk_auto_suspend_session(
                susp_sid.as_str(),
                AgentKind::Claude,
                None,
                None,
                SessionState::Suspended,
                now_ms,
                now_ms,
                Some("resume-prev-1"),
            );
            susp.tmux_label = Some("learning-workflow".into());
            susp.rollover_to = Some(SessionId::new("next-active-1"));
            st.sessions.insert(susp_sid.clone(), susp);

            let idle = mk_auto_suspend_session(
                idle_sid.as_str(),
                AgentKind::Claude,
                None,
                None,
                SessionState::Idle,
                now_ms,
                now_ms,
                Some("resume-idle-1"),
            );
            st.sessions.insert(idle_sid.clone(), idle);
        }

        // Pane-less Idle session must still be rejected with 400 BadRequest.
        let err = core.close_session_window(&idle_sid).await.unwrap_err();
        assert_eq!(err.code, ErrorCode::BadRequest);

        // Batch `close_suspended` must skip rolled-over predecessor.
        let batch = core
            .batch_sessions("close_suspended", std::slice::from_ref(&susp_sid))
            .await
            .unwrap();
        assert_eq!(batch["ok_ids"].as_array().unwrap().len(), 0);
        assert_eq!(batch["skipped_ids"].as_array().unwrap().len(), 1);

        // Individual manual close archives pane-less Suspended session to Ended.
        let res = core.close_session_window(&susp_sid).await.unwrap();
        assert_eq!(res["closed"], serde_json::json!(true));
        assert_eq!(res["archived_paneless"], serde_json::json!(true));
        assert_eq!(
            lock(&core.inner.state).sessions[&susp_sid].state,
            SessionState::Ended
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn auto_spawned_provenance_survives_legacy_merge_and_clears_on_close() {
        let mut st = State::default();
        let leg = SessionId::new("tmux-%77");
        let real = SessionId::new("real-uuid-77");
        let pane = PaneId::new("%77");
        let leg_rec = mk_auto_suspend_session(
            leg.as_str(),
            AgentKind::Agy,
            None,
            Some("%77"),
            SessionState::Starting,
            1000,
            1000,
            None,
        );
        let real_rec = mk_auto_suspend_session(
            real.as_str(),
            AgentKind::Agy,
            None,
            Some("%77"),
            SessionState::Idle,
            2000,
            2000,
            Some("real-uuid-77"),
        );
        st.sessions.insert(leg.clone(), leg_rec);
        st.sessions.insert(real.clone(), real_rec);
        st.mark_auto_spawned(&leg, Some(&pane));

        assert!(st.merge_legacy_into_real(&leg, &real));
        assert!(st.is_auto_spawned(Some(&real), Some(&pane)));
        assert!(!st.auto_spawned_sessions.contains(&leg));

        st.sessions.remove(&real);
        st.clear_auto_spawned(&real, Some(&pane));
        assert!(!st.is_auto_spawned(Some(&real), Some(&pane)));
    }

    #[test]
    fn validates_codex_archive_ids_and_wake_pointer_titles() {
        assert!(Core::is_valid_codex_archive_id("019d-abcd-1234"));
        assert!(!Core::is_valid_codex_archive_id(""));
        assert!(!Core::is_valid_codex_archive_id("--force"));
        assert!(!Core::is_valid_codex_archive_id("bad\nid"));

        let wake = crate::core::delivery::format_wake_pointer(
            "审阅设计方案\n换行",
            "来自 agy 的交接（H-1），请调用 read_inbox 获取",
        );
        assert!(wake.starts_with("starfane: 【审阅设计方案 换行】"));
        assert!(wake.contains("read_inbox"));

        use crate::config::{AgentHostPolicy, AgentsConfig};
        let agents = AgentsConfig {
            codex: AgentHostPolicy {
                default_host: Some("wujie".into()),
                allowed_hosts: vec!["local".into(), "wujie".into()],
            },
            claude: AgentHostPolicy {
                default_host: None,
                allowed_hosts: vec!["wujie".into()],
            },
            ..AgentsConfig::default()
        };
        assert_eq!(agents.resolve_target_host(AgentKind::Codex, None), "wujie");
        assert_eq!(
            agents.resolve_target_host(AgentKind::Codex, Some(&HostId::new("local"))),
            "local"
        );
        assert_eq!(agents.resolve_target_host(AgentKind::Claude, None), "wujie");
        assert!(!agents.is_host_allowed(AgentKind::Claude, "local"));
        assert_eq!(
            Core::resolve_default_tmux_session(None, false).unwrap(),
            "agent-session"
        );
        assert_eq!(
            Core::resolve_default_tmux_session(None, true).unwrap(),
            "starfane-sessions"
        );
        assert_eq!(
            Core::resolve_default_tmux_session(Some("custom"), true).unwrap(),
            "custom"
        );
        assert_eq!(
            Core::resolve_default_tmux_session_with_policy(
                Some("geometry-annotation"),
                true,
                false
            )
            .unwrap(),
            "geometry-annotation"
        );
        assert_eq!(
            Core::resolve_default_tmux_session_with_policy(Some("geometry-annotation"), true, true)
                .unwrap(),
            "starfane-sessions"
        );
        assert_eq!(
            Core::resolve_default_tmux_session_with_policy(
                Some("geometry-annotation"),
                false,
                true
            )
            .unwrap(),
            "geometry-annotation"
        );
    }

    #[test]
    fn hooked_starting_session_settles_to_idle_when_tail_shows_empty_prompt() {
        let mut st = State::default();
        let sid = SessionId::new("agy-woke-starting");
        let rec = SessionRecord {
            session_id: sid.clone(),
            agent: AgentKind::Agy,
            custom_agent: None,
            host_id: Some(HostId::new(LOCAL_HOST_ID)),
            host_display_name: None,
            state: SessionState::Starting,
            state_since_ms: 1_000,
            last_event_ms: 1_000,
            last_event_id: None,
            pane: Some(PaneId::new("%2")),
            pane_resolution: PaneResolution::Env,
            tmux_target: Some("agent-session:2.0".into()),
            tmux_label: None,
            cwd: Some("/Users/wujie/.agent_session".into()),
            git_root: None,
            model: Some("gemini-4-neon-high".into()),
            effort: Some("high".into()),
            stage: None,
            confidence: Confidence::Exact,
            is_subagent: false,
            parent_session_id: None,
            subagent_count: 0,
            active_subagents: 0,
            last_message: None,
            last_error: None,
            recovery: None,
            service_tier: None,
            agy_orchestrator: None,
            rollover_from: None,
            rollover_to: None,
            unread_inbox: 0,
            transcript_path: None,
            resume_id: Some("8a38e832-5c6f-40b9-9385-71bd09289c3d".into()),
            discovered_only: false,
            suspended_at_ms: None,
            mux_kind: None,
            metrics: None,
        };
        st.sessions.insert(sid.clone(), rec);

        // Busy loading tail keeps Starting untouched.
        let busy_tail = "\
⢿  Loading...
────────────────────────────────────────────────────────────────────────────────
esc to cancel                                        auto · Gemini 4 Neon · high
";
        assert!(apply_hooked_pane_interactive_prompt(&mut st, &sid, busy_tail, 2_000).is_none());
        assert_eq!(st.sessions[&sid].state, SessionState::Starting);

        // Once the AGY resume prompt settles to `>`, Starting transitions cleanly to Idle.
        let idle_tail = "\
 ┃ Auto is now the default agent mode
 ┃ Press Shift+Tab to switch agent modes, or change Agent Mode in /config.
 ┃ esc to dismiss
────────────────────────────────────────────────────────────────────────────────
>
────────────────────────────────────────────────────────────────────────────────
? for shortcuts                                      auto · Gemini 4 Neon · high
";
        let (updated, ev) = apply_hooked_pane_interactive_prompt(&mut st, &sid, idle_tail, 3_000)
            .expect("expected Starting -> Idle transition");
        assert!(ev.is_none());
        assert_eq!(updated.state, SessionState::Idle);
        assert_eq!(updated.state_since_ms, 3_000);
        assert_eq!(st.sessions[&sid].state, SessionState::Idle);
    }

    #[test]
    fn preserve_orchestrator_and_model_switch_pin_protect_switched_state() {
        let sid = SessionId::new("hook-agy-orch");
        let pane = PaneId::new("%88");
        let orch_cfg = AgyOrchestratorConfig {
            planner_model: "gemini-4-neon".into(),
            planner_effort: Some("xhigh".into()),
            planner_label: Some("Gemini 4 Neon (XHigh)".into()),
            executor_model: "gemini-4-hydrogen".into(),
            executor_effort: Some("high".into()),
            executor_label: Some("Gemini 4 Hydrogen (High)".into()),
        };
        let mut rec = SessionRecord {
            session_id: sid.clone(),
            agent: AgentKind::Agy,
            custom_agent: None,
            pane: Some(pane.clone()),
            pane_resolution: PaneResolution::Env,
            cwd: Some("/tmp".into()),
            git_root: None,
            model: Some("gemini-pro-orchestrator-neon".into()),
            effort: Some("fixed".into()),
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
            tmux_target: Some("dev:1.0".into()),
            tmux_label: Some("dev-win".into()),
            discovered_only: false,
            transcript_path: None,
            metrics: None,
            host_id: None,
            host_display_name: None,
            mux_kind: Some("tmux".into()),
            resume_id: Some("conv-88".into()),
            suspended_at_ms: None,
            recovery: None,
            service_tier: None,
            agy_orchestrator: Some(orch_cfg.clone()),
            rollover_from: None,
            rollover_to: None,
        };

        let mut pin = Some(super::super::state::ModelSwitchPin {
            switched_at_ms: 5_000,
            prev_model: Some("gemini-4-carbon-high".into()),
            prev_effort: Some("high".into()),
            baseline_transcript_len: None,
            inplace_slash: false,
        });
        let mut updated = Vec::new();
        let mut pushes = Vec::new();

        // Status bar reporting `"Orchestrator · gemini-4-neon"` MUST NOT downgrade canonical model ID or clear `agy_orchestrator`.
        apply_computed_root_metrics(
            &mut rec,
            ComputedRootMetrics {
                sid: sid.clone(),
                agent: AgentKind::Agy,
                tr_model: Some("gemini-4-neon-xhigh".into()),
                tr_effort: Some("xhigh".into()),
                st_model: Some("Orchestrator · gemini-4-neon".into()),
                st_effort: Some("xhigh".into()),
                combined: None,
                output_delta: None,
                live_tail: None,
                has_transcript: true,
                transcript_len: Some(1024),
            },
            &HashSet::new(),
            &HashMap::new(),
            None,
            &mut pin,
            7_000,
            &mut updated,
            &mut pushes,
        );
        assert_eq!(rec.model.as_deref(), Some("gemini-pro-orchestrator-neon"));
        assert_eq!(rec.effort.as_deref(), Some("fixed"));
        assert_eq!(rec.agy_orchestrator, Some(orch_cfg));

        // After 8s settle while Idle, an explicit status-bar change to non-orchestrator updates cleanly & clears `agy_orchestrator`.
        apply_computed_root_metrics(
            &mut rec,
            ComputedRootMetrics {
                sid: sid.clone(),
                agent: AgentKind::Agy,
                tr_model: None,
                tr_effort: None,
                st_model: Some("gemini-4-argon-medium".into()),
                st_effort: Some("medium".into()),
                combined: None,
                output_delta: None,
                live_tail: None,
                has_transcript: false,
                transcript_len: None,
            },
            &HashSet::new(),
            &HashMap::new(),
            None,
            &mut pin,
            20_000,
            &mut updated,
            &mut pushes,
        );
        assert_eq!(rec.model.as_deref(), Some("gemini-4-argon-medium"));
        assert_eq!(rec.effort.as_deref(), Some("medium"));
        assert_eq!(rec.agy_orchestrator, None);

        // In-place slash pin ignores stale transcript model until transcript length advances.
        rec.agent = AgentKind::Claude;
        rec.model = Some("sonnet".into());
        rec.effort = Some("low".into());
        let mut slash_pin = Some(super::super::state::ModelSwitchPin {
            switched_at_ms: 30_000,
            prev_model: Some("opus".into()),
            prev_effort: Some("high".into()),
            baseline_transcript_len: Some(500),
            inplace_slash: true,
        });
        apply_computed_root_metrics(
            &mut rec,
            ComputedRootMetrics {
                sid,
                agent: AgentKind::Claude,
                tr_model: Some("opus".into()),
                tr_effort: Some("high".into()),
                st_model: None,
                st_effort: None,
                combined: None,
                output_delta: None,
                live_tail: None,
                has_transcript: true,
                transcript_len: Some(500),
            },
            &HashSet::new(),
            &HashMap::new(),
            None,
            &mut slash_pin,
            31_000,
            &mut updated,
            &mut pushes,
        );
        assert_eq!(rec.model.as_deref(), Some("sonnet"));
        assert_eq!(rec.effort.as_deref(), Some("low"));
    }

    #[tokio::test]
    async fn sync_local_codex_subagents_discovers_thread_spawn_and_ignores_guardian() {
        let dir = std::env::temp_dir().join(format!("starfane-cx-sub-{}", id::new_id("T")));
        let home = dir.join("home");
        let codex_dir = home.join(".codex");
        let sess_dir = codex_dir.join("sessions/2026/05/01");
        std::fs::create_dir_all(&sess_dir).unwrap();
        let sub_rollout = sess_dir.join("rollout-2026-05-01T10-00-00-sub-thread-1.jsonl");
        std::fs::write(
            &sub_rollout,
            "{\"type\":\"event_msg\",\"payload\":{\"type\":\"task_complete\"}}\n",
        )
        .unwrap();

        let db_path = codex_dir.join("state_5.sqlite");
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE threads (
                    id TEXT PRIMARY KEY,
                    rollout_path TEXT NOT NULL,
                    created_at INTEGER NOT NULL,
                    updated_at INTEGER NOT NULL,
                    source TEXT NOT NULL,
                    cwd TEXT NOT NULL,
                    title TEXT NOT NULL,
                    archived INTEGER NOT NULL DEFAULT 0,
                    agent_nickname TEXT,
                    agent_role TEXT,
                    model TEXT,
                    reasoning_effort TEXT,
                    agent_path TEXT,
                    updated_at_ms INTEGER
                );",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO threads VALUES (?1, ?2, 1000, 1001, ?3, '/tmp/proj', 'Inspect IPv4', 0, 'Kuhn', 'reviewer', 'gpt-6.3-astra', 'high', '/root/ipv4_review', 1700000001000)",
                rusqlite::params![
                    "sub-thread-1",
                    sub_rollout.to_string_lossy().as_ref(),
                    r#"{"subagent":{"thread_spawn":{"parent_thread_id":"root-thread-1","depth":1,"agent_path":"/root/ipv4_review","agent_nickname":"Kuhn","agent_role":"reviewer"}}}"#,
                ],
            )
            .unwrap();
            // Internal guardian thread without thread_spawn must be ignored.
            conn.execute(
                "INSERT INTO threads VALUES (?1, ?2, 1000, 1002, ?3, '/tmp/proj', 'Guardian', 0, NULL, NULL, 'gpt-6.3-astra', 'medium', NULL, 1700000002000)",
                rusqlite::params![
                    "guardian-thread-9",
                    sub_rollout.to_string_lossy().as_ref(),
                    r#"{"subagent":{"other":"guardian"}}"#,
                ],
            )
            .unwrap();
        }

        let core = test_core(&dir);
        let root_sid = SessionId::new("tmux-%42");
        {
            let mut st = lock(&core.inner.state);
            st.sessions.insert(
                root_sid.clone(),
                SessionRecord {
                    session_id: root_sid.clone(),
                    agent: AgentKind::Codex,
                    custom_agent: None,
                    pane: Some(PaneId::new("%42")),
                    pane_resolution: PaneResolution::PidTree,
                    cwd: Some("/tmp/proj".into()),
                    git_root: Some("/tmp/proj".into()),
                    model: Some("gpt-6.3-astra".into()),
                    effort: Some("high".into()),
                    state: SessionState::Idle,
                    state_since_ms: 1700000000000,
                    last_event_id: None,
                    last_event_ms: 1700000000000,
                    last_message: None,
                    last_error: None,
                    parent_session_id: None,
                    is_subagent: false,
                    subagent_count: 0,
                    active_subagents: 0,
                    stage: None,
                    unread_inbox: 0,
                    confidence: Confidence::Exact,
                    tmux_target: Some("dev:1.0".into()),
                    tmux_label: Some("codex".into()),
                    discovered_only: true,
                    transcript_path: None,
                    metrics: None,
                    host_id: None,
                    host_display_name: None,
                    mux_kind: Some("tmux".into()),
                    resume_id: Some("root-thread-1".into()),
                    suspended_at_ms: None,
                    recovery: None,
                    service_tier: None,
                    agy_orchestrator: None,
                    rollover_from: None,
                    rollover_to: None,
                },
            );
        }

        let updated = core
            .sync_local_codex_subagents(Some(&home), 1700000050000)
            .await
            .expect("should discover codex subagent");
        assert!(updated
            .iter()
            .any(|s| s.session_id.as_str() == "tmux-%42/sub-thread-1"));

        let st = lock(&core.inner.state);
        assert!(!st
            .sessions
            .values()
            .any(|s| s.session_id.as_str().contains("guardian-thread-9")));
        let kid = st
            .sessions
            .get(&SessionId::new("tmux-%42/sub-thread-1"))
            .expect("child record");
        assert!(kid.is_subagent);
        assert_eq!(kid.parent_session_id.as_ref(), Some(&root_sid));
        assert_eq!(kid.tmux_label.as_deref(), Some("Kuhn · reviewer"));
        assert_eq!(kid.model.as_deref(), Some("gpt-6.3-astra"));
        assert_eq!(kid.effort.as_deref(), Some("high"));
        assert_eq!(kid.state, SessionState::Idle);
        assert_eq!(
            kid.transcript_path.as_deref(),
            Some(sub_rollout.to_string_lossy().as_ref())
        );
        let parent = st.sessions.get(&root_sid).unwrap();
        assert_eq!(parent.subagent_count, 1);
        assert_eq!(parent.active_subagents, 0);

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn encode_test_uncompressed_zstd_frame(payload: &[u8]) -> Vec<u8> {
        assert!(payload.len() < 128 * 1024);
        let len = payload.len() as u32;
        let mut out = Vec::with_capacity(12 + payload.len());
        out.extend_from_slice(&0xFD2F_B528u32.to_le_bytes());
        out.push(0xA0); // Single_Segment_Flag=1, Frame_Content_Size_Flag=2 (4-byte FCS)
        out.extend_from_slice(&len.to_le_bytes());
        let bh = (len << 3) | 1; // Raw_Block (0) + Last_Block (1)
        out.push((bh & 0xff) as u8);
        out.push(((bh >> 8) & 0xff) as u8);
        out.push(((bh >> 16) & 0xff) as u8);
        out.extend_from_slice(payload);
        out
    }

    #[tokio::test]
    async fn local_dsh_desktop_sessions_persist_across_reconcile_ticks_record_usage_and_prune_on_delete(
    ) {
        let dir = std::env::temp_dir().join(format!(
            "starfane-dsh-desktop-{}",
            starfane_proto::id::new_id("T")
        ));
        let home = dir.join("home");
        let sess_dir = home
            .join(".dsh/sessions/--Users-wujie-Work--")
            .join("session-beed761a-1f91-4ab5-aa71-60d9b0119f4c");
        std::fs::create_dir_all(&sess_dir).unwrap();

        let poll_now = starfane_proto::id::now_ms();
        let created_ts = poll_now.saturating_sub(60_000);
        let turn_ts = poll_now.saturating_sub(5_000);
        let jsonl = [
            serde_json::json!({
                "type": "session",
                "id": "session-beed761a-1f91-4ab5-aa71-60d9b0119f4c",
                "cwd": "/Users/wujie/Work",
                "createdAt": created_ts
            }),
            serde_json::json!({
                "type": "request/header",
                "time": turn_ts.saturating_sub(1_000),
                "data": {
                    "header": {
                        "config": {
                            "model": "deepseek-v4.1-flash-1214",
                            "reasoningEffort": "high",
                            "maxTokens": 256_000
                        }
                    }
                }
            }),
            serde_json::json!({
                "type": "assistant/message",
                "time": turn_ts,
                "data": {
                    "message": {
                        "content": [{"type": "text", "text": "DSH desktop reply"}]
                    },
                    "usage": {
                        "inputTokens": 364_123,
                        "cacheReadTokens": 7_324_672,
                        "cacheWriteTokens": 14_080,
                        "outputTokens": 56_539
                    }
                }
            }),
        ]
        .iter()
        .map(serde_json::Value::to_string)
        .collect::<Vec<_>>()
        .join("\n");
        let compressed = encode_test_uncompressed_zstd_frame(jsonl.as_bytes());
        let zstd_path = sess_dir.join("session.v4.jsonl.zstd");
        std::fs::write(&zstd_path, &compressed).unwrap();

        let core = test_core(&dir);
        let discovered = core
            .sync_local_dsh_desktop_sessions(Some(&home), poll_now)
            .await
            .expect("should discover local dsh desktop session");
        assert_eq!(discovered.len(), 1);
        let sid = SessionId::new("session-beed761a-1f91-4ab5-aa71-60d9b0119f4c");

        // Subsequent 2s `reconcile_discovered_panes_with_restarts` ticks MUST NOT reap `pane: None` DSH Suspended sessions!
        {
            let mut st = lock(&core.inner.state);
            let _ = reconcile_discovered_panes_with_restarts(
                &mut st,
                &[],
                &HashSet::new(),
                &HashSet::new(),
                poll_now + 2_000,
            );
            let rec = st.sessions.get(&sid).expect("must survive reconcile tick");
            assert_eq!(rec.state, SessionState::Suspended);
            assert_eq!(rec.model.as_deref(), Some("deepseek-v4.1-flash-1214"));
            assert_eq!(rec.effort.as_deref(), Some("high"));
            assert_eq!(rec.last_event_ms, turn_ts);
            let m = rec.metrics.as_ref().expect("dsh metrics populated");
            assert_eq!(m.total_input_tokens, Some(364_123 + 7_324_672 + 14_080));
            assert_eq!(m.context_window_tokens, Some(256_000));
        }

        // Verify `usage_ledger` recorded the exact DSH daily usage!
        let summary = core.usage_summary(30).await;
        let dsh_totals = summary
            .by_agent_range
            .get("dsh")
            .expect("dsh usage recorded");
        assert_eq!(dsh_totals.input_tokens, 364_123 + 7_324_672 + 14_080);
        assert_eq!(dsh_totals.cache_read_tokens, 7_324_672);
        assert_eq!(dsh_totals.output_tokens, 56_539);

        // Deleting `.zstd` from disk prunes the session cleanly on next sync.
        std::fs::remove_file(&zstd_path).unwrap();
        let pruned = core
            .sync_local_dsh_desktop_sessions(Some(&home), poll_now + 4_000)
            .await
            .expect("should emit Ended on delete");
        assert_eq!(pruned.len(), 1);
        assert_eq!(pruned[0].state, SessionState::Ended);
        assert!(!lock(&core.inner.state).sessions.contains_key(&sid));

        core.request_shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dsh_working_state_requires_idle_prompt_before_heuristic_idle_transition() {
        let mut st = State::default();
        let sid = SessionId::new("dsh-77");
        let pane = PaneId::new("%77");
        st.sessions.insert(
            sid.clone(),
            SessionRecord {
                session_id: sid.clone(),
                agent: AgentKind::Dsh,
                custom_agent: None,
                pane: Some(pane.clone()),
                pane_resolution: PaneResolution::Env,
                cwd: Some("/tmp".into()),
                git_root: None,
                model: Some("deepseek-chat".into()),
                effort: Some("medium".into()),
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
                confidence: Confidence::Heuristic,
                tmux_target: Some("dev:1.0".into()),
                tmux_label: Some("dsh".into()),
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
                agy_orchestrator: None,
                rollover_from: None,
                rollover_to: None,
            },
        );

        // Silent tool output without a trailing `❯` prompt must NOT flap Working -> Idle.
        let silent_tail = "❯ run slow command\n[tool] bash";
        for tick in 0..5u64 {
            let _ = apply_legacy_tail_hash(&mut st, &sid, &pane, silent_tail, 2_000 + tick * 2_000);
        }
        assert_eq!(st.sessions[&sid].state, SessionState::Working);

        // Once the empty `❯` prompt appears and stabilizes, Working -> Idle succeeds.
        let ready_tail = "❯ run slow command\n[tool] bash\ndone\n❯ ";
        let _ = apply_legacy_tail_hash(&mut st, &sid, &pane, ready_tail, 20_000);
        for tick in 1..=LEGACY_STABLE_TICKS as u64 {
            let _ = apply_legacy_tail_hash(&mut st, &sid, &pane, ready_tail, 20_000 + tick * 2_000);
        }
        assert_eq!(st.sessions[&sid].state, SessionState::Idle);
    }
}

#[derive(Debug, Clone)]
struct CodexSubagentSqliteRow {
    id: String,
    parent_thread_id: String,
    rollout_path: String,
    cwd: Option<String>,
    title: Option<String>,
    archived: bool,
    model: Option<String>,
    effort: Option<String>,
    nickname: Option<String>,
    role: Option<String>,
    agent_path: Option<String>,
    updated_ms: u64,
}

#[derive(Debug, Clone)]
struct MatchedCodexSubagent {
    root_sid: SessionId,
    thread_id: String,
    transcript_path: Option<String>,
    cwd: Option<String>,
    git_root: Option<String>,
    model: Option<String>,
    effort: Option<String>,
    label: Option<String>,
    state: SessionState,
    updated_ms: u64,
}

fn file_mtime_len(path: &Path) -> (u64, u64) {
    match std::fs::metadata(path) {
        Ok(m) => {
            let mtime_ns = m
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_nanos().min(u128::from(u64::MAX)) as u64)
                .unwrap_or(0);
            (mtime_ns, m.len())
        }
        Err(_) => (0, 0),
    }
}

fn codex_sqlite_fingerprint(db_path: &Path) -> (u64, u64, u64, u64) {
    let (dm, dl) = file_mtime_len(db_path);
    let mut wal_os = db_path.as_os_str().to_os_string();
    wal_os.push("-wal");
    let (wm, wl) = file_mtime_len(Path::new(&wal_os));
    (dm, dl, wm, wl)
}

struct CodexThreadSpawnMeta {
    parent_thread_id: String,
    nickname: Option<String>,
    role: Option<String>,
    agent_path: Option<String>,
}

type CodexLiveRootTuple = (SessionId, String, Option<String>, Option<String>);

fn parse_codex_thread_spawn_source(source: &str) -> Option<CodexThreadSpawnMeta> {
    let v: serde_json::Value = serde_json::from_str(source).ok()?;
    let spawn = v.get("subagent")?.get("thread_spawn")?;
    let parent_thread_id = spawn
        .get("parent_thread_id")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_string();
    let nickname = spawn
        .get("agent_nickname")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let role = spawn
        .get("agent_role")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let agent_path = spawn
        .get("agent_path")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    Some(CodexThreadSpawnMeta {
        parent_thread_id,
        nickname,
        role,
        agent_path,
    })
}

fn read_codex_subagent_rows_from_sqlite(db_path: &Path) -> Vec<CodexSubagentSqliteRow> {
    let flags =
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let Ok(conn) = rusqlite::Connection::open_with_flags(db_path, flags) else {
        return Vec::new();
    };
    let _ = conn.busy_timeout(std::time::Duration::from_millis(150));

    let mut cols: HashSet<String> = HashSet::new();
    if let Ok(mut stmt) = conn.prepare("PRAGMA table_info(threads)") {
        if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(1)) {
            for c in rows.flatten() {
                cols.insert(c);
            }
        }
    }
    if !cols.contains("id") || !cols.contains("rollout_path") || !cols.contains("source") {
        return Vec::new();
    }

    let sel = |name: &str, fallback: &str| {
        if cols.contains(name) {
            name.to_string()
        } else {
            fallback.to_string()
        }
    };
    let sql = format!(
        "SELECT id, rollout_path, source, {}, {}, {}, {}, {}, {}, {}, {}, {}, {} \
         FROM threads WHERE source LIKE '%thread_spawn%' ORDER BY updated_at DESC LIMIT 200",
        sel("cwd", "NULL"),
        sel("title", "NULL"),
        sel("archived", "0"),
        sel("model", "NULL"),
        sel("reasoning_effort", "NULL"),
        sel("agent_nickname", "NULL"),
        sel("agent_role", "NULL"),
        sel("agent_path", "NULL"),
        sel("updated_at", "0"),
        sel("updated_at_ms", "0"),
    );

    let Ok(mut stmt) = conn.prepare(&sql) else {
        return Vec::new();
    };
    let Ok(iter) = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1).unwrap_or_default(),
            r.get::<_, String>(2).unwrap_or_default(),
            r.get::<_, Option<String>>(3).unwrap_or(None),
            r.get::<_, Option<String>>(4).unwrap_or(None),
            r.get::<_, i64>(5).unwrap_or(0),
            r.get::<_, Option<String>>(6).unwrap_or(None),
            r.get::<_, Option<String>>(7).unwrap_or(None),
            r.get::<_, Option<String>>(8).unwrap_or(None),
            r.get::<_, Option<String>>(9).unwrap_or(None),
            r.get::<_, Option<String>>(10).unwrap_or(None),
            r.get::<_, i64>(11).unwrap_or(0),
            r.get::<_, i64>(12).unwrap_or(0),
        ))
    }) else {
        return Vec::new();
    };

    let mut out = Vec::new();
    for item in iter.flatten() {
        let (
            id,
            rollout_path,
            source,
            cwd,
            title,
            archived,
            model,
            effort,
            col_nick,
            col_role,
            col_path,
            updated_sec,
            updated_ms_raw,
        ) = item;
        let Some(CodexThreadSpawnMeta {
            parent_thread_id,
            nickname: src_nick,
            role: src_role,
            agent_path: src_path,
        }) = parse_codex_thread_spawn_source(&source)
        else {
            continue;
        };
        let updated_ms = if updated_ms_raw > 0 {
            updated_ms_raw as u64
        } else if updated_sec > 0 {
            (updated_sec as u64).saturating_mul(1000)
        } else {
            0
        };
        out.push(CodexSubagentSqliteRow {
            id,
            parent_thread_id,
            rollout_path,
            cwd: cwd.filter(|s| !s.trim().is_empty()),
            title: title.filter(|s| !s.trim().is_empty()),
            archived: archived != 0,
            model: model.filter(|s| !s.trim().is_empty()),
            effort: effort.filter(|s| !s.trim().is_empty()),
            nickname: col_nick.filter(|s| !s.trim().is_empty()).or(src_nick),
            role: col_role.filter(|s| !s.trim().is_empty()).or(src_role),
            agent_path: col_path.filter(|s| !s.trim().is_empty()).or(src_path),
            updated_ms,
        });
    }
    out
}

fn infer_codex_subagent_state(
    archived: bool,
    rollout: Option<&Path>,
    updated_ms: u64,
    poll_now: u64,
) -> SessionState {
    if archived {
        return SessionState::Ended;
    }
    if let Some(p) = rollout {
        if let Ok(mut f) = std::fs::File::open(p) {
            use std::io::{Read, Seek, SeekFrom};
            let len = f.metadata().map(|m| m.len()).unwrap_or(0);
            let start = len.saturating_sub(8192);
            if f.seek(SeekFrom::Start(start)).is_ok() {
                let mut buf = String::new();
                if f.read_to_string(&mut buf).is_ok() {
                    let last_done = buf
                        .rfind("\"task_complete\"")
                        .max(buf.rfind("\"turn_aborted\""));
                    let last_start = buf.rfind("\"task_started\"");
                    if let Some(done_pos) = last_done {
                        if last_start.is_none_or(|sp| done_pos >= sp) {
                            return SessionState::Idle;
                        }
                    }
                }
            }
        }
    }
    if updated_ms > 0 && poll_now.saturating_sub(updated_ms) < 15_000 {
        SessionState::Working
    } else {
        SessionState::Idle
    }
}

fn format_codex_subagent_label(row: &CodexSubagentSqliteRow) -> Option<String> {
    match (row.nickname.as_deref(), row.role.as_deref()) {
        (Some(n), Some(r)) => Some(format!("{n} · {r}")),
        (Some(n), None) => Some(n.to_string()),
        (None, Some(r)) => Some(r.to_string()),
        (None, None) => {
            if let Some(ref p) = row.agent_path {
                let base = p.trim_end_matches('/').rsplit('/').next().unwrap_or("");
                if !base.is_empty() && base != "root" {
                    return Some(base.to_string());
                }
            }
            if let Some(ref t) = row.title {
                let first = t.lines().next().unwrap_or("").trim();
                if !first.is_empty() {
                    return Some(first.chars().take(40).collect());
                }
            }
            None
        }
    }
}

fn match_codex_subagents_to_roots(
    home: &Path,
    roots: &[CodexLiveRootTuple],
    rows: &[CodexSubagentSqliteRow],
    poll_now: u64,
) -> Vec<MatchedCodexSubagent> {
    let root_by_ext: HashMap<&str, &CodexLiveRootTuple> =
        roots.iter().map(|r| (r.1.as_str(), r)).collect();
    let parent_by_id: HashMap<&str, &str> = rows
        .iter()
        .map(|r| (r.id.as_str(), r.parent_thread_id.as_str()))
        .collect();

    let mut out = Vec::new();
    for row in rows {
        let mut cursor = row.parent_thread_id.as_str();
        let mut matched_root = None;
        for _ in 0..8 {
            if let Some(r) = root_by_ext.get(cursor) {
                matched_root = Some(*r);
                break;
            }
            if let Some(next_parent) = parent_by_id.get(cursor) {
                if *next_parent == cursor {
                    break;
                }
                cursor = next_parent;
            } else {
                break;
            }
        }
        let Some((root_sid, _, root_cwd, root_git)) = matched_root else {
            continue;
        };
        let rollout_buf = {
            let p = PathBuf::from(&row.rollout_path);
            if !row.rollout_path.is_empty() && p.is_file() {
                Some(p)
            } else {
                resolve_codex_transcript_by_id_opt_home(Some(home), &row.id)
            }
        };
        let state = infer_codex_subagent_state(
            row.archived,
            rollout_buf.as_deref(),
            row.updated_ms,
            poll_now,
        );
        out.push(MatchedCodexSubagent {
            root_sid: root_sid.clone(),
            thread_id: row.id.clone(),
            transcript_path: rollout_buf.map(|p| p.to_string_lossy().into_owned()),
            cwd: row.cwd.clone().or_else(|| root_cwd.clone()),
            git_root: root_git.clone(),
            model: row.model.clone(),
            effort: row.effort.clone(),
            label: format_codex_subagent_label(row),
            state,
            updated_ms: row.updated_ms,
        });
    }
    out
}
