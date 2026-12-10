//! Fault-tolerance coordinator for transient API / auth (`401`) / rate-limit (`429`) /
//! upstream (`5xx`) / stream-disconnect errors across AGY, Claude Code, and Codex.
//!
//! Enforces:
//! - Dual-source observation (structured `EventKind::Error` hook payloads + TUI tail heuristics)
//! - Bounded per-session retry budget (`max_retries` consecutive & `max_retries_per_hour` rolling)
//! - Full 7-gate safety checks before auto-injecting `"continue"` (never steals active user focus
//!   or overwrites a user draft)
//! - Explicit Web & Feishu alerts + bypass-cooldown circuit-breaker escalation.

use super::delivery::{acquire_pane_inject_lock, InteractiveVerify};
use super::{lock, util, Core};
use crate::config::RecoveryConfig;
use starfane_proto::*;
use starfane_tmux::{
    check_recovery_injection_gate_with_screen, check_tail_idle_for_recovery_continue,
    detect_blocking_startup_prompt, detect_cli_feedback_survey, validate_pointer_text,
    CaptureRequest, DetectedTransientError, TransientErrorKind,
};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::Duration;

const MAX_RECOVERY_ENTRIES: usize = 512;
const MAX_SUPPRESSED_PER_SESSION: usize = 16;
const STALE_STREAK_RESET_MS: u64 = 600_000;
const HOURLY_WINDOW_MS: u64 = 3_600_000;
const DEFER_STEP_MS: u64 = 5_000;
const MAX_GATE_DEFERS: u32 = 3;
const POST_INJECT_HASH_SETTLE_MS: u64 = 4_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ObserveOutcome {
    Scheduled { delay_ms: u64, attempt_next: u32 },
    ManualOnly,
    CircuitOpen,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ObserveDecision {
    pub outcome: ObserveOutcome,
    pub info: SessionRecoveryInfo,
    pub summary: String,
}

#[derive(Debug, Clone)]
struct SessionRecoveryEntry {
    fingerprint: String,
    has_unique_id: bool,
    kind: TransientErrorKind,
    summary: String,
    continue_text: String,
    active: bool,
    status: String,
    max_retries: u32,
    next_retry_ms: Option<u64>,
    detail: Option<String>,
    consecutive_attempts: u32,
    hourly_attempt_ms: VecDeque<u64>,
    last_injected_ms: Option<u64>,
    defer_count: u32,
    suppressed_fingerprints: VecDeque<String>,
}

impl SessionRecoveryEntry {
    fn new(cfg: &RecoveryConfig) -> Self {
        Self {
            fingerprint: String::new(),
            has_unique_id: false,
            kind: TransientErrorKind::TransientAuth401,
            summary: String::new(),
            continue_text: cfg.normalized_continue_text(),
            active: false,
            status: String::new(),
            max_retries: cfg.max_retries,
            next_retry_ms: None,
            detail: None,
            consecutive_attempts: 0,
            hourly_attempt_ms: VecDeque::new(),
            last_injected_ms: None,
            defer_count: 0,
            suppressed_fingerprints: VecDeque::new(),
        }
    }

    fn record_suppressed(&mut self, fp: &str) {
        if fp.is_empty() || self.suppressed_fingerprints.iter().any(|s| s == fp) {
            return;
        }
        while self.suppressed_fingerprints.len() >= MAX_SUPPRESSED_PER_SESSION {
            self.suppressed_fingerprints.pop_front();
        }
        self.suppressed_fingerprints.push_back(fp.to_string());
    }

    fn to_info(&self) -> SessionRecoveryInfo {
        SessionRecoveryInfo {
            kind: self.kind.as_str().to_string(),
            status: self.status.clone(),
            attempt: self.consecutive_attempts,
            max_retries: self.max_retries,
            next_retry_ms: self.next_retry_ms,
            detail: self.detail.clone(),
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct RecoveryTracker {
    entries: HashMap<SessionId, SessionRecoveryEntry>,
}

impl RecoveryTracker {
    pub(crate) fn observe(
        &mut self,
        sid: &SessionId,
        agent: AgentKind,
        detected: DetectedTransientError,
        cfg: &RecoveryConfig,
        now_ms: u64,
    ) -> Option<ObserveDecision> {
        if !cfg.enabled || agent.is_shell() {
            return None;
        }
        if !self.entries.contains_key(sid) && self.entries.len() >= MAX_RECOVERY_ENTRIES {
            // Evict an inactive entry before growing unboundedly.
            if let Some(victim) = self
                .entries
                .iter()
                .find(|(_, e)| !e.active)
                .map(|(k, _)| k.clone())
            {
                self.entries.remove(&victim);
            }
        }
        let entry = self
            .entries
            .entry(sid.clone())
            .or_insert_with(|| SessionRecoveryEntry::new(cfg));

        if entry
            .suppressed_fingerprints
            .iter()
            .any(|fp| fp == &detected.fingerprint)
        {
            return None;
        }
        if entry.active && entry.fingerprint == detected.fingerprint {
            return None;
        }
        if !detected.has_unique_id
            && entry.fingerprint == detected.fingerprint
            && entry
                .last_injected_ms
                .is_some_and(|t| now_ms.saturating_sub(t) < POST_INJECT_HASH_SETTLE_MS)
        {
            return None;
        }

        while entry
            .hourly_attempt_ms
            .front()
            .is_some_and(|&ts| now_ms.saturating_sub(ts) > HOURLY_WINDOW_MS)
        {
            entry.hourly_attempt_ms.pop_front();
        }
        if entry
            .last_injected_ms
            .is_none_or(|t| now_ms.saturating_sub(t) > STALE_STREAK_RESET_MS)
        {
            entry.consecutive_attempts = 0;
        }

        entry.fingerprint = detected.fingerprint.clone();
        entry.has_unique_id = detected.has_unique_id;
        entry.kind = detected.kind;
        entry.summary = detected.summary.clone();
        entry.continue_text = cfg.normalized_continue_text();
        entry.max_retries = cfg.max_retries;
        entry.defer_count = 0;
        entry.active = true;

        let outcome = if !cfg.auto_continue || !cfg.allows_agent(agent) || cfg.max_retries == 0 {
            entry.record_suppressed(&detected.fingerprint);
            entry.status = "manual_only".to_string();
            entry.next_retry_ms = None;
            entry.detail = Some(if !cfg.auto_continue {
                "已关闭自动重试，等待人工继续".to_string()
            } else {
                "当前 Agent 未启用自动重试，等待人工继续".to_string()
            });
            ObserveOutcome::ManualOnly
        } else if !detected.auto_retryable {
            entry.record_suppressed(&detected.fingerprint);
            entry.status = "manual_only".to_string();
            entry.next_retry_ms = None;
            entry.detail = Some(
                if matches!(
                    detected.kind,
                    TransientErrorKind::TransientAuth401 | TransientErrorKind::RateLimit429
                ) {
                    "检测到非瞬时认证或配额错误，请人工排查后继续".to_string()
                } else {
                    "检测到非瞬时 CLI / 模型或上下文错误，请人工排查后继续".to_string()
                },
            );
            ObserveOutcome::ManualOnly
        } else if entry.consecutive_attempts >= cfg.max_retries {
            entry.record_suppressed(&detected.fingerprint);
            entry.status = "circuit_open".to_string();
            entry.next_retry_ms = None;
            entry.detail = Some(format!(
                "已自动继续 {}/{} 次仍报错，已熔断转人工处理",
                entry.consecutive_attempts, cfg.max_retries
            ));
            ObserveOutcome::CircuitOpen
        } else if (entry.hourly_attempt_ms.len() as u32) >= cfg.max_retries_per_hour {
            entry.record_suppressed(&detected.fingerprint);
            entry.status = "circuit_open".to_string();
            entry.next_retry_ms = None;
            entry.detail = Some(format!(
                "近 1 小时自动继续已达上限 ({}/{})，已熔断转人工处理",
                entry.hourly_attempt_ms.len(),
                cfg.max_retries_per_hour
            ));
            ObserveOutcome::CircuitOpen
        } else {
            let delay_ms = cfg.backoff_ms_for_attempt(entry.consecutive_attempts);
            let attempt_next = entry.consecutive_attempts + 1;
            let secs = (delay_ms / 1000).max(1);
            entry.status = "scheduled".to_string();
            entry.next_retry_ms = Some(now_ms.saturating_add(delay_ms));
            entry.detail = Some(format!(
                "将在 {secs}s 后自动发送 \"{}\"（第 {attempt_next}/{} 次）",
                entry.continue_text, cfg.max_retries
            ));
            ObserveOutcome::Scheduled {
                delay_ms,
                attempt_next,
            }
        };

        Some(ObserveDecision {
            outcome,
            info: entry.to_info(),
            summary: detected.summary,
        })
    }

    pub(crate) fn collect_due(&self, now_ms: u64) -> Vec<(SessionId, String)> {
        let mut due: Vec<(u64, SessionId, String)> = self
            .entries
            .iter()
            .filter_map(|(sid, entry)| {
                if entry.active && entry.status == "scheduled" {
                    if let Some(due_ms) = entry.next_retry_ms {
                        if due_ms <= now_ms {
                            return Some((due_ms, sid.clone(), entry.continue_text.clone()));
                        }
                    }
                }
                None
            })
            .collect();
        due.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.as_str().cmp(b.1.as_str())));
        due.into_iter().map(|(_, s, txt)| (s, txt)).collect()
    }

    pub(crate) fn defer_or_cancel(
        &mut self,
        sid: &SessionId,
        deferrable: bool,
        reason: &str,
        now_ms: u64,
    ) -> Option<(bool, SessionRecoveryInfo)> {
        let entry = self.entries.get_mut(sid)?;
        if !entry.active || entry.status != "scheduled" {
            return None;
        }
        let clean_reason = util::sanitize_line(reason, 90);
        if deferrable && entry.defer_count < MAX_GATE_DEFERS {
            entry.defer_count += 1;
            let next_ms = now_ms.saturating_add(DEFER_STEP_MS);
            entry.next_retry_ms = Some(next_ms);
            entry.detail = Some(format!(
                "安全门禁顺延（{}，{}s 后重试第 {}/{} 次）",
                clean_reason,
                DEFER_STEP_MS / 1000,
                entry.defer_count,
                MAX_GATE_DEFERS
            ));
            return Some((false, entry.to_info()));
        }

        let fp = entry.fingerprint.clone();
        entry.record_suppressed(&fp);
        entry.status = "cancelled".to_string();
        entry.next_retry_ms = None;
        entry.active = true;
        entry.detail = Some(format!("已跳过自动继续（{}）", clean_reason));
        Some((true, entry.to_info()))
    }

    pub(crate) fn mark_retrying(
        &mut self,
        sid: &SessionId,
        now_ms: u64,
    ) -> Option<SessionRecoveryInfo> {
        let entry = self.entries.get_mut(sid)?;
        if !entry.active || entry.status != "scheduled" {
            return None;
        }
        entry.consecutive_attempts = entry.consecutive_attempts.saturating_add(1);
        entry.hourly_attempt_ms.push_back(now_ms);
        while entry.hourly_attempt_ms.len() > 64 {
            entry.hourly_attempt_ms.pop_front();
        }
        entry.last_injected_ms = Some(now_ms);
        entry.status = "retrying".to_string();
        entry.next_retry_ms = None;
        entry.detail = Some(format!(
            "正在自动发送 \"{}\"（第 {}/{} 次）…",
            entry.continue_text, entry.consecutive_attempts, entry.max_retries
        ));
        Some(entry.to_info())
    }

    pub(crate) fn mark_injected_ok(&mut self, sid: &SessionId) {
        if let Some(entry) = self.entries.get_mut(sid) {
            if entry.has_unique_id {
                let fp = entry.fingerprint.clone();
                entry.record_suppressed(&fp);
            }
            entry.active = false;
            entry.next_retry_ms = None;
            entry.defer_count = 0;
        }
    }

    pub(crate) fn mark_inject_failed(
        &mut self,
        sid: &SessionId,
        reason: &str,
    ) -> Option<SessionRecoveryInfo> {
        let entry = self.entries.get_mut(sid)?;
        let fp = entry.fingerprint.clone();
        entry.record_suppressed(&fp);
        entry.active = true;
        entry.status = "circuit_open".to_string();
        entry.next_retry_ms = None;
        entry.detail = Some(format!(
            "自动继续注入失败，已转人工处理（{}）",
            util::sanitize_line(reason, 100)
        ));
        Some(entry.to_info())
    }

    pub(crate) fn cancel_manual(&mut self, sid: &SessionId) -> Option<SessionRecoveryInfo> {
        let entry = self.entries.get_mut(sid)?;
        let fp = entry.fingerprint.clone();
        entry.record_suppressed(&fp);
        entry.active = true;
        entry.status = "cancelled".to_string();
        entry.next_retry_ms = None;
        entry.detail = Some("已取消本轮自动重试".to_string());
        Some(entry.to_info())
    }

    pub(crate) fn on_ack_or_user_input(&mut self, sid: &SessionId) {
        if let Some(entry) = self.entries.get_mut(sid) {
            let fp = entry.fingerprint.clone();
            entry.record_suppressed(&fp);
            entry.active = false;
            entry.consecutive_attempts = 0;
            entry.next_retry_ms = None;
            entry.defer_count = 0;
        }
    }

    pub(crate) fn on_clean_turn_complete(&mut self, sid: &SessionId) {
        if let Some(entry) = self.entries.get_mut(sid) {
            entry.active = false;
            entry.consecutive_attempts = 0;
            entry.suppressed_fingerprints.clear();
            entry.next_retry_ms = None;
            entry.defer_count = 0;
        }
    }

    pub(crate) fn remove_session(&mut self, sid: &SessionId) {
        self.entries.remove(sid);
    }

    pub(crate) fn prune_ended(&mut self, live_sids: &HashSet<SessionId>) {
        if self.entries.len() > MAX_RECOVERY_ENTRIES / 2 {
            self.entries
                .retain(|sid, e| live_sids.contains(sid) || e.active);
        }
    }
}

enum GateOutcome {
    Ready,
    AbortQuiet,
    Blocked { deferrable: bool, reason: String },
}

fn synthetic_error_event(s: &SessionRecord, error_text: &str, now_ms: u64) -> NormalizedEvent {
    NormalizedEvent {
        v: PROTO_VERSION,
        id: EventId::new(id::new_id(id::prefix::EVENT)),
        ts_ms: now_ms,
        agent: s.agent,
        custom_agent: s.custom_agent.clone(),
        kind: EventKind::Error,
        confidence: if s.discovered_only {
            Confidence::Heuristic
        } else {
            Confidence::Exact
        },
        session_id: s.session_id.clone(),
        subagent_id: None,
        pane: s.pane.clone(),
        cwd: s.cwd.clone(),
        model: s.model.clone(),
        native_event: "transient_error_detected".to_string(),
        transcript_path: s.transcript_path.clone(),
        bind_token: None,
        detail: EventDetail {
            error: Some(error_text.to_string()),
            ..EventDetail::default()
        },
    }
}

impl Core {
    /// Observe a detected transient/API error on a root session, update recovery state & SSE,
    /// emit an `EventKind::Error` if not already emitted by hook/SSH ingest, and route a
    /// Web/Feishu notification when appropriate.
    pub(crate) async fn observe_transient_error(
        &self,
        sid: &SessionId,
        detected: DetectedTransientError,
        now_ms: u64,
        already_emitted_event: bool,
    ) {
        let cfg = self.inner.cfg.recovery.clone();
        if !cfg.enabled {
            return;
        }

        let agent = match lock(&self.inner.state).sessions.get(sid) {
            Some(s) if !s.is_subagent && !s.agent.is_shell() && s.state != SessionState::Ended => {
                s.agent
            }
            _ => return,
        };

        let Some(decision) = lock(&self.inner.recovery).observe(sid, agent, detected, &cfg, now_ms)
        else {
            return;
        };

        let updated = {
            let mut st = lock(&self.inner.state);
            let Some(rec) = st.sessions.get_mut(sid) else {
                return;
            };
            if matches!(rec.state, SessionState::Ended | SessionState::Suspended) {
                return;
            }
            let prev_state = rec.state;
            rec.state = SessionState::Error;
            if prev_state != SessionState::Error {
                rec.state_since_ms = now_ms;
            }
            if !already_emitted_event
                || rec
                    .last_error
                    .as_deref()
                    .is_none_or(|e| e.trim().is_empty())
            {
                rec.last_error = Some(decision.summary.clone());
            }
            rec.last_event_ms = rec.last_event_ms.max(now_ms);
            rec.recovery = Some(decision.info.clone());
            rec.clone()
        };

        self.mark_dirty();
        self.publish_session(updated.clone());
        self.mirror_tmux_status(&updated);
        let synth_ev = synthetic_error_event(&updated, &decision.summary, now_ms);
        if !already_emitted_event {
            if let Err(e) = self.inner.store.append_event(&synth_ev) {
                log::warn!("recovery event log write failed: {e}");
            }
            self.publish(|seq| DaemonEvent::Event {
                seq,
                event: synth_ev.clone(),
            });
        }
        self.refresh_attention();

        let (should_notify, bypass_cooldown) = match decision.outcome {
            ObserveOutcome::CircuitOpen => (true, true),
            ObserveOutcome::ManualOnly => (true, false),
            ObserveOutcome::Scheduled { .. } => (cfg.notify_on_retry, false),
        };
        if should_notify {
            self.notify_recovery_alert(
                &updated,
                &synth_ev,
                decision.info.detail.as_deref(),
                bypass_cooldown,
            )
            .await;
        }
    }

    /// Periodic sweep called from the `DISCOVER_INTERVAL` loop to execute due auto-`continue`
    /// retries under the 7-gate safety checks. Zero-cost when no recovery timer is armed.
    pub async fn sweep_transient_error_recovery(&self) {
        let cfg = self.inner.cfg.recovery.clone();
        if !cfg.enabled {
            return;
        }
        let now_ms = id::now_ms();
        let due = {
            let mut tracker = lock(&self.inner.recovery);
            let live_sids: HashSet<SessionId> = lock(&self.inner.state)
                .sessions
                .iter()
                .filter(|(_, s)| s.state != SessionState::Ended)
                .map(|(sid, _)| sid.clone())
                .collect();
            tracker.prune_ended(&live_sids);
            tracker.collect_due(now_ms)
        };
        if due.is_empty() {
            return;
        }

        for (sid, continue_text) in due {
            self.attempt_scheduled_recovery(&sid, &continue_text).await;
        }
    }

    async fn attempt_scheduled_recovery(&self, sid: &SessionId, continue_text: &str) {
        let now_ms = id::now_ms();
        let snap = {
            let st = lock(&self.inner.state);
            let Some(s) = st.sessions.get(sid) else {
                lock(&self.inner.recovery).remove_session(sid);
                return;
            };
            if s.state != SessionState::Error || s.is_subagent || s.agent.is_shell() {
                lock(&self.inner.recovery).on_clean_turn_complete(sid);
                return;
            }
            let sub_busy = s.active_subagents > 0
                || st.sessions.values().any(|c| {
                    c.is_subagent
                        && c.parent_session_id.as_ref() == Some(sid)
                        && super::state::is_subagent_active(c.state)
                });
            (s.clone(), sub_busy)
        };
        let (session, sub_busy) = snap;
        if sub_busy {
            self.handle_recovery_defer_or_cancel(sid, true, "等待子代理完成", now_ms);
            return;
        }
        let Some(pane) = session.pane.clone() else {
            self.handle_recovery_defer_or_cancel(sid, false, "会话缺少终端 pane", now_ms);
            return;
        };

        let gate_cfg = self.gate_config();
        if let Err(e) = validate_pointer_text(continue_text, &gate_cfg) {
            self.handle_recovery_defer_or_cancel(
                sid,
                false,
                &format!("continue 文本不安全: {e}"),
                now_ms,
            );
            return;
        }

        let gate_outcome = if session.is_local_host() {
            let core_gate = self.clone();
            let pane_gate = pane.clone();
            let state_gate = session.state;
            let agent_gate = session.agent;
            let cfg_gate = gate_cfg.clone();
            tokio::task::spawn_blocking(move || {
                let panes = match core_gate.inner.mux.list_all_panes() {
                    Ok(p) => p,
                    Err(e) => {
                        return GateOutcome::Blocked {
                            deferrable: false,
                            reason: format!("list_all_panes failed: {e}"),
                        };
                    }
                };
                let clients = match core_gate.inner.mux.list_all_clients() {
                    Ok(c) => c,
                    Err(e) => {
                        return GateOutcome::Blocked {
                            deferrable: false,
                            reason: format!("list_all_clients failed: {e}"),
                        };
                    }
                };
                let Some(mut info) = panes.into_iter().find(|p| p.pane_id == pane_gate) else {
                    return GateOutcome::Blocked {
                        deferrable: false,
                        reason: format!("pane {pane_gate} not found"),
                    };
                };
                let mut line = match core_gate.inner.mux.cursor_line(&pane_gate, info.cursor_y) {
                    Ok(l) => l,
                    Err(e) => {
                        return GateOutcome::Blocked {
                            deferrable: false,
                            reason: format!("cursor_line failed: {e}"),
                        };
                    }
                };
                let mut screen = core_gate.inner.mux.capture_visible_screen(&pane_gate).ok();
                let mut report = check_recovery_injection_gate_with_screen(
                    &info,
                    &clients,
                    state_gate,
                    agent_gate,
                    &line,
                    screen.as_deref(),
                    &cfg_gate,
                    id::now_ms() / 1000,
                );
                if !report.passed
                    && report.failed_checks() == [GateCheck::InputEmpty]
                    && screen.as_deref().is_some_and(|s| {
                        detect_cli_feedback_survey(s)
                            && detect_blocking_startup_prompt(agent_gate, s).is_none()
                    })
                    && core_gate.inner.mux.send_key(&pane_gate, "0").is_ok()
                {
                    std::thread::sleep(Duration::from_millis(350));
                    if let Ok(fresh_panes) = core_gate.inner.mux.list_all_panes() {
                        if let Some(fresh_info) =
                            fresh_panes.into_iter().find(|p| p.pane_id == pane_gate)
                        {
                            info = fresh_info;
                        }
                    }
                    if let Ok(fresh_line) =
                        core_gate.inner.mux.cursor_line(&pane_gate, info.cursor_y)
                    {
                        line = fresh_line;
                    }
                    if let Ok(fresh_screen) = core_gate.inner.mux.capture_visible_screen(&pane_gate)
                    {
                        screen = Some(fresh_screen);
                    }
                    report = check_recovery_injection_gate_with_screen(
                        &info,
                        &clients,
                        state_gate,
                        agent_gate,
                        &line,
                        screen.as_deref(),
                        &cfg_gate,
                        id::now_ms() / 1000,
                    );
                }
                if report.passed {
                    GateOutcome::Ready
                } else {
                    let failed = report.failed_checks();
                    if failed.contains(&GateCheck::AgentIdle) {
                        return GateOutcome::AbortQuiet;
                    }
                    let deferrable = !failed.is_empty()
                        && failed
                            .iter()
                            .all(|c| matches!(c, GateCheck::UserInactive | GateCheck::NotInMode));
                    GateOutcome::Blocked {
                        deferrable,
                        reason: report
                            .detail
                            .unwrap_or_else(|| "injection gate blocked".to_string()),
                    }
                }
            })
            .await
            .unwrap_or(GateOutcome::Blocked {
                deferrable: false,
                reason: "gate task panicked".to_string(),
            })
        } else {
            self.check_remote_recovery_gate(&session, &pane).await
        };

        match gate_outcome {
            GateOutcome::Ready => {}
            GateOutcome::AbortQuiet => {
                lock(&self.inner.recovery).on_clean_turn_complete(sid);
                return;
            }
            GateOutcome::Blocked { deferrable, reason } => {
                self.handle_recovery_defer_or_cancel(sid, deferrable, &reason, id::now_ms());
                return;
            }
        }

        // Re-verify session is still scheduled & in Error state, then claim retrying slot.
        let retrying_session = {
            let mut st = lock(&self.inner.state);
            let Some(rec) = st.sessions.get_mut(sid) else {
                return;
            };
            if rec.state != SessionState::Error {
                lock(&self.inner.recovery).on_clean_turn_complete(sid);
                return;
            }
            let Some(retrying_info) = lock(&self.inner.recovery).mark_retrying(sid, id::now_ms())
            else {
                return;
            };
            rec.recovery = Some(retrying_info);
            rec.clone()
        };
        self.publish_session(retrying_session);
        self.refresh_attention();

        // Execute pane injection cleanly outside State lock.
        let inject_res = if session.is_local_host() {
            self.inject_local_recovery_continue(&session, &pane, continue_text, &gate_cfg)
                .await
        } else {
            self.inject_remote_recovery_continue(&session, &pane, continue_text)
                .await
        };

        let finish_ms = id::now_ms();
        match inject_res {
            Ok(()) => {
                lock(&self.inner.recovery).mark_injected_ok(sid);
                let updated = {
                    let mut st = lock(&self.inner.state);
                    let Some(rec) = st.sessions.get_mut(sid) else {
                        return;
                    };
                    rec.state = SessionState::Working;
                    rec.state_since_ms = finish_ms;
                    rec.last_event_ms = rec.last_event_ms.max(finish_ms);
                    rec.last_error = None;
                    rec.recovery = None;
                    rec.clone()
                };
                self.mark_dirty();
                self.publish_session(updated.clone());
                self.mirror_tmux_status(&updated);
                self.refresh_attention();
            }
            Err(err_reason) => {
                let circuit_info = lock(&self.inner.recovery).mark_inject_failed(sid, &err_reason);
                let updated = {
                    let mut st = lock(&self.inner.state);
                    let Some(rec) = st.sessions.get_mut(sid) else {
                        return;
                    };
                    rec.state = SessionState::Error;
                    rec.recovery = circuit_info.clone().or(rec.recovery.clone());
                    rec.clone()
                };
                self.mark_dirty();
                self.publish_session(updated.clone());
                self.mirror_tmux_status(&updated);
                self.refresh_attention();
                let summary = updated
                    .last_error
                    .clone()
                    .unwrap_or_else(|| err_reason.clone());
                let synth_ev = synthetic_error_event(&updated, &summary, finish_ms);
                self.notify_recovery_alert(
                    &updated,
                    &synth_ev,
                    circuit_info.as_ref().and_then(|c| c.detail.as_deref()),
                    true,
                )
                .await;
            }
        }
    }

    async fn check_remote_recovery_gate(
        &self,
        session: &SessionRecord,
        pane: &PaneId,
    ) -> GateOutcome {
        let hid_str = session.effective_host_id().to_string();
        let hid = HostId::new(&hid_str);
        let Some(provider) = self.inner.remote_nodes.get(&hid).cloned() else {
            return GateOutcome::Blocked {
                deferrable: false,
                reason: format!("unknown remote host {hid_str}"),
            };
        };
        if provider.kind() != HostKind::Ssh {
            return GateOutcome::Blocked {
                deferrable: false,
                reason: "peer host manages its own recovery".to_string(),
            };
        }
        let host_status = lock(&self.inner.state)
            .hosts
            .get(&hid)
            .map(|h| h.status)
            .unwrap_or(HostStatus::Offline);
        if host_status != HostStatus::Online {
            return GateOutcome::Blocked {
                deferrable: true,
                reason: format!("远端主机 {hid_str} 暂不在线"),
            };
        }
        let (_, raw_pane) = starfane_tmux::split_host_prefix(pane.as_str());
        let local_pane = PaneId::new(raw_pane);
        let remote_sid = session
            .session_id
            .as_str()
            .strip_prefix(&format!("{hid_str}:"))
            .map(SessionId::new)
            .unwrap_or_else(|| session.session_id.clone());
        let req = CaptureRequest::tail(45);
        let mut preview = match provider.capture_pane(&local_pane, &req).await {
            Ok(p) => p,
            Err(e) => {
                return GateOutcome::Blocked {
                    deferrable: true,
                    reason: format!("SSH 屏幕采集受阻: {}", e.message),
                };
            }
        };
        if matches!(
            check_tail_idle_for_recovery_continue(session.agent, &preview.text),
            Err("cursor area is not a recognised idle prompt")
        ) && detect_cli_feedback_survey(&preview.text)
            && detect_blocking_startup_prompt(session.agent, &preview.text).is_none()
            && provider
                .send_key(&remote_sid, &local_pane, "0")
                .await
                .is_ok()
        {
            tokio::time::sleep(Duration::from_millis(350)).await;
            if let Ok(fresh_preview) = provider.capture_pane(&local_pane, &req).await {
                preview = fresh_preview;
            }
        }
        match check_tail_idle_for_recovery_continue(session.agent, &preview.text) {
            Ok(()) => GateOutcome::Ready,
            Err("agent is actively working or retrying") => GateOutcome::Blocked {
                deferrable: true,
                reason: "Agent 正在运行或内置重试中".to_string(),
            },
            Err(reason) => GateOutcome::Blocked {
                deferrable: false,
                reason: reason.to_string(),
            },
        }
    }

    async fn inject_local_recovery_continue(
        &self,
        session: &SessionRecord,
        pane: &PaneId,
        continue_text: &str,
        gate_cfg: &starfane_tmux::GateConfig,
    ) -> Result<(), String> {
        let core_key = Arc::as_ptr(&self.inner) as usize;
        let pane_lock = acquire_pane_inject_lock(core_key, pane);
        let _pane_guard = pane_lock.lock().await;

        let tui_agent = matches!(
            session.agent,
            AgentKind::Claude | AgentKind::Codex | AgentKind::Agy
        )
        .then_some(session.agent);
        let pre_screen = if tui_agent.is_some() {
            let core_cap = self.clone();
            let pane_cap = pane.clone();
            tokio::task::spawn_blocking(move || {
                core_cap
                    .inner
                    .mux
                    .capture_visible_screen(&pane_cap)
                    .unwrap_or_default()
            })
            .await
            .unwrap_or_default()
        } else {
            String::new()
        };

        let mut ack_rx = if !session.discovered_only && tui_agent.is_some() {
            Some(self.register_ack(&session.session_id))
        } else {
            None
        };

        let core_paste = self.clone();
        let pane_paste = pane.clone();
        let text_paste = continue_text.to_string();
        let cfg_paste = gate_cfg.clone();
        let settle_ms = cfg_paste.paste_settle_ms;
        tokio::task::spawn_blocking(move || {
            core_paste
                .inner
                .mux
                .paste_pointer_text(&pane_paste, &text_paste, &cfg_paste)
        })
        .await
        .map_err(|e| format!("paste join error: {e}"))?
        .map_err(|e| format!("paste failed: {e}"))?;

        if settle_ms > 0 {
            tokio::time::sleep(Duration::from_millis(settle_ms)).await;
        }

        let core_enter = self.clone();
        let pane_enter = pane.clone();
        tokio::task::spawn_blocking(move || core_enter.inner.mux.submit_enter(&pane_enter))
            .await
            .map_err(|e| format!("submit enter join error: {e}"))?
            .map_err(|e| format!("submit enter failed: {e}"))?;

        lock(&self.inner.discovery_cache).invalidate_tail_cache(pane);

        if let Some(tui_kind) = tui_agent {
            if !pre_screen.trim().is_empty() {
                match self
                    .verify_and_retry_interactive_submit(
                        pane,
                        tui_kind,
                        &pre_screen,
                        continue_text,
                        &mut ack_rx,
                    )
                    .await
                    .map_err(|e| e.message)?
                {
                    InteractiveVerify::Confirmed | InteractiveVerify::Proceed => {}
                    InteractiveVerify::Failed(reason) => return Err(reason),
                    InteractiveVerify::Unconfirmed { reason, .. } => return Err(reason),
                }
            }
        }
        Ok(())
    }

    async fn inject_remote_recovery_continue(
        &self,
        session: &SessionRecord,
        pane: &PaneId,
        continue_text: &str,
    ) -> Result<(), String> {
        let core_key = Arc::as_ptr(&self.inner) as usize;
        let pane_lock = acquire_pane_inject_lock(core_key, pane);
        let _pane_guard = pane_lock.lock().await;

        let hid_str = session.effective_host_id().to_string();
        let hid = HostId::new(&hid_str);
        let provider = self
            .inner
            .remote_nodes
            .get(&hid)
            .cloned()
            .ok_or_else(|| format!("unknown remote host {hid_str}"))?;
        let (_, raw_pane) = starfane_tmux::split_host_prefix(pane.as_str());
        let local_pane = PaneId::new(raw_pane);
        let remote_sid = session
            .session_id
            .as_str()
            .strip_prefix(&format!("{hid_str}:"))
            .map(SessionId::new);
        let settle_ms = self.gate_config().paste_settle_ms;
        let report = provider
            .dispatch_interactive(remote_sid.as_ref(), &local_pane, continue_text, settle_ms)
            .await
            .map_err(|e| e.message)?;
        if matches!(
            report.status,
            DeliveryStatus::Delivered | DeliveryStatus::Queued
        ) {
            Ok(())
        } else {
            Err(report
                .gate
                .and_then(|g| g.detail)
                .unwrap_or_else(|| format!("remote dispatch returned {:?}", report.status)))
        }
    }

    fn handle_recovery_defer_or_cancel(
        &self,
        sid: &SessionId,
        deferrable: bool,
        reason: &str,
        now_ms: u64,
    ) {
        let Some((cancelled, info)) =
            lock(&self.inner.recovery).defer_or_cancel(sid, deferrable, reason, now_ms)
        else {
            return;
        };
        let updated = {
            let mut st = lock(&self.inner.state);
            let Some(rec) = st.sessions.get_mut(sid) else {
                return;
            };
            rec.recovery = Some(info.clone());
            rec.clone()
        };
        if cancelled {
            log::info!("recovery cancelled for {sid}: {reason}");
        } else {
            log::debug!("recovery deferred for {sid}: {reason}");
        }
        self.publish_session(updated);
        self.refresh_attention();
    }

    /// Manually send `continue` immediately to a session in error/recovery state (Web / Feishu button).
    pub async fn recovery_continue_now(
        &self,
        sid: &SessionId,
    ) -> Result<(SessionRecord, DeliveryReport), ApiError> {
        {
            let st = lock(&self.inner.state);
            let s = st
                .sessions
                .get(sid)
                .ok_or_else(|| ApiError::not_found(format!("session {sid}")))?;
            if s.state == SessionState::Ended {
                return Err(ApiError::new(
                    ErrorCode::Conflict,
                    format!("session {sid} has ended"),
                ));
            }
            if s.pane.is_none() {
                return Err(ApiError::new(
                    ErrorCode::Conflict,
                    format!("session {sid} has no terminal pane"),
                ));
            }
        }
        self.on_user_input_recovery(sid);
        let continue_text = self.inner.cfg.recovery.normalized_continue_text();
        let delivery = self
            .dispatch(
                DispatchTarget::Session { id: sid.clone() },
                continue_text,
                Vec::new(),
                Vec::new(),
                true,
            )
            .await?;

        let updated = if matches!(delivery.status, DeliveryStatus::Delivered) {
            let now_ms = id::now_ms();
            let mut st = lock(&self.inner.state);
            let Some(rec) = st.sessions.get_mut(sid) else {
                return Err(ApiError::not_found(format!("session {sid}")));
            };
            if rec.state == SessionState::Error {
                rec.state = SessionState::Working;
                rec.state_since_ms = now_ms;
                rec.last_event_ms = rec.last_event_ms.max(now_ms);
            }
            rec.last_error = None;
            rec.recovery = None;
            if let Some(ref p) = rec.pane {
                if rec.is_local_host() {
                    lock(&self.inner.discovery_cache).invalidate_tail_cache(p);
                }
            }
            rec.clone()
        } else {
            lock(&self.inner.state)
                .sessions
                .get(sid)
                .cloned()
                .ok_or_else(|| ApiError::not_found(format!("session {sid}")))?
        };
        self.mark_dirty();
        self.publish_session(updated.clone());
        self.mirror_tmux_status(&updated);
        self.refresh_attention();
        Ok((updated, delivery))
    }

    /// Cancel a pending auto-`continue` countdown for `sid` without dismissing `last_error`.
    pub fn cancel_session_recovery(&self, sid: &SessionId) -> Result<SessionRecord, ApiError> {
        let info = lock(&self.inner.recovery).cancel_manual(sid);
        let updated = {
            let mut st = lock(&self.inner.state);
            let s = st
                .sessions
                .get_mut(sid)
                .ok_or_else(|| ApiError::not_found(format!("session {sid}")))?;
            if let Some(i) = info {
                s.recovery = Some(i);
            } else if let Some(ref mut cur) = s.recovery {
                cur.status = "cancelled".to_string();
                cur.next_retry_ms = None;
                cur.detail = Some("已取消本轮自动重试".to_string());
            } else {
                return Err(ApiError::new(
                    ErrorCode::Conflict,
                    format!("session {sid} has no pending auto-recovery"),
                ));
            }
            s.clone()
        };
        self.mark_dirty();
        self.publish_session(updated.clone());
        self.refresh_attention();
        Ok(updated)
    }

    pub(crate) fn on_session_ack_recovery(&self, sid: &SessionId) {
        lock(&self.inner.recovery).on_ack_or_user_input(sid);
    }

    pub(crate) fn on_user_input_recovery(&self, sid: &SessionId) {
        lock(&self.inner.recovery).on_ack_or_user_input(sid);
        let clear_updated = {
            let mut st = lock(&self.inner.state);
            let Some(rec) = st.sessions.get_mut(sid) else {
                return;
            };
            if rec.recovery.is_some() {
                rec.recovery = None;
                Some(rec.clone())
            } else {
                None
            }
        };
        if let Some(s) = clear_updated {
            self.mark_dirty();
            self.publish_session(s);
            self.refresh_attention();
        }
    }

    pub(crate) fn on_session_turn_complete_recovery(&self, sid: &SessionId) {
        lock(&self.inner.recovery).on_clean_turn_complete(sid);
    }

    pub(crate) fn on_session_ended_recovery(&self, sid: &SessionId) {
        lock(&self.inner.recovery).remove_session(sid);
    }

    pub(crate) fn on_manual_tail_cleared_recovery(&self, sid: &SessionId) {
        lock(&self.inner.recovery).on_clean_turn_complete(sid);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use starfane_tmux::classify_error_text;

    #[test]
    fn tracker_backoff_circuit_breaker_and_reset_work() {
        let mut tracker = RecoveryTracker::default();
        let cfg = RecoveryConfig::default(); // 8s -> 25s, max_retries = 2, max_retries_per_hour = 6
        let sid = SessionId::new("agy-s1");

        let e1 = classify_error_text(
            AgentKind::Agy,
            "UNAUTHENTICATED (code 401): Request had invalid authentication credentials. Error ID: id-111111",
        )
        .unwrap();
        let d1 = tracker
            .observe(&sid, AgentKind::Agy, e1.clone(), &cfg, 100_000)
            .expect("1st 401 should schedule");
        assert_eq!(
            d1.outcome,
            ObserveOutcome::Scheduled {
                delay_ms: 8_000,
                attempt_next: 1
            }
        );
        assert_eq!(d1.info.status, "scheduled");
        assert_eq!(d1.info.next_retry_ms, Some(108_000));

        // Duplicate poll with same Error ID stays ignored while scheduled.
        assert!(tracker
            .observe(&sid, AgentKind::Agy, e1, &cfg, 103_000)
            .is_none());
        assert!(tracker.collect_due(107_999).is_empty());
        assert_eq!(
            tracker.collect_due(108_000),
            vec![(sid.clone(), "continue".to_string())]
        );

        let retrying1 = tracker.mark_retrying(&sid, 108_000).unwrap();
        assert_eq!(retrying1.attempt, 1);
        assert_eq!(retrying1.status, "retrying");
        tracker.mark_injected_ok(&sid);

        // 2nd distinct 401 within streak -> 25s backoff.
        let e2 = classify_error_text(
            AgentKind::Agy,
            "UNAUTHENTICATED (code 401): Request had invalid authentication credentials. Error ID: id-222222",
        )
        .unwrap();
        let d2 = tracker
            .observe(&sid, AgentKind::Agy, e2, &cfg, 120_000)
            .expect("2nd 401 should schedule");
        assert_eq!(
            d2.outcome,
            ObserveOutcome::Scheduled {
                delay_ms: 25_000,
                attempt_next: 2
            }
        );
        tracker.mark_retrying(&sid, 145_000).unwrap();
        tracker.mark_injected_ok(&sid);

        // 3rd consecutive failure hits max_retries = 2 -> CircuitOpen + suppresses fingerprint.
        let e3 = classify_error_text(
            AgentKind::Agy,
            "UNAUTHENTICATED (code 401): Request had invalid authentication credentials. Error ID: id-333333",
        )
        .unwrap();
        let d3 = tracker
            .observe(&sid, AgentKind::Agy, e3.clone(), &cfg, 160_000)
            .expect("3rd 401 opens circuit");
        assert_eq!(d3.outcome, ObserveOutcome::CircuitOpen);
        assert_eq!(d3.info.status, "circuit_open");
        assert!(tracker
            .observe(&sid, AgentKind::Agy, e3, &cfg, 165_000)
            .is_none());

        // Clean TurnComplete resets consecutive_attempts so subsequent recovery starts fresh at 8s.
        tracker.on_clean_turn_complete(&sid);
        let e4 = classify_error_text(
            AgentKind::Agy,
            "UNAUTHENTICATED (code 401): Request had invalid authentication credentials. Error ID: id-444444",
        )
        .unwrap();
        let d4 = tracker
            .observe(&sid, AgentKind::Agy, e4, &cfg, 200_000)
            .expect("fresh failure after TurnComplete");
        assert_eq!(
            d4.outcome,
            ObserveOutcome::Scheduled {
                delay_ms: 8_000,
                attempt_next: 1
            }
        );
    }

    #[test]
    fn non_unique_hash_errors_still_reach_second_attempt_and_circuit_break() {
        let mut tracker = RecoveryTracker::default();
        let cfg = RecoveryConfig::default();
        let sid = SessionId::new("codex-s1");

        let disc = classify_error_text(
            AgentKind::Codex,
            "■ stream disconnected before completion: error sending request",
        )
        .unwrap();
        assert!(!disc.has_unique_id);

        let d1 = tracker
            .observe(&sid, AgentKind::Codex, disc.clone(), &cfg, 10_000)
            .unwrap();
        assert_eq!(
            d1.outcome,
            ObserveOutcome::Scheduled {
                delay_ms: 8_000,
                attempt_next: 1
            }
        );
        tracker.mark_retrying(&sid, 18_000).unwrap();
        tracker.mark_injected_ok(&sid);

        // Within 4s settle window -> suppressed.
        assert!(tracker
            .observe(&sid, AgentKind::Codex, disc.clone(), &cfg, 20_000)
            .is_none());

        // Past settle window -> schedules Attempt #2 cleanly even with same message text.
        let d2 = tracker
            .observe(&sid, AgentKind::Codex, disc.clone(), &cfg, 25_000)
            .unwrap();
        assert_eq!(
            d2.outcome,
            ObserveOutcome::Scheduled {
                delay_ms: 25_000,
                attempt_next: 2
            }
        );
        tracker.mark_retrying(&sid, 50_000).unwrap();
        tracker.mark_injected_ok(&sid);

        // Next failure after 2 attempts -> CircuitOpen and suppressed.
        let d3 = tracker
            .observe(&sid, AgentKind::Codex, disc.clone(), &cfg, 60_000)
            .unwrap();
        assert_eq!(d3.outcome, ObserveOutcome::CircuitOpen);
        assert!(tracker
            .observe(&sid, AgentKind::Codex, disc, &cfg, 70_000)
            .is_none());
    }

    #[test]
    fn hourly_budget_permanent_errors_ack_and_deferrals_work() {
        let mut tracker = RecoveryTracker::default();
        let cfg = RecoveryConfig {
            max_retries_per_hour: 2,
            ..RecoveryConfig::default()
        };
        let sid = SessionId::new("claude-s1");

        // 1. Burn hourly budget = 2 across two TurnComplete cycles inside 1 hour.
        for cycle in 0..2u64 {
            let base = 10_000 + cycle * 100_000;
            let err = classify_error_text(
                AgentKind::Claude,
                &format!("API Error: 429 rate_limit_error request_id: req_{cycle}_12345"),
            )
            .unwrap();
            assert!(matches!(
                tracker
                    .observe(&sid, AgentKind::Claude, err, &cfg, base)
                    .unwrap()
                    .outcome,
                ObserveOutcome::Scheduled { .. }
            ));
            tracker.mark_retrying(&sid, base + 8_000).unwrap();
            tracker.mark_injected_ok(&sid);
            tracker.on_clean_turn_complete(&sid);
        }
        let third = classify_error_text(
            AgentKind::Claude,
            "API Error: 429 rate_limit_error request_id: req_2_12345",
        )
        .unwrap();
        assert_eq!(
            tracker
                .observe(&sid, AgentKind::Claude, third, &cfg, 300_000)
                .unwrap()
                .outcome,
            ObserveOutcome::CircuitOpen
        );

        // 2. Permanent non-retryable error -> ManualOnly + suppressed.
        let perm_sid = SessionId::new("claude-perm");
        let perm = classify_error_text(
            AgentKind::Claude,
            "API Error: 401 invalid_api_key: check settings",
        )
        .unwrap();
        assert_eq!(
            tracker
                .observe(&perm_sid, AgentKind::Claude, perm.clone(), &cfg, 10_000)
                .unwrap()
                .outcome,
            ObserveOutcome::ManualOnly
        );
        assert!(tracker
            .observe(&perm_sid, AgentKind::Claude, perm, &cfg, 20_000)
            .is_none());

        // 3. Ack suppresses same Error ID; Gate deferrals work up to 3x then cancel.
        let g_sid = SessionId::new("agy-gate");
        let e = classify_error_text(
            AgentKind::Agy,
            "UNAUTHENTICATED (code 401): Request had invalid authentication credentials. Error ID: id-999999",
        )
        .unwrap();
        tracker
            .observe(&g_sid, AgentKind::Agy, e.clone(), &cfg, 10_000)
            .unwrap();
        for n in 1..=3u64 {
            let (cancelled, info) = tracker
                .defer_or_cancel(&g_sid, true, "client active", 18_000 + n * 5_000)
                .unwrap();
            assert!(!cancelled);
            assert_eq!(info.status, "scheduled");
        }
        // 4th defer cancels + suppresses.
        let (cancelled, info) = tracker
            .defer_or_cancel(&g_sid, true, "client active", 40_000)
            .unwrap();
        assert!(cancelled);
        assert_eq!(info.status, "cancelled");
        assert!(tracker
            .observe(&g_sid, AgentKind::Agy, e, &cfg, 45_000)
            .is_none());

        // 4. AGY transient MODEL_PLACEHOLDER_* schedules auto-retry; non-placeholder model/context error -> ManualOnly.
        let ph_sid = SessionId::new("agy-placeholder");
        let ph_err = classify_error_text(
            AgentKind::Agy,
            "⚠ failed to construct executor: unknown model key MODEL_PLACEHOLDER_M427: model not found\nError ID: 8a970ad4-ed27-4d92-acd5-b4e0fd900263-6520",
        )
        .unwrap();
        let ph_dec = tracker
            .observe(&ph_sid, AgentKind::Agy, ph_err, &cfg, 50_000)
            .unwrap();
        assert_eq!(
            ph_dec.outcome,
            ObserveOutcome::Scheduled {
                delay_ms: 8_000,
                attempt_next: 1
            }
        );

        let cli_sid = SessionId::new("agy-bad-model");
        let bad_model = classify_error_text(
            AgentKind::Agy,
            "⚠ failed to construct executor: unknown model key bogus-model: model not found",
        )
        .unwrap();
        let bad_dec = tracker
            .observe(&cli_sid, AgentKind::Agy, bad_model, &cfg, 60_000)
            .unwrap();
        assert_eq!(bad_dec.outcome, ObserveOutcome::ManualOnly);
        assert_eq!(
            bad_dec.info.detail.as_deref(),
            Some("检测到非瞬时 CLI / 模型或上下文错误，请人工排查后继续")
        );

        let ctx_sid = SessionId::new("agy-ctx");
        let ctx_err = classify_error_text(
            AgentKind::Agy,
            "API Error: context_length_exceeded: maximum context length reached",
        )
        .unwrap();
        let ctx_dec = tracker
            .observe(&ctx_sid, AgentKind::Agy, ctx_err, &cfg, 70_000)
            .unwrap();
        assert_eq!(ctx_dec.outcome, ObserveOutcome::ManualOnly);
        assert_eq!(
            ctx_dec.info.detail.as_deref(),
            Some("检测到非瞬时 CLI / 模型或上下文错误，请人工排查后继续")
        );
    }
}
