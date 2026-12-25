//! Notification router: tmux status mirroring, focus-aware suppression,
//! escalation and away digests (architecture §8).

use super::transcript::{load_session_transcript, strip_codex_internal_tags, TranscriptRole};
use super::{lock, util, Core};
use crate::notice::{Notice, NoticeKind, SessionReplyTarget};
use serde::Serialize;
use starfane_proto::*;
use std::time::Duration;

/// Soft character budget for the last assistant turn embedded in a Feishu session card.
/// Large enough to carry full long outputs into Feishu `doc` / `attachment` / paged overflow modes.
const MAX_FEISHU_OUTPUT_CHARS: usize = 120_000;
/// Maximum number of ready away `TurnComplete` sessions delivered as individual replyable cards
/// per flush window before older overflow sessions collapse into a summary card.
const MAX_AWAY_INDIVIDUAL_NOTICES: usize = 6;
/// Cross-session content fingerprint deduplication window (30 seconds) to guarantee that
/// even if two events fire for the same turn, Feishu receives at most one card.
const NOTICE_CONTENT_DEDUP_MS: u64 = 30_000;
/// Maximum number of entries retained in Web read-receipt / presence maps before pruning.
const MAX_WEB_TRACKING_ENTRIES: usize = 256;
/// Maximum number of unread Feishu turn-complete items retained in the Inbox escalation list.
const MAX_FEISHU_UNREAD_INBOX_ITEMS: usize = 64;

#[derive(Debug, Clone, Serialize)]
pub struct MarkSessionSeenOutcome {
    pub ok: bool,
    pub seen_state_since_ms: Option<u64>,
    pub suppressed_pending: bool,
    pub watching: bool,
}

/// Compute cross-session content dedup key: `(agent, normalized_cwd, pane_or_empty, kind, normalized_prefix_120)`.
pub(crate) fn notice_content_fingerprint(
    agent: AgentKind,
    cwd: Option<&str>,
    pane: Option<&PaneId>,
    kind: NoticeKind,
    body_md: &str,
) -> (AgentKind, String, String, NoticeKind, String) {
    let norm_cwd = cwd.unwrap_or("").trim().trim_end_matches('/').to_string();
    let norm_pane = pane.map(|p| p.0.clone()).unwrap_or_default();
    // Compare the semantic output portion when present so differing window/pane headers
    // (e.g. split `tmux-%16` vs real UUID session) produce the exact same fingerprint.
    let semantic = body_md
        .split_once("\n**最后一轮输出**：\n")
        .map(|(_, tail)| tail)
        .unwrap_or(body_md);
    let cleaned = strip_codex_internal_tags(semantic);
    let norm_prefix: String = cleaned
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(120)
        .collect();
    (agent, norm_cwd, norm_pane, kind, norm_prefix)
}

impl Core {
    /// Called for every applied hook event.
    pub(crate) async fn on_session_event(
        &self,
        session: &SessionRecord,
        ev: &NormalizedEvent,
        stage: Option<StageRef>,
        is_sub: bool,
    ) {
        let is_sub = is_sub || session.is_subagent || ev.subagent_id.is_some();
        if !session.is_subagent && (!is_sub || ev.kind == EventKind::NeedsPermission) {
            self.mirror_tmux_status(session);
        }
        // Pipeline bookkeeping (blocked / resumed / idle pokes).
        if let Some(stage) = &stage {
            if !is_sub || ev.kind == EventKind::NeedsPermission {
                self.on_stage_session_event(stage, session, ev.kind).await;
            }
        }
        if !is_sub && matches!(ev.kind, EventKind::TurnComplete | EventKind::Interrupted) {
            self.poke_pending_inbox(&session.session_id).await;
        }

        let notice_kind = match ev.kind {
            EventKind::NeedsPermission | EventKind::NeedsInput => NoticeKind::Blocked,
            EventKind::Error => NoticeKind::Error,
            EventKind::TurnComplete => NoticeKind::TurnComplete,
            _ => return,
        };
        // Local heuristic tail-hash transitions (`tmux_idle_heuristic` on local `discovered_only` panes)
        // come from terminal redraws, CLI auto-updates, or window resizes — never push Feishu completion
        // cards locally where exact hooks exist. Zero-install remote SSH hosts (`!is_local_host()`)
        // rely on heuristic completion detection and are gated by `NotifyOwnership::Hub` in `Core::notify`.
        if notice_kind == NoticeKind::TurnComplete
            && session.is_local_host()
            && (ev.confidence == Confidence::Heuristic
                || session.discovered_only
                || ev.native_event == "tmux_idle_heuristic")
        {
            return;
        }
        // Skip stale wall-clock events replayed from offline spool (> 5 minutes old).
        if ev.ts_ms >= 1_700_000_000_000 && id::now_ms().saturating_sub(ev.ts_ms) > 300_000 {
            log::debug!("feishu: skipping stale event {} (age > 5m)", ev.id);
            return;
        }
        if session.is_subagent || (is_sub && ev.kind != EventKind::NeedsPermission) {
            return; // subagent noise (including AGY folded subagent errors) stays in the Web timeline only
        }
        // Pipeline sessions report milestones through the engine instead.
        if notice_kind == NoticeKind::TurnComplete && stage.is_some() {
            return;
        }
        let is_reply_waiter =
            notice_kind == NoticeKind::TurnComplete && self.has_feishu_reply_waiter(session);
        let is_p2p_fallback = self.is_p2p_fallback_session(session);
        // Non-tmux / paneless background sessions (e.g. Codex.app / DeepSeek Harness.app Desktop
        // threads or standalone non-tmux CLI runs) stay quiet unless explicitly bound to a
        // pipeline stage, Feishu reply waiter, or P2P fallback binding.
        if super::state::is_non_tmux_background_session(session)
            && stage.is_none()
            && session.stage.is_none()
            && !is_p2p_fallback
            && !is_reply_waiter
        {
            return;
        }
        // Agent-launched sessions (`auto_spawned` / `starfane-sessions`) stay quiet on routine
        // turn completions while still escalating explicit human blocks/errors and Feishu replies.
        if notice_kind == NoticeKind::TurnComplete
            && !is_p2p_fallback
            && !is_reply_waiter
            && self.is_session_auto_spawned(session)
        {
            return;
        }
        if notice_kind == NoticeKind::TurnComplete && !is_p2p_fallback && !is_reply_waiter {
            self.record_turn_unread_to_inbox(session);
        }
        let bypass_throttle = is_p2p_fallback || is_reply_waiter;
        if !bypass_throttle && self.in_cooldown(&session.session_id, ev.kind) {
            return;
        }
        if !is_p2p_fallback
            && ((notice_kind == NoticeKind::TurnComplete && !is_reply_waiter)
                || notice_kind == NoticeKind::Error)
            && self.is_turn_web_seen(&session.session_id, session.state_since_ms)
        {
            return;
        }
        let last_output = self.resolve_last_output_for_notice(session, ev).await;
        let mut notice = build_notice_with_output(notice_kind, session, ev, last_output.as_deref());
        if notice_kind == NoticeKind::Blocked {
            if let Some(pane) = session.pane.as_ref() {
                match self
                    .capture_pane(
                        pane,
                        starfane_tmux::CaptureRequest {
                            lines: 45,
                            before_line: None,
                            all: false,
                        },
                    )
                    .await
                {
                    Ok(preview) => {
                        notice.interactive_prompt =
                            starfane_tmux::parse_interactive_prompt(session.agent, &preview.text);
                    }
                    Err(err) => {
                        log::debug!(
                            "feishu: capture_pane for blocked notice {} ({pane}) failed: {err}",
                            session.session_id
                        );
                    }
                }
            }
        }
        if let Some(ref mut rt) = notice.reply_session {
            if let Some(hid) = rt.host_id.as_deref() {
                rt.host_display_name = Some(self.host_display_name_for(hid));
            }
        }
        if self.is_p2p_fallback_session(session) {
            if let Some(binding) = self.feishu_p2p_fallback() {
                notice.target_chat_override = Some(binding.chat_id);
                self.mark_notified(&session.session_id, ev.kind);
                if self.claim_notice_content_slot(session, &notice, id::now_ms()) {
                    self.notify(notice);
                }
                return;
            }
        }
        match notice_kind {
            NoticeKind::TurnComplete => {
                if self.take_feishu_reply_waiter(session) {
                    self.mark_notified(&session.session_id, ev.kind);
                    if self.claim_notice_content_slot(session, &notice, id::now_ms()) {
                        self.notify(notice);
                    }
                } else {
                    if self.is_turn_web_seen(&session.session_id, session.state_since_ms) {
                        return;
                    }
                    let delay = self.inner.cfg.notify.away_digest_after_secs;
                    self.enqueue_away_turn_complete(session.clone(), notice, delay);
                }
            }
            _ => {
                if notice_kind == NoticeKind::Error
                    && self.is_turn_web_seen(&session.session_id, session.state_since_ms)
                {
                    return;
                }
                if self.user_watching(session).await {
                    let delay = self.inner.cfg.notify.escalate_after_secs;
                    self.schedule_if_unchanged(session.clone(), notice, delay);
                } else {
                    self.mark_notified(&session.session_id, ev.kind);
                    if self.claim_notice_content_slot(session, &notice, id::now_ms()) {
                        self.notify(notice);
                    }
                }
            }
        }
    }

    /// Notify human (Feishu / configured notifiers) about a transient-error recovery schedule,
    /// non-retryable auth/quota failure, or circuit-breaker escalation.
    pub(crate) async fn notify_recovery_alert(
        &self,
        session: &SessionRecord,
        ev: &NormalizedEvent,
        detail_note: Option<&str>,
        bypass_cooldown: bool,
    ) {
        if session.is_subagent {
            return;
        }
        if super::state::is_non_tmux_background_session(session)
            && session.stage.is_none()
            && !self.is_p2p_fallback_session(session)
        {
            return;
        }
        if !bypass_cooldown && self.in_cooldown(&session.session_id, EventKind::Error) {
            return;
        }
        if !bypass_cooldown
            && !self.is_p2p_fallback_session(session)
            && self.is_turn_web_seen(&session.session_id, session.state_since_ms)
        {
            return;
        }
        let last_output = self.resolve_last_output_for_notice(session, ev).await;
        let mut notice =
            build_notice_with_output(NoticeKind::Error, session, ev, last_output.as_deref());
        if let Some(note) = detail_note.map(str::trim).filter(|s| !s.is_empty()) {
            let line = format!("**容错策略**：{}\n", util::sanitize_line(note, 200));
            if let Some(pos) = notice.body_md.find("\n**最后一轮输出**：\n") {
                notice.body_md.insert_str(pos + 1, &line);
            } else {
                notice.body_md.push_str(&line);
            }
        }
        if let Some(ref mut rt) = notice.reply_session {
            if let Some(hid) = rt.host_id.as_deref() {
                rt.host_display_name = Some(self.host_display_name_for(hid));
            }
        }
        if self.is_p2p_fallback_session(session) {
            if let Some(binding) = self.feishu_p2p_fallback() {
                notice.target_chat_override = Some(binding.chat_id);
                self.mark_notified(&session.session_id, EventKind::Error);
                self.notify(notice);
                return;
            }
        }
        if !bypass_cooldown && self.user_watching(session).await {
            let delay = self.inner.cfg.notify.escalate_after_secs;
            self.schedule_if_unchanged(session.clone(), notice, delay);
            return;
        }
        self.mark_notified(&session.session_id, EventKind::Error);
        if bypass_cooldown || self.claim_notice_content_slot(session, &notice, id::now_ms()) {
            self.notify(notice);
        }
    }

    fn in_cooldown(&self, session: &SessionId, kind: EventKind) -> bool {
        let cooldown_ms = self.inner.cfg.notify.cooldown_secs * 1000;
        let st = lock(&self.inner.state);
        st.cooldown
            .get(&(session.clone(), kind))
            .is_some_and(|t| id::now_ms().saturating_sub(*t) < cooldown_ms)
    }

    fn mark_notified(&self, session: &SessionId, kind: EventKind) {
        lock(&self.inner.state)
            .cooldown
            .insert((session.clone(), kind), id::now_ms());
    }

    /// Return `true` and record the content fingerprint if no identical notice was sent
    /// within the last 30 seconds across any session for the same `(agent, cwd, kind)`.
    pub(crate) fn claim_notice_content_slot(
        &self,
        session: &SessionRecord,
        notice: &Notice,
        now_ms: u64,
    ) -> bool {
        let key = notice_content_fingerprint(
            session.agent,
            session.cwd.as_deref().or(session.git_root.as_deref()),
            session.pane.as_ref(),
            notice.kind,
            &notice.body_md,
        );
        let mut st = lock(&self.inner.state);
        if st.notice_fingerprints.len() > 64 {
            st.notice_fingerprints
                .retain(|_, ts| now_ms.saturating_sub(*ts) < NOTICE_CONTENT_DEDUP_MS);
        }
        // Suppress when same pane repeats OR either side lacked a pane (split tmux-%N vs hook);
        // keep two distinct live panes (e.g. %16 vs %17) in the same cwd independent.
        let duplicate = st.notice_fingerprints.iter().any(|(k, &prev)| {
            k.0 == key.0
                && k.1 == key.1
                && k.3 == key.3
                && k.4 == key.4
                && (k.2 == key.2 || k.2.is_empty() || key.2.is_empty())
                && now_ms.saturating_sub(prev) < NOTICE_CONTENT_DEDUP_MS
        });
        if duplicate {
            log::debug!(
                "feishu: suppressed duplicate notice {} within 30s content window",
                notice.key
            );
            return false;
        }
        st.notice_fingerprints.insert(key, now_ms);
        true
    }

    /// Record a foreground Web UI read receipt (`web_seen_turns`) and/or active-watching heartbeat
    /// (`web_presence`) for `session_id`, suppressing any matching pending `away_digest` item.
    pub fn mark_session_seen(
        &self,
        session_id: &SessionId,
        seen_state_since_ms: Option<u64>,
        watching: bool,
    ) -> Result<MarkSessionSeenOutcome, ApiError> {
        self.mark_session_seen_at(session_id, seen_state_since_ms, watching, id::now_ms())
    }

    pub(crate) fn mark_session_seen_at(
        &self,
        session_id: &SessionId,
        seen_state_since_ms: Option<u64>,
        watching: bool,
        now_ms: u64,
    ) -> Result<MarkSessionSeenOutcome, ApiError> {
        let mut st = lock(&self.inner.state);
        let cur = st
            .sessions
            .get(session_id)
            .cloned()
            .ok_or_else(|| ApiError::not_found(format!("session {session_id}")))?;

        if st.web_presence.len() > MAX_WEB_TRACKING_ENTRIES {
            let max_age_ms = self
                .inner
                .cfg
                .notify
                .watch_window_secs
                .saturating_mul(2)
                .saturating_mul(1000);
            st.web_presence
                .retain(|_, ts| now_ms.saturating_sub(*ts) <= max_age_ms);
        }
        if st.web_seen_turns.len() > MAX_WEB_TRACKING_ENTRIES {
            let state = &mut *st;
            let sessions = &state.sessions;
            state.web_seen_turns.retain(|sid, _| {
                sessions
                    .get(sid)
                    .is_some_and(|s| s.state != SessionState::Ended)
            });
        }

        if watching {
            st.web_presence.insert(session_id.clone(), now_ms);
        }

        let mut suppressed_pending = false;
        let mut web_seen_advanced = false;
        let mut cleared_unread = false;
        // CRITICAL INVARIANT: Blocking prompts (`NeedsPermission` / `NeedsInput`) only refresh
        // `web_presence`, never `web_seen_turns`, so glancing without acting still escalates.
        if !matches!(
            cur.state,
            SessionState::NeedsPermission | SessionState::NeedsInput
        ) && (seen_state_since_ms.is_some()
            || matches!(cur.state, SessionState::Idle | SessionState::Error))
        {
            let target_ms = seen_state_since_ms.unwrap_or(cur.state_since_ms);
            if target_ms > 0 {
                let entry = st.web_seen_turns.entry(session_id.clone()).or_insert(0);
                if target_ms > *entry {
                    *entry = target_ms;
                    web_seen_advanced = true;
                }
                if st
                    .pending_away_notices
                    .get(session_id)
                    .is_some_and(|item| item.session.state_since_ms <= target_ms)
                {
                    st.pending_away_notices.remove(session_id);
                    suppressed_pending = true;
                    if st.pending_away_notices.is_empty() && st.away_digest_wake_ms.take().is_some()
                    {
                        st.away_digest_gen = st.away_digest_gen.wrapping_add(1);
                    }
                }
                let before_unread = st.feishu_unread_inbox.len();
                st.feishu_unread_inbox.retain(|item| {
                    !(item.session_id == *session_id && item.state_since_ms <= target_ms)
                });
                if st.feishu_unread_inbox.len() != before_unread {
                    suppressed_pending = true;
                    cleared_unread = true;
                }
            }
        }

        let seen_state_since_ms = st.web_seen_turns.get(session_id).copied();
        drop(st);
        if cleared_unread {
            self.mark_dirty();
        }
        if cleared_unread || web_seen_advanced {
            self.refresh_attention();
        }
        Ok(MarkSessionSeenOutcome {
            ok: true,
            seen_state_since_ms,
            suppressed_pending,
            watching,
        })
    }

    /// Configured delay in seconds before checking whether a Feishu turn-complete notice is still unread.
    pub fn feishu_unread_to_inbox_after_secs(&self) -> u64 {
        self.inner.cfg.notify.feishu_unread_to_inbox_after_secs
    }

    /// Current `state_since_ms` timestamp for `session_id`, if present in state.
    pub fn session_state_since_ms(&self, session_id: &SessionId) -> Option<u64> {
        lock(&self.inner.state)
            .sessions
            .get(session_id)
            .map(|s| s.state_since_ms)
    }

    /// Fast pre-check before querying Feishu read receipts: returns `true` only when `session_id`
    /// is still in `Idle | Error` on the exact same `state_since_ms` turn, not yet seen in Web,
    /// and the user is not actively watching the session.
    pub async fn should_check_feishu_unread(
        &self,
        session_id: &SessionId,
        state_since_ms: u64,
    ) -> bool {
        if state_since_ms == 0 {
            return false;
        }
        let cur = {
            let st = lock(&self.inner.state);
            let Some(cur) = st.sessions.get(session_id) else {
                return false;
            };
            if cur.is_subagent
                || !matches!(cur.state, SessionState::Idle | SessionState::Error)
                || cur.state_since_ms != state_since_ms
            {
                return false;
            }
            cur.clone()
        };
        if self.is_turn_web_seen(session_id, state_since_ms) {
            return false;
        }
        !self.user_watching(&cur).await
    }

    /// Persist an unread Feishu turn-complete alert in the Web Inbox (`feishu_unread_inbox`)
    /// after re-verifying session state, turn timestamp, and Web read-receipt invariants under lock.
    pub fn escalate_feishu_unread_to_inbox(
        &self,
        session_id: &SessionId,
        state_since_ms: u64,
        message_id: &str,
        sent_ms: u64,
        title_hint: Option<String>,
    ) -> bool {
        if state_since_ms == 0 {
            return false;
        }
        let clean_title = title_hint
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        {
            let mut st = lock(&self.inner.state);
            let Some(cur) = st.sessions.get(session_id) else {
                return false;
            };
            if cur.is_subagent
                || !matches!(cur.state, SessionState::Idle | SessionState::Error)
                || cur.state_since_ms != state_since_ms
            {
                return false;
            }
            if st.web_seen_turns.get(session_id).copied().unwrap_or(0) >= state_since_ms {
                return false;
            }
            st.feishu_unread_inbox
                .retain(|item| item.session_id != *session_id);
            while st.feishu_unread_inbox.len() >= MAX_FEISHU_UNREAD_INBOX_ITEMS {
                if let Some((oldest_idx, _)) = st
                    .feishu_unread_inbox
                    .iter()
                    .enumerate()
                    .min_by_key(|(idx, item)| (item.escalated_ms, *idx))
                {
                    st.feishu_unread_inbox.remove(oldest_idx);
                } else {
                    break;
                }
            }
            st.feishu_unread_inbox
                .push(super::state::FeishuUnreadInboxItem {
                    session_id: session_id.clone(),
                    state_since_ms,
                    message_id: message_id.to_string(),
                    title: clean_title,
                    sent_ms,
                    escalated_ms: id::now_ms(),
                });
        }
        self.mark_dirty();
        self.refresh_attention();
        true
    }

    /// Immediately surface a newly completed, unread interactive turn in the Web Inbox
    /// (`attention::TURN_UNREAD`) before Feishu's away-digest delay (`away_digest_after_secs`).
    ///
    /// Shares the `feishu_unread_inbox` lifecycle (with empty `message_id`) so reading the turn
    /// on Web clears both the Inbox entry and the pending Feishu away timer, while leaving it
    /// unread for 10 minutes smoothly pushes to Feishu without creating duplicate Inbox cards.
    pub(crate) fn record_turn_unread_to_inbox(&self, session: &SessionRecord) -> bool {
        let state_since_ms = session.state_since_ms;
        if state_since_ms == 0 {
            return false;
        }
        {
            let mut st = lock(&self.inner.state);
            let Some(cur) = st.sessions.get(&session.session_id) else {
                return false;
            };
            if cur.is_subagent
                || cur.state != SessionState::Idle
                || cur.state_since_ms != state_since_ms
            {
                return false;
            }
            if st.is_session_auto_spawned(cur)
                || (super::state::is_non_tmux_background_session(cur) && cur.stage.is_none())
                || st.is_p2p_fallback_session(cur)
            {
                return false;
            }
            if st
                .web_seen_turns
                .get(&session.session_id)
                .copied()
                .unwrap_or(0)
                >= state_since_ms
            {
                return false;
            }
            if st.feishu_unread_inbox.iter().any(|item| {
                item.session_id == session.session_id && item.state_since_ms == state_since_ms
            }) {
                return false;
            }
            st.feishu_unread_inbox
                .retain(|item| item.session_id != session.session_id);
            while st.feishu_unread_inbox.len() >= MAX_FEISHU_UNREAD_INBOX_ITEMS {
                if let Some((oldest_idx, _)) = st
                    .feishu_unread_inbox
                    .iter()
                    .enumerate()
                    .min_by_key(|(idx, item)| (item.escalated_ms, *idx))
                {
                    st.feishu_unread_inbox.remove(oldest_idx);
                } else {
                    break;
                }
            }
            st.feishu_unread_inbox
                .push(super::state::FeishuUnreadInboxItem {
                    session_id: session.session_id.clone(),
                    state_since_ms,
                    message_id: String::new(),
                    title: None,
                    sent_ms: state_since_ms,
                    escalated_ms: id::now_ms(),
                });
        }
        self.mark_dirty();
        self.refresh_attention();
        true
    }

    /// Clear any unread Inbox alert for `session_id` up to `state_since_ms` once Feishu confirms
    /// the recipient has read the pushed reply card.
    pub fn clear_feishu_unread_for_turn(
        &self,
        session_id: &SessionId,
        state_since_ms: u64,
    ) -> bool {
        if state_since_ms == 0 {
            return false;
        }
        let (removed, seen_advanced) = {
            let mut st = lock(&self.inner.state);
            let before = st.feishu_unread_inbox.len();
            st.feishu_unread_inbox.retain(|item| {
                !(item.session_id == *session_id && item.state_since_ms <= state_since_ms)
            });
            let removed = st.feishu_unread_inbox.len() != before;
            let entry = st.web_seen_turns.entry(session_id.clone()).or_insert(0);
            let seen_advanced = if state_since_ms > *entry {
                *entry = state_since_ms;
                true
            } else {
                false
            };
            (removed, seen_advanced)
        };
        if removed {
            self.mark_dirty();
        }
        if removed || seen_advanced {
            self.refresh_attention();
        }
        removed
    }

    /// Clear any escalated unread Feishu Inbox alert for `session_id` (e.g. after Feishu interaction).
    pub fn clear_feishu_unread(&self, session_id: &SessionId) -> bool {
        let removed = {
            let mut st = lock(&self.inner.state);
            super::remove_feishu_unread_for_session(&mut st, session_id)
        };
        if removed {
            self.mark_dirty();
            self.refresh_attention();
        }
        removed
    }

    /// Dismiss all escalated unread Feishu Inbox alerts, advancing `web_seen_turns` and clearing
    /// matching `pending_away_notices` so dismissed turns never re-escalate.
    pub fn dismiss_all_feishu_unread(&self) -> usize {
        let count = {
            let mut st = lock(&self.inner.state);
            let drained = std::mem::take(&mut st.feishu_unread_inbox);
            let count = drained.len();
            for item in &drained {
                if item.state_since_ms > 0 {
                    let entry = st
                        .web_seen_turns
                        .entry(item.session_id.clone())
                        .or_insert(0);
                    *entry = (*entry).max(item.state_since_ms);
                    if st
                        .pending_away_notices
                        .get(&item.session_id)
                        .is_some_and(|pending| {
                            pending.session.state_since_ms <= item.state_since_ms
                        })
                    {
                        st.pending_away_notices.remove(&item.session_id);
                    }
                }
            }
            if st.pending_away_notices.is_empty() && st.away_digest_wake_ms.take().is_some() {
                st.away_digest_gen = st.away_digest_gen.wrapping_add(1);
            }
            count
        };
        if count > 0 {
            self.mark_dirty();
        }
        self.refresh_attention();
        count
    }

    pub(crate) fn is_web_watching(&self, session_id: &SessionId, now_ms: u64) -> bool {
        let window_ms = self.inner.cfg.notify.watch_window_secs.saturating_mul(1000);
        if window_ms == 0 {
            return false;
        }
        lock(&self.inner.state)
            .web_presence
            .get(session_id)
            .is_some_and(|ts| now_ms.saturating_sub(*ts) <= window_ms)
    }

    pub(crate) fn is_turn_web_seen(&self, session_id: &SessionId, state_since_ms: u64) -> bool {
        if state_since_ms == 0 {
            return false;
        }
        lock(&self.inner.state)
            .web_seen_turns
            .get(session_id)
            .copied()
            .is_some_and(|seen| seen >= state_since_ms)
    }

    /// Deterministically enqueue a `TurnComplete` notice with an independent per-session deadline
    /// (`now_ms + delay_secs * 1000`), returning `Some((delay_wait_ms, wake_gen))` when a new or
    /// earlier wake timer must be armed.
    pub(crate) fn enqueue_away_turn_complete_at(
        &self,
        session: SessionRecord,
        notice: Notice,
        now_ms: u64,
        delay_secs: u64,
    ) -> Option<(u64, u64)> {
        if session.is_subagent {
            return None;
        }
        let mut st = lock(&self.inner.state);
        if (st.is_session_auto_spawned(&session)
            || (super::state::is_non_tmux_background_session(&session) && session.stage.is_none()))
            && !st.is_p2p_fallback_session(&session)
        {
            return None;
        }
        if session.state_since_ms > 0
            && st
                .web_seen_turns
                .get(&session.session_id)
                .copied()
                .unwrap_or(0)
                >= session.state_since_ms
        {
            return None;
        }
        let due_ms = now_ms.saturating_add(delay_secs.saturating_mul(1000));
        st.pending_away_notices.insert(
            session.session_id.clone(),
            super::state::PendingAwayItem {
                session,
                notice,
                due_ms,
            },
        );
        let earliest = st.pending_away_notices.values().map(|v| v.due_ms).min()?;
        if st.away_digest_wake_ms.is_none_or(|cur| earliest < cur) {
            st.away_digest_gen = st.away_digest_gen.wrapping_add(1);
            st.away_digest_wake_ms = Some(earliest);
            Some((earliest.saturating_sub(now_ms), st.away_digest_gen))
        } else {
            None
        }
    }

    fn spawn_away_digest_timer(&self, wait_ms: u64, wake_gen: u64) {
        let core = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(wait_ms)).await;
            core.flush_due_away_digest(wake_gen).await;
        });
    }

    /// Enqueue a `TurnComplete` notice into the coalesced away-digest buffer and arm a single
    /// earliest-deadline wake timer so each session tracks its own independent deadline.
    pub(crate) fn enqueue_away_turn_complete(
        &self,
        session: SessionRecord,
        notice: Notice,
        delay_secs: u64,
    ) {
        if let Some((wait_ms, wake_gen)) =
            self.enqueue_away_turn_complete_at(session, notice, id::now_ms(), delay_secs)
        {
            self.spawn_away_digest_timer(wait_ms, wake_gen);
        }
    }

    pub(crate) async fn flush_due_away_digest(&self, expected_gen: u64) {
        {
            let st = lock(&self.inner.state);
            if st.away_digest_gen != expected_gen {
                return;
            }
        }
        Box::pin(self.flush_away_digest_at(id::now_ms(), false)).await;
    }

    /// Flush all queued away `TurnComplete` notices immediately (used by tests).
    #[cfg(test)]
    pub(crate) async fn flush_away_digest(&self) {
        self.flush_away_digest_at(id::now_ms(), true).await;
    }

    /// Flush queued away `TurnComplete` notices due by `now_ms` (or all queued notices when
    /// `force_all == true`): drop watched, web-seen, or superseded ones, deliver individual
    /// replyable cards when `ready.len() <= MAX_AWAY_INDIVIDUAL_NOTICES` (else collapse older
    /// overflow into one summary card), and re-arm the wake timer if later-due items remain.
    pub(crate) async fn flush_away_digest_at(&self, now_ms: u64, force_all: bool) {
        let (pending, rearm) = {
            let mut st = lock(&self.inner.state);
            let pending = if force_all {
                std::mem::take(&mut st.pending_away_notices)
            } else {
                let due_keys: Vec<SessionId> = st
                    .pending_away_notices
                    .iter()
                    .filter(|(_, item)| item.due_ms <= now_ms)
                    .map(|(sid, _)| sid.clone())
                    .collect();
                let mut due = std::collections::BTreeMap::new();
                for sid in due_keys {
                    if let Some(item) = st.pending_away_notices.remove(&sid) {
                        due.insert(sid, item);
                    }
                }
                due
            };
            if st.away_digest_wake_ms.take().is_some() && force_all {
                st.away_digest_gen = st.away_digest_gen.wrapping_add(1);
            }
            let rearm = if let Some(next_due_ms) =
                st.pending_away_notices.values().map(|v| v.due_ms).min()
            {
                st.away_digest_gen = st.away_digest_gen.wrapping_add(1);
                st.away_digest_wake_ms = Some(next_due_ms);
                Some((next_due_ms.saturating_sub(now_ms), st.away_digest_gen))
            } else {
                None
            };
            (pending, rearm)
        };
        if let Some((wait_ms, wake_gen)) = rearm {
            self.spawn_away_digest_timer(wait_ms, wake_gen);
        }
        if pending.is_empty() {
            return;
        }
        let mut ready: Vec<(SessionRecord, Notice)> = Vec::new();
        for (sid, item) in pending {
            let (current, suppress_auto) = {
                let st = lock(&self.inner.state);
                let cur = st.sessions.get(&sid).cloned();
                let suppress = cur.as_ref().is_some_and(|c| {
                    (st.is_session_auto_spawned(c)
                        || (super::state::is_non_tmux_background_session(c) && c.stage.is_none()))
                        && !st.is_p2p_fallback_session(c)
                });
                (cur, suppress)
            };
            let Some(cur) = current else { continue };
            if cur.is_subagent || suppress_auto {
                continue;
            }
            if cur.state != SessionState::Idle || cur.state_since_ms != item.session.state_since_ms
            {
                continue;
            }
            if cur.discovered_only && cur.is_local_host() {
                continue;
            }
            if self.is_turn_web_seen(&cur.session_id, item.session.state_since_ms) {
                continue;
            }
            if self.user_watching(&cur).await {
                continue;
            }
            if self.in_cooldown(&cur.session_id, EventKind::TurnComplete) {
                continue;
            }
            if !self.claim_notice_content_slot(&cur, &item.notice, id::now_ms()) {
                continue;
            }
            ready.push((cur, item.notice));
        }
        if ready.is_empty() {
            return;
        }
        ready.sort_by(|(a, _), (b, _)| {
            a.state_since_ms
                .cmp(&b.state_since_ms)
                .then_with(|| a.session_id.as_str().cmp(b.session_id.as_str()))
        });
        for (cur, _) in &ready {
            self.mark_notified(&cur.session_id, EventKind::TurnComplete);
        }
        if ready.len() <= MAX_AWAY_INDIVIDUAL_NOTICES {
            for (_, notice) in ready {
                self.notify(notice);
            }
        } else {
            let overflow_len = ready.len() - (MAX_AWAY_INDIVIDUAL_NOTICES - 1);
            let newest = ready.split_off(overflow_len);
            let digest = build_away_digest_notice(&ready, id::now_ms());
            self.notify(digest);
            for (_, notice) in newest {
                self.notify(notice);
            }
        }
    }

    /// After `delay_secs`, send if the session is still in the same state and
    /// the user is (still) not looking at the pane.
    fn schedule_if_unchanged(&self, session: SessionRecord, notice: Notice, delay_secs: u64) {
        let core = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(delay_secs)).await;
            let current = lock(&core.inner.state)
                .sessions
                .get(&session.session_id)
                .cloned();
            let Some(cur) = current else { return };
            if cur.is_subagent
                || (super::state::is_non_tmux_background_session(&cur)
                    && cur.stage.is_none()
                    && !core.is_p2p_fallback_session(&cur))
                || cur.state != session.state
                || cur.state_since_ms != session.state_since_ms
            {
                return;
            }
            if matches!(notice.kind, NoticeKind::Error | NoticeKind::TurnComplete)
                && core.is_turn_web_seen(&cur.session_id, session.state_since_ms)
            {
                return;
            }
            if core.user_watching(&cur).await {
                return;
            }
            let kind = match notice.kind {
                NoticeKind::Blocked => EventKind::NeedsPermission,
                NoticeKind::Error => EventKind::Error,
                _ => EventKind::TurnComplete,
            };
            if core.in_cooldown(&cur.session_id, kind) {
                return;
            }
            core.mark_notified(&cur.session_id, kind);
            if core.claim_notice_content_slot(&cur, &notice, id::now_ms()) {
                core.notify(notice);
            }
        });
    }

    /// Foreground Web UI presence OR local pane visible + recent client activity (focus-events-off safe).
    pub(crate) async fn user_watching(&self, session: &SessionRecord) -> bool {
        if self.is_web_watching(&session.session_id, id::now_ms()) {
            return true;
        }
        if !session.is_local_host() {
            return false;
        }
        let Some(pane) = session.pane.clone() else {
            return false;
        };
        let core = self.clone();
        let window = self.inner.cfg.notify.watch_window_secs;
        tokio::task::spawn_blocking(move || {
            let panes = core.inner.mux.list_all_panes().ok()?;
            let clients = core.inner.mux.list_all_clients().ok()?;
            let info = panes.into_iter().find(|p| p.pane_id == pane)?;
            Some(starfane_tmux::is_user_watching(
                &info,
                &clients,
                id::now_ms() / 1000,
                window,
            ))
        })
        .await
        .ok()
        .flatten()
        .unwrap_or(false)
    }

    pub(crate) fn mirror_tmux_status(&self, session: &SessionRecord) {
        if !session.is_local_host() {
            return;
        }
        let Some(pane) = session.pane.clone() else {
            return;
        };
        let status = starfane_tmux::PaneStatus {
            state: session.state,
            role: session.stage.as_ref().map(|s| s.stage),
            pipeline: session.stage.as_ref().map(|s| s.pipeline_id.clone()),
        };
        {
            let mut st = lock(&self.inner.state);
            if !claim_tmux_mirror_slot(&mut st, &pane, &status) {
                return;
            }
        }
        let core = self.clone();
        tokio::task::spawn_blocking(move || {
            if let Err(e) = core.inner.mux.set_status(&pane, &status) {
                log::debug!("mux set_status {pane}: {e}");
            }
        });
    }
}

pub(crate) fn claim_tmux_mirror_slot(
    st: &mut super::state::State,
    pane: &PaneId,
    status: &starfane_tmux::PaneStatus,
) -> bool {
    let key_val = (status.state, status.role, status.pipeline.clone());
    if st.last_mirrored_tmux.get(pane) == Some(&key_val) {
        return false;
    }
    st.last_mirrored_tmux.insert(pane.clone(), key_val);
    true
}

impl Core {
    /// Resolve the cleanest last assistant output for a Feishu notification card:
    /// 1. Structured transcript's latest `assistant` message
    /// 2. Hook event `last_message` / `session.last_message`
    /// 3. Cleaned `capture-pane` tail fallback
    async fn resolve_last_output_for_notice(
        &self,
        session: &SessionRecord,
        ev: &NormalizedEvent,
    ) -> Option<String> {
        let ev_ts = ev.ts_ms;
        let pick_recent_assistant = |tr: super::transcript::TranscriptResponse| -> Option<String> {
            tr.messages
                .into_iter()
                .rev()
                .find(|m| {
                    m.role == TranscriptRole::Assistant
                        && !m.text.trim().is_empty()
                        && m.ts_ms.is_none_or(|msg_ts| {
                            ev_ts < 1_700_000_000_000 || ev_ts.saturating_sub(msg_ts) <= 1_800_000
                        })
                })
                .map(|m| m.text)
        };
        let mut from_tr = self
            .session_transcript(
                &session.session_id,
                super::transcript::TranscriptQuery::tail(6),
            )
            .await
            .ok()
            .and_then(pick_recent_assistant);
        if from_tr.is_none() && session.is_local_host() {
            let sess_clone = session.clone();
            from_tr = tokio::task::spawn_blocking(move || load_session_transcript(&sess_clone, 6))
                .await
                .ok()
                .and_then(pick_recent_assistant);
        }
        if let Some(txt) = from_tr {
            return Some(txt);
        }
        if let Some(m) = ev
            .detail
            .last_message
            .as_deref()
            .or(session.last_message.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(m.to_string());
        }
        if !session.is_local_host() {
            return None;
        }
        let pane = session.pane.clone()?;
        let core = self.clone();
        tokio::task::spawn_blocking(move || {
            let cap = core
                .inner
                .mux
                .capture_pane(&pane, &starfane_tmux::CaptureRequest::tail(40))
                .ok()?;
            clean_terminal_tail_for_card(&cap.text)
        })
        .await
        .ok()
        .flatten()
    }
}

fn clean_terminal_tail_for_card(raw: &str) -> Option<String> {
    let mut kept = Vec::new();
    for line in raw.lines() {
        let t = line.trim();
        if t.is_empty() {
            continue;
        }
        if t.chars().all(|c| "─━═╭╮╰╯┌┐└┘│─ ".contains(c)) {
            continue;
        }
        let lower = t.to_ascii_lowercase();
        if lower.contains("? for shortcuts")
            || lower.contains("shift+tab")
            || lower.contains("context left")
            || lower.contains("ask codex to do anything")
            || t == ">"
            || t == "❯"
            || t == "❯\u{a0}"
        {
            continue;
        }
        kept.push(t);
    }
    if kept.is_empty() {
        return None;
    }
    let start = kept.len().saturating_sub(18);
    Some(kept[start..].join("\n"))
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let trimmed = s.trim();
    if trimmed.chars().count() <= max_chars {
        return trimmed.to_string();
    }
    let cut: String = trimmed.chars().take(max_chars).collect();
    format!(
        "{}\n…（输出较长已截断，完整内容见 Web 控制台）",
        cut.trim_end()
    )
}

fn short_dir_label(path: &str) -> Option<String> {
    let p = path.trim();
    if p.is_empty() {
        return None;
    }
    if let Ok(home) = std::env::var("HOME") {
        if p == home || p == home.trim_end_matches('/') {
            return Some("~".to_string());
        }
    }
    let name = util::project_name(p);
    if name.is_empty() || name == "?" {
        None
    } else {
        Some(name)
    }
}

#[cfg(test)]
pub(crate) fn build_notice(kind: NoticeKind, s: &SessionRecord, ev: &NormalizedEvent) -> Notice {
    let fallback = ev
        .detail
        .last_message
        .as_deref()
        .or(s.last_message.as_deref());
    build_notice_with_output(kind, s, ev, fallback)
}

pub(crate) fn build_notice_with_output(
    kind: NoticeKind,
    s: &SessionRecord,
    ev: &NormalizedEvent,
    last_output: Option<&str>,
) -> Notice {
    let pane_str = s.pane.as_ref().map(|p| p.as_str());
    let label = s
        .tmux_label
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty());
    let target = s
        .tmux_target
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty());

    let place = match (label, pane_str) {
        (Some(lbl), Some(p)) => format!("{} · {lbl} ({p})", s.agent),
        (Some(lbl), None) => format!("{} · {lbl}", s.agent),
        (None, Some(p)) => match target {
            Some(t) => format!("{} · {t} ({p})", s.agent),
            None => format!("{}@{p}", s.agent),
        },
        (None, None) => format!("{} · {}", s.agent, util::short_id(s.session_id.as_str())),
    };

    let dir_hint = s
        .git_root
        .as_deref()
        .and_then(short_dir_label)
        .or_else(|| s.cwd.as_deref().and_then(short_dir_label));
    let window_field = match (label, dir_hint) {
        (Some(lbl), Some(dir)) => {
            let win_part = lbl.rsplit('-').next().unwrap_or(lbl);
            if dir.eq_ignore_ascii_case(win_part) || dir.eq_ignore_ascii_case(lbl) {
                lbl.to_string()
            } else {
                format!("{lbl}（{dir}）")
            }
        }
        (Some(lbl), None) => lbl.to_string(),
        (None, Some(dir)) => dir,
        (None, None) => target
            .or(pane_str)
            .map(str::to_string)
            .unwrap_or_else(|| util::short_id(s.session_id.as_str())),
    };

    let (title, verb) = match (kind, ev.kind) {
        (NoticeKind::Blocked, EventKind::NeedsPermission) => {
            (format!("⏸ {place} 需要审批"), "等待审批")
        }
        (NoticeKind::Blocked, _) => (format!("⌨ {place} 等待输入"), "等待输入"),
        (NoticeKind::Error, _) => (format!("❌ {place} 出错"), "出错"),
        _ => (format!("✅ {place} 本轮完成"), "回合结束"),
    };
    let mut body = format!("**窗口**：{window_field}\n**状态**：{verb}\n");
    if let Some(t) = &ev.detail.tool_name {
        body.push_str(&format!("**工具**：{t}"));
        if let Some(sum) = &ev.detail.tool_summary {
            body.push_str(&format!(" `{}`", util::sanitize_line(sum, 160)));
        }
        body.push('\n');
    }
    if let Some(e) = ev
        .detail
        .error
        .as_ref()
        .or(ev.detail.termination_reason.as_ref())
    {
        body.push_str(&format!("**原因**：{}\n", util::sanitize_line(e, 200)));
    }
    if let Some(m) = last_output
        .map(strip_codex_internal_tags)
        .filter(|m| !m.is_empty())
    {
        body.push_str("\n**最后一轮输出**：\n");
        body.push_str(&truncate_chars(&m, MAX_FEISHU_OUTPUT_CHARS));
        body.push('\n');
    }
    if s.is_subagent || ev.subagent_id.is_some() {
        body.push_str("_来自子会话_\n");
    }
    Notice {
        key: format!(
            "{}-{:?}-{}",
            util::short_id(s.session_id.as_str()),
            kind,
            ev.ts_ms / 1000
        ),
        kind,
        title,
        body_md: body,
        pipeline_id: s.stage.as_ref().map(|r| r.pipeline_id.clone()),
        session_id: Some(s.session_id.clone()),
        review_id: None,
        actions: Vec::new(),
        binding_form: Vec::new(),
        reply_session: Some(SessionReplyTarget {
            session_id: s.session_id.clone(),
            pane_id: s.pane.clone(),
            tmux_label: s.tmux_label.clone().or_else(|| s.tmux_target.clone()),
            agent: s.agent,
            host_id: Some(s.effective_host_id().to_string()),
            host_display_name: s.host_display_name.clone(),
            cwd: s.git_root.clone().or_else(|| s.cwd.clone()),
            model: s.model.clone(),
            tmux_target: s.tmux_target.clone(),
            state_label: Some(super::session_state_zh(s.state).to_string()),
        }),
        target_chat_override: None,
        interactive_prompt: None,
    }
}

/// Consolidate `items` (`>= 2` idle unattended sessions) into a single summary Feishu card.
pub(crate) fn build_away_digest_notice(items: &[(SessionRecord, Notice)], now_ms: u64) -> Notice {
    const MAX_DIGEST_LINES: usize = 10;
    let total = items.len();
    let mut body = String::new();
    for (s, n) in items.iter().take(MAX_DIGEST_LINES) {
        let pane_str = s.pane.as_ref().map(|p| p.as_str());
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
            });
        let place = match (label, pane_str) {
            (Some(lbl), Some(p)) => format!("{} · {lbl} ({p})", s.agent),
            (Some(lbl), None) => format!("{} · {lbl}", s.agent),
            (None, Some(p)) => format!("{}@{p}", s.agent),
            (None, None) => format!("{} · {}", s.agent, util::short_id(s.session_id.as_str())),
        };
        let snippet = n
            .body_md
            .split_once("\n**最后一轮输出**：\n")
            .map(|(_, tail)| util::sanitize_line(tail, 90))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "本轮已完成".to_string());
        body.push_str(&format!("- **{place}**：{snippet}\n"));
    }
    if total > MAX_DIGEST_LINES {
        body.push_str(&format!(
            "\n_…另有 {} 个会话已完成，请打开 Web 控制台查看_\n",
            total - MAX_DIGEST_LINES
        ));
    }
    Notice {
        key: format!("away-digest-{total}-{}", now_ms / 1000),
        kind: NoticeKind::TurnComplete,
        title: format!("📋 {total} 个会话已完成（离开摘要）"),
        body_md: body,
        pipeline_id: None,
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
mod tests {
    use super::*;
    use crate::{DaemonConfig, StarfaneConfig};

    fn mk_session(id: &str, pane: Option<&str>, label: Option<&str>, cwd: &str) -> SessionRecord {
        SessionRecord {
            session_id: SessionId::new(id),
            agent: AgentKind::Codex,
            custom_agent: None,
            pane: pane.map(PaneId::new),
            pane_resolution: PaneResolution::Env,
            cwd: Some(cwd.into()),
            git_root: Some(cwd.into()),
            model: Some("gpt-6.2-sol".into()),
            effort: Some("high".into()),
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
            tmux_target: pane.map(|_| "prome:0.0".into()),
            tmux_label: label.map(str::to_string),
            discovered_only: id.starts_with("tmux-"),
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
        }
    }

    #[test]
    fn cross_session_30s_content_dedup_allows_only_one_card_and_strips_oai_mem_citation() {
        let dir = std::env::temp_dir().join(format!("starfane-router-dedup-{}", id::new_id("T")));
        let core = Core::new(&DaemonConfig {
            socket: dir.join("starfane.sock"),
            state_dir: dir.join("state"),
            web_dir: None,
            config: StarfaneConfig::default(),
            foreground: true,
        })
        .unwrap();

        let s_hook = mk_session(
            "01a18191-3525-7790-b3d3-36033faa913c",
            None,
            None,
            "/tmp/proj",
        );
        let s_tmux = mk_session("tmux-%16", Some("%16"), Some("prome-ros"), "/tmp/proj/");
        let ev = NormalizedEvent {
            v: PROTO_VERSION,
            id: EventId::new("E-1"),
            ts_ms: 10_000,
            agent: AgentKind::Codex,
            custom_agent: None,
            kind: EventKind::TurnComplete,
            confidence: Confidence::Exact,
            session_id: s_hook.session_id.clone(),
            subagent_id: None,
            pane: None,
            cwd: Some("/tmp/proj".into()),
            model: None,
            native_event: "Stop".into(),
            transcript_path: None,
            bind_token: None,
            detail: EventDetail::default(),
        };

        let raw_with_citation =
            "节点启动成功，无报错。\n\n<oai-mem-citation>\n<citation_entries>MEM</citation_entries>\n</oai-mem-citation>\n";
        let n1 = build_notice_with_output(
            NoticeKind::TurnComplete,
            &s_hook,
            &ev,
            Some(raw_with_citation),
        );
        let n2 = build_notice_with_output(
            NoticeKind::TurnComplete,
            &s_tmux,
            &ev,
            Some("节点启动成功，无报错。"),
        );
        assert!(!n1.body_md.contains("oai-mem-citation"), "{}", n1.body_md);

        // First card allowed; second card from split session within 30s suppressed!
        assert!(core.claim_notice_content_slot(&s_hook, &n1, 100_000));
        assert!(!core.claim_notice_content_slot(&s_tmux, &n2, 115_000));
        // After 30s window passes, next turn is allowed again.
        assert!(core.claim_notice_content_slot(&s_tmux, &n2, 131_000));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tmux_mirror_status_deduplicates_unchanged_tuples() {
        let mut st = super::super::state::State::default();
        let pane = PaneId::new("%16");
        let idle = starfane_tmux::PaneStatus {
            state: SessionState::Idle,
            role: None,
            pipeline: None,
        };
        let working = starfane_tmux::PaneStatus {
            state: SessionState::Working,
            role: None,
            pipeline: None,
        };
        let working_stage = starfane_tmux::PaneStatus {
            state: SessionState::Working,
            role: Some(StageKind::Implement),
            pipeline: Some(PipelineId::new("P-1")),
        };

        assert!(claim_tmux_mirror_slot(&mut st, &pane, &idle));
        assert!(!claim_tmux_mirror_slot(&mut st, &pane, &idle));
        assert!(claim_tmux_mirror_slot(&mut st, &pane, &working));
        assert!(!claim_tmux_mirror_slot(&mut st, &pane, &working));
        assert!(claim_tmux_mirror_slot(&mut st, &pane, &working_stage));
        assert!(!claim_tmux_mirror_slot(&mut st, &pane, &working_stage));
        assert!(claim_tmux_mirror_slot(&mut st, &pane, &idle));
    }

    #[tokio::test]
    async fn heuristic_turn_complete_is_suppressed_from_feishu_away_queue() {
        let dir = std::env::temp_dir().join(format!("starfane-router-heur-{}", id::new_id("T")));
        let mut cfg = StarfaneConfig::default();
        cfg.paths.tmux = "/usr/bin/false".into();
        cfg.zellij.enabled = false;
        cfg.feishu.enabled = true;
        cfg.notify.away_digest_after_secs = 600;
        let core = Core::new(&DaemonConfig {
            socket: dir.join("starfane.sock"),
            state_dir: dir.join("state"),
            web_dir: None,
            config: cfg,
            foreground: true,
        })
        .unwrap();

        let s_legacy = mk_session("tmux-%9991", Some("%9991"), Some("prome-a"), "/tmp/a");
        let s_real = mk_session("real-uuid-1", Some("%9992"), Some("prome-b"), "/tmp/b");
        {
            let mut st = super::super::lock(&core.inner.state);
            st.sessions
                .insert(s_legacy.session_id.clone(), s_legacy.clone());
            st.sessions
                .insert(s_real.session_id.clone(), s_real.clone());
        }

        let ev_heur = NormalizedEvent {
            v: PROTO_VERSION,
            id: EventId::new("E-H"),
            ts_ms: 1_000,
            agent: AgentKind::Codex,
            custom_agent: None,
            kind: EventKind::TurnComplete,
            confidence: Confidence::Heuristic,
            session_id: s_legacy.session_id.clone(),
            subagent_id: None,
            pane: Some(PaneId::new("%9991")),
            cwd: Some("/tmp/a".into()),
            model: None,
            native_event: "tmux_idle_heuristic".into(),
            transcript_path: None,
            bind_token: None,
            detail: EventDetail::default(),
        };
        core.on_session_event(&s_legacy, &ev_heur, None, false)
            .await;
        assert!(super::super::lock(&core.inner.state)
            .pending_away_notices
            .is_empty());

        let mut ev_exact = ev_heur.clone();
        ev_exact.id = EventId::new("E-R");
        ev_exact.confidence = Confidence::Exact;
        ev_exact.session_id = s_real.session_id.clone();
        ev_exact.pane = None;
        ev_exact.native_event = "Stop".into();
        core.on_session_event(&s_real, &ev_exact, None, false).await;
        assert_eq!(
            super::super::lock(&core.inner.state)
                .pending_away_notices
                .len(),
            1
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn away_digest_sends_individual_replyable_cards_and_coalesces_only_large_overflow() {
        let dir1 =
            std::env::temp_dir().join(format!("starfane-router-digest1-{}", id::new_id("T")));
        let mut cfg = StarfaneConfig::default();
        cfg.paths.tmux = "/usr/bin/false".into();
        cfg.zellij.enabled = false;
        cfg.feishu.enabled = true;
        cfg.notify.away_digest_after_secs = 600;
        let core1 = Core::new(&DaemonConfig {
            socket: dir1.join("starfane.sock"),
            state_dir: dir1.join("state"),
            web_dir: None,
            config: cfg.clone(),
            foreground: true,
        })
        .unwrap();
        let mut rx1 = core1.take_notice_rx().unwrap();

        let make_ev = |sid: &SessionId| NormalizedEvent {
            v: PROTO_VERSION,
            id: EventId::new(id::new_id("E")),
            ts_ms: 10_000,
            agent: AgentKind::Codex,
            custom_agent: None,
            kind: EventKind::TurnComplete,
            confidence: Confidence::Exact,
            session_id: sid.clone(),
            subagent_id: None,
            pane: None,
            cwd: Some("/tmp/proj".into()),
            model: None,
            native_event: "Stop".into(),
            transcript_path: None,
            bind_token: None,
            detail: EventDetail::default(),
        };

        // Case 1: Single idle session -> emits 1 individual card keeping `reply_session`.
        let s1 = mk_session("real-1", Some("%9801"), Some("win-1"), "/tmp/p1");
        super::super::lock(&core1.inner.state)
            .sessions
            .insert(s1.session_id.clone(), s1.clone());
        let n1 = build_notice_with_output(
            NoticeKind::TurnComplete,
            &s1,
            &make_ev(&s1.session_id),
            Some("single output"),
        );
        core1.enqueue_away_turn_complete(s1.clone(), n1, 600);
        core1.flush_away_digest().await;
        let single = rx1.try_recv().expect("expected single notice");
        assert!(single.reply_session.is_some());
        assert!(rx1.try_recv().is_err());

        // Case 2: 5 idle sessions complete together (<= 6) -> 5 individual replyable cards!
        for i in 2..=6 {
            let sid = SessionId::new(format!("real-{i}"));
            let mut s = mk_session(
                sid.as_str(),
                Some(&format!("%980{i}")),
                Some(&format!("win-{i}")),
                &format!("/tmp/p{i}"),
            );
            s.state_since_ms = 1000 + (i as u64) * 100;
            super::super::lock(&core1.inner.state)
                .sessions
                .insert(sid.clone(), s.clone());
            let n = build_notice_with_output(
                NoticeKind::TurnComplete,
                &s,
                &make_ev(&sid),
                Some(&format!("output {i}")),
            );
            core1.enqueue_away_turn_complete(s, n, 600);
        }
        core1.flush_away_digest().await;
        let mut received = Vec::new();
        while let Ok(item) = rx1.try_recv() {
            received.push(item);
        }
        assert_eq!(received.len(), 5, "expected 5 individual cards");
        for (idx, card_notice) in received.iter().enumerate() {
            let i = idx + 2;
            assert!(
                card_notice.reply_session.is_some(),
                "card {i} must keep reply_session"
            );
            assert!(card_notice.body_md.contains(&format!("win-{i}")));
            assert!(card_notice.body_md.contains(&format!("output {i}")));
        }

        // Case 3: 8 idle sessions complete together (> 6) -> 1 overflow digest (3 oldest)
        // + 5 individual replyable cards (5 newest), staying within the 6-per-min rate limit.
        let dir2 =
            std::env::temp_dir().join(format!("starfane-router-digest2-{}", id::new_id("T")));
        let core2 = Core::new(&DaemonConfig {
            socket: dir2.join("starfane.sock"),
            state_dir: dir2.join("state"),
            web_dir: None,
            config: cfg,
            foreground: true,
        })
        .unwrap();
        let mut rx2 = core2.take_notice_rx().unwrap();
        for i in 1..=8 {
            let sid = SessionId::new(format!("burst-{i}"));
            let mut s = mk_session(
                sid.as_str(),
                Some(&format!("%981{i}")),
                Some(&format!("win-b{i}")),
                &format!("/tmp/b{i}"),
            );
            s.state_since_ms = 1000 + (i as u64) * 100;
            super::super::lock(&core2.inner.state)
                .sessions
                .insert(sid.clone(), s.clone());
            let n = build_notice_with_output(
                NoticeKind::TurnComplete,
                &s,
                &make_ev(&sid),
                Some(&format!("burst output {i}")),
            );
            core2.enqueue_away_turn_complete(s, n, 600);
        }
        core2.flush_away_digest().await;
        let mut burst_cards = Vec::new();
        while let Ok(item) = rx2.try_recv() {
            burst_cards.push(item);
        }
        assert_eq!(
            burst_cards.len(),
            6,
            "expected 1 digest + 5 individual cards"
        );
        let digest = &burst_cards[0];
        assert!(digest.title.contains("3 个会话已完成"), "{}", digest.title);
        assert!(digest.reply_session.is_none());
        assert!(digest.body_md.contains("win-b1"));
        assert!(digest.body_md.contains("win-b3"));
        assert!(!digest.body_md.contains("win-b4"));
        for (idx, card_notice) in burst_cards[1..].iter().enumerate() {
            let i = idx + 4;
            assert!(
                card_notice.reply_session.is_some(),
                "newest card {i} must stay replyable"
            );
            assert!(card_notice.body_md.contains(&format!("win-b{i}")));
            assert!(card_notice.body_md.contains(&format!("burst output {i}")));
        }

        let _ = std::fs::remove_dir_all(&dir1);
        let _ = std::fs::remove_dir_all(&dir2);
    }

    #[test]
    fn build_notice_preserves_4000_char_output_without_1800_truncation() {
        let s = mk_session("long-1", Some("%12"), Some("win-long"), "/tmp/proj");
        let ev = NormalizedEvent {
            v: PROTO_VERSION,
            id: EventId::new("E-LONG"),
            ts_ms: 10_000,
            agent: AgentKind::Agy,
            custom_agent: None,
            kind: EventKind::TurnComplete,
            confidence: Confidence::Exact,
            session_id: s.session_id.clone(),
            subagent_id: None,
            pane: s.pane.clone(),
            cwd: s.cwd.clone(),
            model: None,
            native_event: "AfterAgent".into(),
            transcript_path: None,
            bind_token: None,
            detail: EventDetail::default(),
        };
        let long_msg = format!("开头正文\n{}\n结尾标记_4000", "巡检条目。".repeat(800));
        assert!(long_msg.chars().count() > 4000);
        let notice = build_notice_with_output(NoticeKind::TurnComplete, &s, &ev, Some(&long_msg));
        assert!(notice.body_md.contains("开头正文"));
        assert!(notice.body_md.contains("结尾标记_4000"));
        assert!(!notice.body_md.contains("输出较长已截断"));
    }

    #[test]
    fn global_feishu_rate_limit_caps_at_six_per_minute_and_recovers() {
        use super::super::{check_feishu_rate_limit, FeishuRateDecision};
        let mut st = super::super::state::State::default();
        for _ in 0..6 {
            assert_eq!(
                check_feishu_rate_limit(&mut st, 1_000),
                FeishuRateDecision::Allow
            );
        }
        assert_eq!(
            check_feishu_rate_limit(&mut st, 1_000),
            FeishuRateDecision::EmitThrottleSummary
        );
        for _ in 0..11 {
            assert_eq!(
                check_feishu_rate_limit(&mut st, 1_000),
                FeishuRateDecision::Drop
            );
        }
        // Once the 60s window expires, traffic is allowed again.
        assert_eq!(
            check_feishu_rate_limit(&mut st, 62_000),
            FeishuRateDecision::Allow
        );
    }

    #[tokio::test]
    async fn feishu_reply_waiter_bypasses_cooldown_and_away_digest_once() {
        let dir = std::env::temp_dir().join(format!("starfane-router-waiter-{}", id::new_id("T")));
        let mut cfg = StarfaneConfig::default();
        cfg.feishu.enabled = true;
        cfg.notify.away_digest_after_secs = 600;
        cfg.notify.cooldown_secs = 120;
        let core = Core::new(&DaemonConfig {
            socket: dir.join("starfane.sock"),
            state_dir: dir.join("state"),
            web_dir: None,
            config: cfg,
            foreground: true,
        })
        .unwrap();
        let mut rx = core.take_notice_rx().unwrap();

        let s = mk_session("waiter-1", Some("%44"), Some("win-w"), "/tmp/proj-w");
        super::super::lock(&core.inner.state)
            .sessions
            .insert(s.session_id.clone(), s.clone());

        // Seed cooldown AND mark a pending Feishu reply waiter.
        core.mark_notified(&s.session_id, EventKind::TurnComplete);
        core.mark_feishu_reply_waiter(Some(&s.session_id), s.pane.as_ref());

        let mk_ev = |id_suffix: &str, msg: &str| NormalizedEvent {
            v: PROTO_VERSION,
            id: EventId::new(format!("E-W-{id_suffix}")),
            ts_ms: id::now_ms(),
            agent: AgentKind::Agy,
            custom_agent: None,
            kind: EventKind::TurnComplete,
            confidence: Confidence::Exact,
            session_id: s.session_id.clone(),
            subagent_id: None,
            pane: s.pane.clone(),
            cwd: s.cwd.clone(),
            model: None,
            native_event: "AfterAgent".into(),
            transcript_path: None,
            bind_token: None,
            detail: EventDetail {
                last_message: Some(msg.to_string()),
                ..EventDetail::default()
            },
        };

        // 1st TurnComplete after Feishu reply delivers immediately (bypasses both 120s cooldown & 600s digest).
        core.on_session_event(&s, &mk_ev("1", "飞书触发的首轮即时回复"), None, false)
            .await;
        let immediate = rx
            .try_recv()
            .expect("reply waiter should deliver TurnComplete immediately");
        assert!(immediate.body_md.contains("飞书触发的首轮即时回复"));

        // 2nd TurnComplete without a new Feishu reply respects cooldown again and is not emitted immediately.
        core.on_session_event(&s, &mk_ev("2", "普通第二轮输出"), None, false)
            .await;
        assert!(rx.try_recv().is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn blocked_notice_attaches_parsed_interactive_prompt_and_tolerates_capture_failure() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!(
            "starfane-router-blocked-prompt-{}",
            id::new_id("T")
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let fail_flag = dir.join("fail_capture");
        let tmux_script = dir.join("fake-tmux");
        std::fs::write(
            &tmux_script,
            format!(
                r#"#!/bin/bash
set -e
FAIL="{fail}"
case "$*" in
  *"list-panes"*|*"list-clients"*)
    exit 0
    ;;
  *"display-message"*)
    if [ -f "$FAIL" ]; then
      echo "can't find pane" >&2
      exit 1
    fi
    printf '0\t45\t0\t0\n'
    ;;
  *"capture-pane"*)
    if [ -f "$FAIL" ]; then
      echo "can't find pane" >&2
      exit 1
    fi
    cat <<'EOF'
Bash command

  rm -rf ./dist

Do you want to proceed?
❯ 1. Yes
  2. Yes, and don't ask again for rm commands
  3. No

Esc to cancel · Tab to amend
EOF
    ;;
esac
"#,
                fail = fail_flag.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&tmux_script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut cfg = StarfaneConfig::default();
        cfg.paths.tmux = tmux_script.to_string_lossy().into_owned();
        cfg.zellij.enabled = false;
        cfg.feishu.enabled = true;
        let core = Core::new(&DaemonConfig {
            socket: dir.join("starfane.sock"),
            state_dir: dir.join("state"),
            web_dir: None,
            config: cfg,
            foreground: true,
        })
        .unwrap();
        let mut rx = core.take_notice_rx().unwrap();

        let mut s1 = mk_session("blocked-perm-1", Some("%45"), Some("win-perm"), "/tmp/perm");
        s1.agent = AgentKind::Claude;
        s1.state = SessionState::NeedsPermission;
        let ev1 = NormalizedEvent {
            v: PROTO_VERSION,
            id: EventId::new("E-PERM-1"),
            ts_ms: id::now_ms(),
            agent: AgentKind::Claude,
            custom_agent: None,
            kind: EventKind::NeedsPermission,
            confidence: Confidence::Exact,
            session_id: s1.session_id.clone(),
            subagent_id: None,
            pane: s1.pane.clone(),
            cwd: s1.cwd.clone(),
            model: None,
            native_event: "Notification".into(),
            transcript_path: None,
            bind_token: None,
            detail: EventDetail::default(),
        };
        core.on_session_event(&s1, &ev1, None, false).await;
        let n1 = rx.try_recv().expect("expected blocked notice");
        assert_eq!(n1.kind, NoticeKind::Blocked);
        let prompt = n1
            .interactive_prompt
            .expect("expected parsed interactive_prompt on Blocked notice");
        assert_eq!(
            prompt.kind,
            starfane_tmux::InteractivePromptKind::Permission
        );
        assert_eq!(prompt.options.len(), 3);
        assert!(prompt.has_amend);
        assert_eq!(prompt.command_preview.as_deref(), Some("rm -rf ./dist"));

        // Capture error must be non-fatal: Notice still emits with `interactive_prompt: None`.
        std::fs::write(&fail_flag, "1").unwrap();
        let mut s2 = mk_session("blocked-fail-2", Some("%46"), Some("win-fail"), "/tmp/fail");
        s2.agent = AgentKind::Claude;
        s2.state = SessionState::NeedsInput;
        let ev2 = NormalizedEvent {
            id: EventId::new("E-PERM-2"),
            session_id: s2.session_id.clone(),
            pane: s2.pane.clone(),
            cwd: s2.cwd.clone(),
            kind: EventKind::NeedsInput,
            ..ev1.clone()
        };
        core.on_session_event(&s2, &ev2, None, false).await;
        let n2 = rx
            .try_recv()
            .expect("blocked notice must still emit when capture_pane fails");
        assert_eq!(n2.kind, NoticeKind::Blocked);
        assert!(n2.interactive_prompt.is_none());

        // TurnComplete must NOT attach interactive_prompt even if pane is set.
        std::fs::remove_file(&fail_flag).unwrap();
        let mut s3 = mk_session("turn-done-3", Some("%45"), Some("win-done"), "/tmp/done");
        s3.agent = AgentKind::Claude;
        s3.state = SessionState::Idle;
        core.mark_feishu_reply_waiter(Some(&s3.session_id), s3.pane.as_ref());
        let ev3 = NormalizedEvent {
            id: EventId::new("E-DONE-3"),
            session_id: s3.session_id.clone(),
            pane: s3.pane.clone(),
            cwd: s3.cwd.clone(),
            kind: EventKind::TurnComplete,
            native_event: "Stop".into(),
            ..ev1
        };
        core.on_session_event(&s3, &ev3, None, false).await;
        let n3 = rx.try_recv().expect("expected TurnComplete notice");
        assert_eq!(n3.kind, NoticeKind::TurnComplete);
        assert!(n3.interactive_prompt.is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn away_digest_per_session_independent_deadlines_and_timer_rearm() {
        let dir =
            std::env::temp_dir().join(format!("starfane-router-deadlines-{}", id::new_id("T")));
        let mut cfg = StarfaneConfig::default();
        cfg.paths.tmux = "/usr/bin/false".into();
        cfg.zellij.enabled = false;
        cfg.feishu.enabled = true;
        cfg.notify.away_digest_after_secs = 600;
        let core = Core::new(&DaemonConfig {
            socket: dir.join("starfane.sock"),
            state_dir: dir.join("state"),
            web_dir: None,
            config: cfg,
            foreground: true,
        })
        .unwrap();
        let mut rx = core.take_notice_rx().unwrap();

        let make_ev = |sid: &SessionId| NormalizedEvent {
            v: PROTO_VERSION,
            id: EventId::new(id::new_id("E")),
            ts_ms: 10_000,
            agent: AgentKind::Codex,
            custom_agent: None,
            kind: EventKind::TurnComplete,
            confidence: Confidence::Exact,
            session_id: sid.clone(),
            subagent_id: None,
            pane: None,
            cwd: Some("/tmp/proj".into()),
            model: None,
            native_event: "Stop".into(),
            transcript_path: None,
            bind_token: None,
            detail: EventDetail::default(),
        };

        let mut s_a = mk_session("dead-a", Some("%9821"), Some("win-a"), "/tmp/da");
        s_a.state_since_ms = 1_000;
        let mut s_b = mk_session("dead-b", Some("%9822"), Some("win-b"), "/tmp/db");
        s_b.state_since_ms = 2_000;
        let mut s_c = mk_session("dead-c", Some("%9823"), Some("win-c"), "/tmp/dc");
        s_c.state_since_ms = 3_000;
        {
            let mut st = super::super::lock(&core.inner.state);
            st.sessions.insert(s_a.session_id.clone(), s_a.clone());
            st.sessions.insert(s_b.session_id.clone(), s_b.clone());
            st.sessions.insert(s_c.session_id.clone(), s_c.clone());
        }

        let n_a = build_notice_with_output(
            NoticeKind::TurnComplete,
            &s_a,
            &make_ev(&s_a.session_id),
            Some("output A"),
        );
        let n_b = build_notice_with_output(
            NoticeKind::TurnComplete,
            &s_b,
            &make_ev(&s_b.session_id),
            Some("output B"),
        );
        let n_c = build_notice_with_output(
            NoticeKind::TurnComplete,
            &s_c,
            &make_ev(&s_c.session_id),
            Some("output C"),
        );

        // Session A queued at T=0 -> due at 600s, arms first wake timer.
        let arm1 = core.enqueue_away_turn_complete_at(s_a.clone(), n_a, 0, 600);
        assert_eq!(arm1, Some((600_000, 1)));
        // Session B queued at T=550s -> due at 1150s, does NOT replace earlier 600s wake timer.
        let arm2 = core.enqueue_away_turn_complete_at(s_b.clone(), n_b, 550_000, 600);
        assert_eq!(arm2, None);

        // Flushing at T=600s emits ONLY A and re-arms timer for B (1150s).
        core.flush_away_digest_at(600_000, false).await;
        let emitted_a = rx.try_recv().expect("session A should emit at T=600s");
        assert!(
            emitted_a.body_md.contains("output A"),
            "{}",
            emitted_a.body_md
        );
        assert!(rx.try_recv().is_err(), "session B must NOT emit at T=600s");
        {
            let st = super::super::lock(&core.inner.state);
            assert_eq!(st.pending_away_notices.len(), 1);
            assert!(st.pending_away_notices.contains_key(&s_b.session_id));
            assert_eq!(st.away_digest_wake_ms, Some(1_150_000));
        }

        // Session C queued at T=650s with shorter delay (100s -> 750s < 1150s) preempts wake timer.
        let arm3 = core.enqueue_away_turn_complete_at(s_c.clone(), n_c, 650_000, 100);
        let (wait_c, gen_c) = arm3.expect("earlier deadline must arm new timer");
        assert_eq!(wait_c, 100_000);
        assert!(gen_c > 1);
        // Superseded timer generation (gen=1) must be ignored completely.
        core.flush_due_away_digest(1).await;
        assert!(rx.try_recv().is_err());
        assert_eq!(
            super::super::lock(&core.inner.state)
                .pending_away_notices
                .len(),
            2
        );

        // Flushing at T=750s emits ONLY C, leaving B armed for T=1150s.
        core.flush_away_digest_at(750_000, false).await;
        let emitted_c = rx.try_recv().expect("session C should emit at T=750s");
        assert!(emitted_c.body_md.contains("output C"));
        assert!(rx.try_recv().is_err());
        {
            let st = super::super::lock(&core.inner.state);
            assert_eq!(st.pending_away_notices.len(), 1);
            assert_eq!(st.away_digest_wake_ms, Some(1_150_000));
        }

        // Flushing at T=1150s emits B and clears wake deadline.
        core.flush_away_digest_at(1_150_000, false).await;
        let emitted_b = rx.try_recv().expect("session B should emit at T=1150s");
        assert!(emitted_b.body_md.contains("output B"));
        assert!(rx.try_recv().is_err());
        {
            let st = super::super::lock(&core.inner.state);
            assert!(st.pending_away_notices.is_empty());
            assert_eq!(st.away_digest_wake_ms, None);
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn mark_session_seen_suppresses_current_turn_and_allows_newer_turn() {
        let dir = std::env::temp_dir().join(format!("starfane-router-seen-{}", id::new_id("T")));
        let mut cfg = StarfaneConfig::default();
        cfg.paths.tmux = "/usr/bin/false".into();
        cfg.zellij.enabled = false;
        cfg.feishu.enabled = true;
        cfg.notify.away_digest_after_secs = 600;
        cfg.notify.watch_window_secs = 90;
        cfg.notify.cooldown_secs = 0;
        let core = Core::new(&DaemonConfig {
            socket: dir.join("starfane.sock"),
            state_dir: dir.join("state"),
            web_dir: None,
            config: cfg,
            foreground: true,
        })
        .unwrap();
        let mut rx = core.take_notice_rx().unwrap();

        let mut s = mk_session("seen-1", Some("%9831"), Some("win-seen"), "/tmp/seen");
        s.state = SessionState::Idle;
        s.state_since_ms = 1_000;
        super::super::lock(&core.inner.state)
            .sessions
            .insert(s.session_id.clone(), s.clone());

        let mk_ev = |kind: EventKind, id_s: &str, msg: &str| NormalizedEvent {
            v: PROTO_VERSION,
            id: EventId::new(id_s),
            ts_ms: 10_000,
            agent: AgentKind::Codex,
            custom_agent: None,
            kind,
            confidence: Confidence::Exact,
            session_id: s.session_id.clone(),
            subagent_id: None,
            pane: None,
            cwd: s.cwd.clone(),
            model: None,
            native_event: "Stop".into(),
            transcript_path: None,
            bind_token: None,
            detail: EventDetail {
                last_message: Some(msg.to_string()),
                ..EventDetail::default()
            },
        };

        // Turn 1 queued into pending_away_notices.
        core.on_session_event(
            &s,
            &mk_ev(EventKind::TurnComplete, "E-S1", "turn 1 done"),
            None,
            false,
        )
        .await;
        {
            let st = super::super::lock(&core.inner.state);
            assert_eq!(st.pending_away_notices.len(), 1);
            assert!(st.away_digest_wake_ms.is_some());
        }

        // Web read-receipt suppresses pending Turn 1 immediately.
        let outcome = core
            .mark_session_seen(&s.session_id, Some(1_000), true)
            .unwrap();
        assert!(outcome.ok);
        assert_eq!(outcome.seen_state_since_ms, Some(1_000));
        assert!(outcome.suppressed_pending);
        assert!(outcome.watching);
        {
            let st = super::super::lock(&core.inner.state);
            assert!(st.pending_away_notices.is_empty());
            assert_eq!(st.away_digest_wake_ms, None);
        }

        // Subsequent flush, repeat TurnComplete, Error for the same state_since_ms, and manual enqueue all skip.
        core.flush_away_digest().await;
        assert!(rx.try_recv().is_err());

        core.on_session_event(
            &s,
            &mk_ev(EventKind::TurnComplete, "E-S1-DUP", "turn 1 dup"),
            None,
            false,
        )
        .await;
        assert!(super::super::lock(&core.inner.state)
            .pending_away_notices
            .is_empty());

        let mut s_err = s.clone();
        s_err.state = SessionState::Error;
        core.on_session_event(
            &s_err,
            &mk_ev(EventKind::Error, "E-S1-ERR", "turn 1 err"),
            None,
            false,
        )
        .await;
        assert!(rx.try_recv().is_err());

        let dummy_notice = build_notice_with_output(
            NoticeKind::TurnComplete,
            &s,
            &mk_ev(EventKind::TurnComplete, "E-S1-MAN", "turn 1 manual"),
            Some("turn 1 manual"),
        );
        assert!(core
            .enqueue_away_turn_complete_at(s.clone(), dummy_notice, 1_000, 600)
            .is_none());

        // Expire Web presence (user closed tab / walked away), then advance to Turn 2 (state_since_ms = 2_000).
        core.mark_session_seen_at(
            &s.session_id,
            None,
            true,
            id::now_ms().saturating_sub(91_000),
        )
        .unwrap();
        s.state_since_ms = 2_000;
        super::super::lock(&core.inner.state)
            .sessions
            .insert(s.session_id.clone(), s.clone());

        core.on_session_event(
            &s,
            &mk_ev(EventKind::TurnComplete, "E-S2", "turn 2 newer output"),
            None,
            false,
        )
        .await;
        assert_eq!(
            super::super::lock(&core.inner.state)
                .pending_away_notices
                .len(),
            1
        );
        core.flush_away_digest().await;
        let emitted = rx
            .try_recv()
            .expect("newer turn (state_since_ms=2000) must notify");
        assert!(emitted.body_md.contains("turn 2 newer output"));

        // Verify bounded pruning when > 256 entries exist in web_presence / web_seen_turns.
        {
            let mut st = super::super::lock(&core.inner.state);
            for i in 0..270 {
                let sid = SessionId::new(format!("stale-{i}"));
                st.web_presence.insert(sid.clone(), 1);
                st.web_seen_turns.insert(sid, 100);
            }
        }
        core.mark_session_seen_at(&s.session_id, Some(2_000), true, id::now_ms())
            .unwrap();
        {
            let st = super::super::lock(&core.inner.state);
            assert_eq!(st.web_presence.len(), 1);
            assert_eq!(st.web_seen_turns.len(), 1);
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn needs_permission_only_updates_web_presence_and_escalates_after_expiry() {
        let dir =
            std::env::temp_dir().join(format!("starfane-router-perm-seen-{}", id::new_id("T")));
        let mut cfg = StarfaneConfig::default();
        cfg.paths.tmux = "/usr/bin/false".into();
        cfg.zellij.enabled = false;
        cfg.feishu.enabled = true;
        cfg.notify.watch_window_secs = 90;
        cfg.notify.escalate_after_secs = 1;
        cfg.nodes = vec![crate::config::NodeConfig {
            id: "vps-ssh".into(),
            kind: crate::config::NodeKindConfig::Ssh,
            ssh_target: "root@vps-ssh".into(),
            ssh_bin: "/usr/bin/false".into(),
            ..crate::config::NodeConfig::default()
        }];
        cfg.notify_routes = vec![crate::config::NotifyRouteConfig {
            notifiers: vec![crate::notify::DEFAULT_FEISHU_NOTIFIER_ID.into()],
            ownership: Some(crate::config::NotifyOwnership::Hub),
            ..crate::config::NotifyRouteConfig::default()
        }];
        cfg.validate().unwrap();
        let core = Core::new(&DaemonConfig {
            socket: dir.join("starfane.sock"),
            state_dir: dir.join("state"),
            web_dir: None,
            config: cfg,
            foreground: true,
        })
        .unwrap();
        let mut rx = core.take_notice_rx().unwrap();

        // Remote SSH session needing permission (no local tmux check possible!).
        let mut s_ssh = mk_session(
            "vps-ssh:perm-1",
            Some("vps-ssh:%7"),
            Some("win-ssh"),
            "/srv/app",
        );
        s_ssh.host_id = Some(HostId::new("vps-ssh"));
        s_ssh.state = SessionState::NeedsPermission;
        s_ssh.state_since_ms = 5_000;

        let mut s_input = mk_session(
            "vps-ssh:input-1",
            Some("vps-ssh:%8"),
            Some("win-in"),
            "/srv/in",
        );
        s_input.host_id = Some(HostId::new("vps-ssh"));
        s_input.state = SessionState::NeedsInput;
        s_input.state_since_ms = 6_000;

        {
            let mut st = super::super::lock(&core.inner.state);
            st.sessions.insert(s_ssh.session_id.clone(), s_ssh.clone());
            st.sessions
                .insert(s_input.session_id.clone(), s_input.clone());
        }

        // Glancing at NeedsPermission / NeedsInput refreshes web_presence ONLY, NEVER web_seen_turns.
        let out_perm = core
            .mark_session_seen(&s_ssh.session_id, Some(5_000), true)
            .unwrap();
        assert!(out_perm.ok);
        assert_eq!(out_perm.seen_state_since_ms, None);
        assert!(!out_perm.suppressed_pending);
        assert!(out_perm.watching);
        assert!(!core.is_turn_web_seen(&s_ssh.session_id, 5_000));
        assert!(
            core.user_watching(&s_ssh).await,
            "remote SSH session must report user_watching=true via web_presence"
        );

        let out_in = core
            .mark_session_seen(&s_input.session_id, Some(6_000), true)
            .unwrap();
        assert_eq!(out_in.seen_state_since_ms, None);
        assert!(!core.is_turn_web_seen(&s_input.session_id, 6_000));

        let ev_perm = NormalizedEvent {
            v: PROTO_VERSION,
            id: EventId::new("E-SSH-PERM"),
            ts_ms: id::now_ms(),
            agent: AgentKind::Claude,
            custom_agent: None,
            kind: EventKind::NeedsPermission,
            confidence: Confidence::Exact,
            session_id: s_ssh.session_id.clone(),
            subagent_id: None,
            pane: s_ssh.pane.clone(),
            cwd: s_ssh.cwd.clone(),
            model: None,
            native_event: "Notification".into(),
            transcript_path: None,
            bind_token: None,
            detail: EventDetail {
                tool_name: Some("Bash".into()),
                tool_summary: Some("rm -rf /tmp/build".into()),
                ..EventDetail::default()
            },
        };

        // Suppressed immediately while actively viewed, scheduled for escalation.
        core.on_session_event(&s_ssh, &ev_perm, None, false).await;
        assert!(
            rx.try_recv().is_err(),
            "NeedsPermission must defer while user is watching in Web"
        );

        // User walks away (web_presence expires past 90s).
        core.mark_session_seen_at(
            &s_ssh.session_id,
            None,
            true,
            id::now_ms().saturating_sub(91_000),
        )
        .unwrap();
        assert!(!core.user_watching(&s_ssh).await);

        // Escalation timer (1s) fires and delivers Blocked notice to Feishu.
        let escalated = tokio::time::timeout(Duration::from_secs(3), rx.recv())
            .await
            .expect("timed out waiting for NeedsPermission escalation")
            .expect("notice channel closed");
        assert_eq!(escalated.kind, NoticeKind::Blocked);
        assert_eq!(escalated.session_id, Some(s_ssh.session_id));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn feishu_unread_escalates_into_attention_and_clears_via_seen_or_turn_advance() {
        let dir = std::env::temp_dir().join(format!("starfane-router-unread-{}", id::new_id("T")));
        let mut cfg = StarfaneConfig::default();
        cfg.paths.tmux = "/usr/bin/false".into();
        cfg.zellij.enabled = false;
        cfg.notify.watch_window_secs = 90;
        cfg.notify.feishu_unread_to_inbox_after_secs = 42;
        let core = Core::new(&DaemonConfig {
            socket: dir.join("starfane.sock"),
            state_dir: dir.join("state"),
            web_dir: None,
            config: cfg,
            foreground: true,
        })
        .unwrap();
        assert_eq!(core.feishu_unread_to_inbox_after_secs(), 42);

        let mut rx_sse = core.subscribe();
        let mut s1 = mk_session("unread-s1", None, Some("win-u1"), "/tmp/u1");
        s1.state = SessionState::Idle;
        s1.state_since_ms = 1_000;
        let mut s2 = mk_session("unread-s2", None, Some("win-u2"), "/tmp/u2");
        s2.state = SessionState::Error;
        s2.state_since_ms = 2_000;
        {
            let mut st = super::super::lock(&core.inner.state);
            st.sessions.insert(s1.session_id.clone(), s1.clone());
            st.sessions.insert(s2.session_id.clone(), s2.clone());
        }
        assert_eq!(core.session_state_since_ms(&s1.session_id), Some(1_000));
        assert_eq!(
            core.session_state_since_ms(&SessionId::new("missing")),
            None
        );

        // Pre-check gates: false when state_since_ms mismatches or watching, true when unattended Idle/Error.
        assert!(!core.should_check_feishu_unread(&s1.session_id, 999).await);
        assert!(core.should_check_feishu_unread(&s1.session_id, 1_000).await);
        assert!(core.should_check_feishu_unread(&s2.session_id, 2_000).await);

        // Escalate s1 into Inbox -> projects into snapshot.attention + emits SSE Attention.
        assert!(core.escalate_feishu_unread_to_inbox(
            &s1.session_id,
            1_000,
            "om_u1",
            1_500,
            Some("codex · win-u1 完成".into()),
        ));
        let att1 = core.snapshot().attention;
        let unread1: Vec<&AttentionItem> = att1
            .iter()
            .filter(|a| a.kind == attention::FEISHU_UNREAD)
            .collect();
        assert_eq!(unread1.len(), 1);
        assert_eq!(unread1[0].session_id.as_ref(), Some(&s1.session_id));
        assert_eq!(unread1[0].since_ms, 1_500);
        assert_eq!(unread1[0].title, "codex · win-u1 完成");

        // Zero ghost items: stale entry with mismatched turn must NOT project.
        {
            let mut st = super::super::lock(&core.inner.state);
            st.feishu_unread_inbox
                .push(super::super::state::FeishuUnreadInboxItem {
                    session_id: SessionId::new("ghost-missing"),
                    state_since_ms: 9_999,
                    message_id: "om_ghost".into(),
                    title: Some("ghost".into()),
                    sent_ms: 9_999,
                    escalated_ms: 9_999,
                });
            st.feishu_unread_inbox
                .push(super::super::state::FeishuUnreadInboxItem {
                    session_id: s2.session_id.clone(),
                    state_since_ms: 1_111, // mismatched state_since_ms
                    message_id: "om_stale_turn".into(),
                    title: Some("stale".into()),
                    sent_ms: 1_111,
                    escalated_ms: 1_111,
                });
        }
        let att_no_ghost = core.snapshot().attention;
        assert_eq!(
            att_no_ghost
                .iter()
                .filter(|a| a.kind == attention::FEISHU_UNREAD)
                .count(),
            1
        );

        // Mark s1 seen in Web -> clears unread entry, returns suppressed_pending=true, emits SSE immediately.
        while rx_sse.try_recv().is_ok() {}
        let seen = core
            .mark_session_seen(&s1.session_id, Some(1_000), false)
            .unwrap();
        assert!(seen.suppressed_pending);
        assert_eq!(seen.seen_state_since_ms, Some(1_000));
        assert!(!core
            .snapshot()
            .attention
            .iter()
            .any(|a| a.kind == attention::FEISHU_UNREAD));
        let mut saw_sse_clear = false;
        while let Ok(ev) = rx_sse.try_recv() {
            if let DaemonEvent::Attention { items, .. } = &ev.event {
                if !items.iter().any(|a| a.kind == attention::FEISHU_UNREAD) {
                    saw_sse_clear = true;
                }
            }
        }
        assert!(saw_sse_clear, "mark_session_seen must emit Attention SSE");
        assert!(!core.escalate_feishu_unread_to_inbox(
            &s1.session_id,
            1_000,
            "om_u1_retry",
            1_600,
            None,
        ));

        // Escalate s1 on a newer turn (state_since_ms = 3_000), then clear via Working + TurnComplete ingest.
        {
            let mut st = super::super::lock(&core.inner.state);
            st.sessions.get_mut(&s1.session_id).unwrap().state_since_ms = 3_000;
        }
        assert!(core.escalate_feishu_unread_to_inbox(
            &s1.session_id,
            3_000,
            "om_u1_turn2",
            3_200,
            None,
        ));
        assert!(core
            .snapshot()
            .attention
            .iter()
            .any(|a| a.kind == attention::FEISHU_UNREAD
                && a.session_id.as_ref() == Some(&s1.session_id)));

        core.ingest(EmitRequest {
            v: PROTO_VERSION,
            agent: AgentKind::Codex,
            custom_agent: None,
            hook_event: Some("UserPromptSubmit".into()),
            payload: serde_json::json!({
                "session_id": s1.session_id.as_str(),
                "cwd": "/tmp/u1"
            }),
            env: EnvCtx::default(),
            recv_ts_ms: 4_000,
        })
        .await;
        assert!(!core
            .snapshot()
            .attention
            .iter()
            .any(|a| a.kind == attention::FEISHU_UNREAD
                && a.session_id.as_ref() == Some(&s1.session_id)));
        assert!(super::super::lock(&core.inner.state)
            .feishu_unread_inbox
            .iter()
            .all(|i| i.session_id != s1.session_id));

        // Verify cap at 64 entries drops oldest by `escalated_ms`.
        {
            let mut st = super::super::lock(&core.inner.state);
            st.feishu_unread_inbox.clear();
            for i in 0..70u64 {
                let mut rec = mk_session(&format!("cap-{i}"), None, None, "/tmp/cap");
                rec.state = SessionState::Idle;
                rec.state_since_ms = 10_000 + i;
                st.sessions.insert(rec.session_id.clone(), rec);
            }
        }
        for i in 0..70u64 {
            assert!(core.escalate_feishu_unread_to_inbox(
                &SessionId::new(format!("cap-{i}")),
                10_000 + i,
                &format!("om_cap_{i}"),
                10_500 + i,
                None,
            ));
        }
        assert_eq!(
            super::super::lock(&core.inner.state)
                .feishu_unread_inbox
                .len(),
            64
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn dismiss_all_feishu_unread_clears_only_unread_items_and_blocks_reescalation() {
        let dir =
            std::env::temp_dir().join(format!("starfane-router-dismiss-all-{}", id::new_id("T")));
        let mut cfg = StarfaneConfig::default();
        cfg.paths.tmux = "/usr/bin/false".into();
        cfg.zellij.enabled = false;
        let core = Core::new(&DaemonConfig {
            socket: dir.join("starfane.sock"),
            state_dir: dir.join("state"),
            web_dir: None,
            config: cfg,
            foreground: true,
        })
        .unwrap();

        let mut s_idle_1 = mk_session("da-1", Some("%11"), Some("win-1"), "/tmp/da1");
        s_idle_1.state = SessionState::Idle;
        s_idle_1.state_since_ms = 1_000;
        let mut s_idle_2 = mk_session("da-2", Some("%12"), Some("win-2"), "/tmp/da2");
        s_idle_2.state = SessionState::Error;
        s_idle_2.state_since_ms = 2_000;
        let mut s_perm = mk_session("da-perm", Some("%13"), Some("win-perm"), "/tmp/daperm");
        s_perm.state = SessionState::NeedsPermission;
        s_perm.state_since_ms = 3_000;

        {
            let mut st = super::super::lock(&core.inner.state);
            st.sessions
                .insert(s_idle_1.session_id.clone(), s_idle_1.clone());
            st.sessions
                .insert(s_idle_2.session_id.clone(), s_idle_2.clone());
            st.sessions
                .insert(s_perm.session_id.clone(), s_perm.clone());
            st.pending_away_notices.insert(
                s_idle_1.session_id.clone(),
                super::super::state::PendingAwayItem {
                    session: s_idle_1.clone(),
                    notice: Notice {
                        key: "k-da-1".into(),
                        kind: NoticeKind::TurnComplete,
                        title: "done".into(),
                        body_md: "ok".into(),
                        pipeline_id: None,
                        session_id: Some(s_idle_1.session_id.clone()),
                        review_id: None,
                        actions: Vec::new(),
                        binding_form: Vec::new(),
                        reply_session: None,
                        target_chat_override: None,
                        interactive_prompt: None,
                    },
                    due_ms: 999_999,
                },
            );
            st.away_digest_wake_ms = Some(999_999);
            st.unconfirmed.push(AttentionItem {
                kind: attention::DELIVERY_UNCONFIRMED.into(),
                title: "unconfirmed".into(),
                pipeline_id: None,
                session_id: Some(s_perm.session_id.clone()),
                review_id: None,
                since_ms: 3_100,
            });
        }

        assert!(core.escalate_feishu_unread_to_inbox(
            &s_idle_1.session_id,
            1_000,
            "om_da_1",
            1_100,
            Some("turn 1".into()),
        ));
        assert!(core.escalate_feishu_unread_to_inbox(
            &s_idle_2.session_id,
            2_000,
            "om_da_2",
            2_100,
            Some("turn 2".into()),
        ));

        let before = core.snapshot().attention;
        assert_eq!(
            before
                .iter()
                .filter(|a| a.kind == attention::FEISHU_UNREAD)
                .count(),
            2
        );
        assert!(before.iter().any(|a| a.kind == attention::BLOCKED));
        assert!(before
            .iter()
            .any(|a| a.kind == attention::DELIVERY_UNCONFIRMED));

        let dismissed = core.dismiss_all_feishu_unread();
        assert_eq!(dismissed, 2);

        let after = core.snapshot().attention;
        assert!(!after.iter().any(|a| a.kind == attention::FEISHU_UNREAD));
        // Blockers & delivery_unconfirmed (plus s_idle_2's SessionState::Error BLOCKED) remain untouched!
        assert!(after
            .iter()
            .any(|a| a.kind == attention::BLOCKED
                && a.session_id.as_ref() == Some(&s_perm.session_id)));
        assert!(after
            .iter()
            .any(|a| a.kind == attention::DELIVERY_UNCONFIRMED));

        {
            let st = super::super::lock(&core.inner.state);
            assert!(st.feishu_unread_inbox.is_empty());
            assert!(st.pending_away_notices.is_empty());
            assert_eq!(st.away_digest_wake_ms, None);
            assert_eq!(st.web_seen_turns.get(&s_idle_1.session_id), Some(&1_000));
            assert_eq!(st.web_seen_turns.get(&s_idle_2.session_id), Some(&2_000));
        }

        // Same turn must NEVER re-escalate; newer turn CAN escalate.
        assert!(
            !core
                .should_check_feishu_unread(&s_idle_1.session_id, 1_000)
                .await
        );
        assert!(!core.escalate_feishu_unread_to_inbox(
            &s_idle_1.session_id,
            1_000,
            "om_da_1",
            1_200,
            None,
        ));

        {
            let mut st = super::super::lock(&core.inner.state);
            st.sessions
                .get_mut(&s_idle_1.session_id)
                .unwrap()
                .state_since_ms = 5_000;
        }
        assert!(
            core.should_check_feishu_unread(&s_idle_1.session_id, 5_000)
                .await
        );
        assert!(core.escalate_feishu_unread_to_inbox(
            &s_idle_1.session_id,
            5_000,
            "om_da_1_new",
            5_100,
            None,
        ));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn auto_spawned_suppresses_turn_complete_and_away_digest_while_keeping_escalations() {
        let dir = std::env::temp_dir().join(format!("starfane-router-auto-{}", id::new_id("T")));
        let mut cfg = StarfaneConfig::default();
        cfg.feishu.enabled = true;
        cfg.notify.away_digest_after_secs = 0;
        cfg.notify.cooldown_secs = 0;
        let core = Core::new(&DaemonConfig {
            socket: dir.join("starfane.sock"),
            state_dir: dir.join("state"),
            web_dir: None,
            config: cfg,
            foreground: true,
        })
        .unwrap();
        let mut rx = core.take_notice_rx().unwrap();

        let mk_ev = |sid: &SessionId,
                     pane: Option<&str>,
                     kind: EventKind,
                     confidence: Confidence,
                     native_event: &str,
                     termination_reason: Option<&str>,
                     msg: &str| NormalizedEvent {
            v: PROTO_VERSION,
            id: EventId::new(id::new_id("E")),
            ts_ms: id::now_ms(),
            agent: AgentKind::Agy,
            custom_agent: None,
            kind,
            confidence,
            session_id: sid.clone(),
            subagent_id: None,
            pane: pane.map(PaneId::new),
            cwd: Some("/tmp/proj".into()),
            model: None,
            native_event: native_event.into(),
            transcript_path: None,
            bind_token: None,
            detail: EventDetail {
                last_message: Some(msg.to_string()),
                termination_reason: termination_reason.map(str::to_string),
                ..EventDetail::default()
            },
        };

        // 1. Explicitly auto-spawned local session (`mark_auto_spawned`).
        let mut s_auto = mk_session(
            "auto-uuid-1",
            Some("%101"),
            Some("starfane-sessions-agy-1"),
            "/tmp/proj",
        );
        s_auto.tmux_target = Some("starfane-sessions:0.0".into());

        // 2. Fallback session detected only via `starfane-sessions` tmux target (e.g. fresh restart / peer).
        let mut s_starfane_group = mk_session(
            "group-uuid-2",
            Some("%102"),
            Some("starfane-sessions-codex-1"),
            "/tmp/proj",
        );
        s_starfane_group.tmux_target = Some("starfane-sessions:1.0".into());

        // 3. Remote SSH auto-spawned session with heuristic TurnComplete.
        let mut s_remote_auto =
            mk_session("ssh-1:auto-3", Some("ssh-1:%103"), Some("work-1"), "/srv/p");
        s_remote_auto.host_id = Some(HostId::new("ssh-1"));
        s_remote_auto.tmux_target = Some("work:0.0".into());

        // 4. Normal user session (`agent-session`) must still notify.
        let mut s_user = mk_session(
            "user-uuid-4",
            Some("%104"),
            Some("agent-session-main"),
            "/tmp/proj",
        );
        s_user.tmux_target = Some("agent-session:0.0".into());

        // 5. Feishu P2P fallback session (even if spawned via SpawnSession / marked auto_spawned) must notify.
        let mut s_p2p = mk_session(
            "p2p-uuid-5",
            Some("%105"),
            Some("starfane-p2p-feishu-p2p"),
            "/tmp/proj",
        );
        s_p2p.tmux_target = Some("starfane-p2p:0.0".into());

        {
            let mut st = super::super::lock(&core.inner.state);
            st.sessions
                .insert(s_auto.session_id.clone(), s_auto.clone());
            st.mark_auto_spawned(&s_auto.session_id, s_auto.pane.as_ref());
            st.sessions.insert(
                s_starfane_group.session_id.clone(),
                s_starfane_group.clone(),
            );
            st.sessions
                .insert(s_remote_auto.session_id.clone(), s_remote_auto.clone());
            st.mark_auto_spawned(&s_remote_auto.session_id, s_remote_auto.pane.as_ref());
            st.sessions
                .insert(s_user.session_id.clone(), s_user.clone());
            st.sessions.insert(s_p2p.session_id.clone(), s_p2p.clone());
            st.mark_auto_spawned(&s_p2p.session_id, s_p2p.pane.as_ref());
            st.feishu_p2p_fallback = Some(super::super::state::FeishuP2pFallbackBinding {
                chat_id: "oc_p2p_1".into(),
                pane_id: s_p2p.pane.clone(),
                session_id: s_p2p.session_id.clone(),
                updated_ms: 1000,
            });
        }

        // Routine TurnComplete / NO_TOOL_CALL for auto-spawned local, starfane-sessions group, and remote SSH must stay silent.
        core.on_session_event(
            &s_auto,
            &mk_ev(
                &s_auto.session_id,
                Some("%101"),
                EventKind::TurnComplete,
                Confidence::Exact,
                "Stop",
                Some("NO_TOOL_CALL"),
                "auto task done",
            ),
            None,
            false,
        )
        .await;
        core.on_session_event(
            &s_starfane_group,
            &mk_ev(
                &s_starfane_group.session_id,
                Some("%102"),
                EventKind::TurnComplete,
                Confidence::Exact,
                "Stop",
                Some("NO_TOOL_CALL"),
                "group task done",
            ),
            None,
            false,
        )
        .await;
        core.on_session_event(
            &s_remote_auto,
            &mk_ev(
                &s_remote_auto.session_id,
                Some("ssh-1:%103"),
                EventKind::TurnComplete,
                Confidence::Heuristic,
                "tmux_idle_heuristic",
                None,
                "remote auto idle",
            ),
            None,
            false,
        )
        .await;

        // Even direct away-digest enqueue + flush must reject auto-spawned sessions.
        let dummy = build_notice_with_output(
            NoticeKind::TurnComplete,
            &s_auto,
            &mk_ev(
                &s_auto.session_id,
                Some("%101"),
                EventKind::TurnComplete,
                Confidence::Exact,
                "Stop",
                Some("NO_TOOL_CALL"),
                "auto digest attempt",
            ),
            Some("auto digest attempt"),
        );
        assert!(core
            .enqueue_away_turn_complete_at(s_auto.clone(), dummy, 1_000, 0)
            .is_none());
        core.flush_away_digest().await;
        assert!(super::super::lock(&core.inner.state)
            .pending_away_notices
            .is_empty());
        assert!(
            rx.try_recv().is_err(),
            "auto-spawned TurnComplete must not emit any notice"
        );

        // Explicit human escalations (`NeedsPermission`, `NeedsInput`, `Error`) must still deliver.
        core.on_session_event(
            &s_auto,
            &mk_ev(
                &s_auto.session_id,
                Some("%101"),
                EventKind::NeedsPermission,
                Confidence::Exact,
                "PermissionRequest",
                None,
                "Approve bash?",
            ),
            None,
            false,
        )
        .await;
        let perm = rx.try_recv().expect("NeedsPermission must notify");
        assert_eq!(perm.kind, NoticeKind::Blocked);

        core.on_session_event(
            &s_auto,
            &mk_ev(
                &s_auto.session_id,
                Some("%101"),
                EventKind::NeedsInput,
                Confidence::Exact,
                "Notification",
                None,
                "Need user choice",
            ),
            None,
            false,
        )
        .await;
        let input = rx.try_recv().expect("NeedsInput must notify");
        assert_eq!(input.kind, NoticeKind::Blocked);

        core.on_session_event(
            &s_auto,
            &mk_ev(
                &s_auto.session_id,
                Some("%101"),
                EventKind::Error,
                Confidence::Exact,
                "StopFailure",
                None,
                "API failure",
            ),
            None,
            false,
        )
        .await;
        let err_notice = rx.try_recv().expect("Error must notify");
        assert_eq!(err_notice.kind, NoticeKind::Error);

        // Feishu reply waiter allows 1 round-trip reply for an auto-spawned session, then suppresses again.
        core.mark_feishu_reply_waiter(Some(&s_auto.session_id), s_auto.pane.as_ref());
        core.on_session_event(
            &s_auto,
            &mk_ev(
                &s_auto.session_id,
                Some("%101"),
                EventKind::TurnComplete,
                Confidence::Exact,
                "Stop",
                Some("NO_TOOL_CALL"),
                "explicit feishu reply",
            ),
            None,
            false,
        )
        .await;
        let waiter_notice = rx.try_recv().expect("Feishu reply waiter must notify once");
        assert_eq!(waiter_notice.kind, NoticeKind::TurnComplete);
        assert!(waiter_notice.body_md.contains("explicit feishu reply"));

        core.on_session_event(
            &s_auto,
            &mk_ev(
                &s_auto.session_id,
                Some("%101"),
                EventKind::TurnComplete,
                Confidence::Exact,
                "Stop",
                Some("NO_TOOL_CALL"),
                "follow-up autonomous turn",
            ),
            None,
            false,
        )
        .await;
        core.flush_away_digest().await;
        assert!(
            rx.try_recv().is_err(),
            "subsequent autonomous TurnComplete must stay suppressed"
        );

        // P2P fallback session still delivers TurnComplete to its override chat.
        core.on_session_event(
            &s_p2p,
            &mk_ev(
                &s_p2p.session_id,
                Some("%105"),
                EventKind::TurnComplete,
                Confidence::Exact,
                "Stop",
                Some("NO_TOOL_CALL"),
                "p2p reply",
            ),
            None,
            false,
        )
        .await;
        let p2p_notice = rx.try_recv().expect("P2P fallback must still notify");
        assert_eq!(p2p_notice.kind, NoticeKind::TurnComplete);
        assert_eq!(p2p_notice.target_chat_override.as_deref(), Some("oc_p2p_1"));

        // Normal user session still notifies via away_digest.
        core.on_session_event(
            &s_user,
            &mk_ev(
                &s_user.session_id,
                Some("%104"),
                EventKind::TurnComplete,
                Confidence::Exact,
                "Stop",
                Some("NO_TOOL_CALL"),
                "user session done",
            ),
            None,
            false,
        )
        .await;
        core.flush_away_digest().await;
        let user_notice = rx.try_recv().expect("normal user TurnComplete must notify");
        assert_eq!(user_notice.kind, NoticeKind::TurnComplete);
        assert!(user_notice.body_md.contains("user session done"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn subagent_never_emits_notifications_including_agy_errors_and_direct_notify() {
        let dir = std::env::temp_dir().join(format!("starfane-router-sub-{}", id::new_id("T")));
        let mut cfg = StarfaneConfig::default();
        cfg.feishu.enabled = true;
        cfg.notify.away_digest_after_secs = 0;
        cfg.notify.cooldown_secs = 0;
        let core = Core::new(&DaemonConfig {
            socket: dir.join("starfane.sock"),
            state_dir: dir.join("state"),
            web_dir: None,
            config: cfg,
            foreground: true,
        })
        .unwrap();
        let mut rx = core.take_notice_rx().unwrap();

        let mk_ev = |sid: &SessionId,
                     agent: AgentKind,
                     pane: Option<&str>,
                     kind: EventKind,
                     native_event: &str,
                     msg: &str| NormalizedEvent {
            v: PROTO_VERSION,
            id: EventId::new(id::new_id("E")),
            ts_ms: id::now_ms(),
            agent,
            custom_agent: None,
            kind,
            confidence: Confidence::Exact,
            session_id: sid.clone(),
            subagent_id: None,
            pane: pane.map(PaneId::new),
            cwd: Some("/tmp/proj".into()),
            model: Some("gemini-4-neon-xhigh".into()),
            native_event: native_event.into(),
            transcript_path: None,
            bind_token: None,
            detail: EventDetail {
                last_message: Some(msg.to_string()),
                error: (kind == EventKind::Error).then(|| msg.to_string()),
                ..EventDetail::default()
            },
        };

        let mut parent = mk_session("root-parent-1", Some("%12"), Some("learning"), "/tmp/proj");
        parent.agent = AgentKind::Agy;

        let mut s_sub = mk_session("sub-agy-1", Some("%12"), Some("research"), "/tmp/proj");
        s_sub.agent = AgentKind::Agy;
        s_sub.is_subagent = true;
        s_sub.parent_session_id = Some(parent.session_id.clone());
        s_sub.state = SessionState::Error;

        {
            let mut st = super::super::lock(&core.inner.state);
            st.sessions
                .insert(parent.session_id.clone(), parent.clone());
            st.sessions.insert(s_sub.session_id.clone(), s_sub.clone());
        }

        // Subagent events (including AGY folded error) must emit 0 notices regardless of `is_sub` arg.
        for &is_sub_flag in &[true, false] {
            for (kind, native, msg) in [
                (EventKind::Error, "error", "API error: EOF"),
                (EventKind::TurnComplete, "stop", "subagent finished"),
                (EventKind::NeedsPermission, "PermissionRequest", "Approve?"),
                (EventKind::NeedsInput, "Notification", "Need input"),
            ] {
                core.on_session_event(
                    &s_sub,
                    &mk_ev(
                        &s_sub.session_id,
                        AgentKind::Agy,
                        Some("%12"),
                        kind,
                        native,
                        msg,
                    ),
                    None,
                    is_sub_flag,
                )
                .await;
            }
        }
        assert!(
            rx.try_recv().is_err(),
            "subagent events must not emit outbound notices"
        );

        // Recovery alerts for subagents must emit 0 notices.
        let err_ev = mk_ev(
            &s_sub.session_id,
            AgentKind::Agy,
            Some("%12"),
            EventKind::Error,
            "error",
            "API error: EOF",
        );
        core.notify_recovery_alert(&s_sub, &err_ev, Some("retry skipped"), true)
            .await;
        assert!(
            rx.try_recv().is_err(),
            "subagent recovery alerts must not emit outbound notices"
        );

        // Away digest enqueue/flush must reject subagents, even if manually queued in state.
        let sub_notice = build_notice_with_output(
            NoticeKind::TurnComplete,
            &s_sub,
            &mk_ev(
                &s_sub.session_id,
                AgentKind::Agy,
                Some("%12"),
                EventKind::TurnComplete,
                "stop",
                "subagent idle",
            ),
            Some("subagent idle"),
        );
        assert!(core
            .enqueue_away_turn_complete_at(s_sub.clone(), sub_notice.clone(), 1_000, 0)
            .is_none());
        {
            let mut s_sub_idle = s_sub.clone();
            s_sub_idle.state = SessionState::Idle;
            let mut st = super::super::lock(&core.inner.state);
            st.sessions
                .insert(s_sub_idle.session_id.clone(), s_sub_idle.clone());
            st.pending_away_notices.insert(
                s_sub_idle.session_id.clone(),
                super::super::state::PendingAwayItem {
                    session: s_sub_idle,
                    notice: sub_notice.clone(),
                    due_ms: 0,
                },
            );
        }
        core.flush_away_digest().await;
        assert!(
            rx.try_recv().is_err(),
            "subagent away-digest items must not emit outbound notices"
        );

        // Direct `Core::notify` must suppress any notice linked to a subagent session.
        core.notify(sub_notice);
        assert!(
            rx.try_recv().is_err(),
            "direct Core::notify must suppress notices for subagent sessions"
        );

        // Positive control 1: Claude/Codex parent session receiving `NeedsPermission` with `is_sub=true` STILL notifies.
        let mut claude_parent = mk_session(
            "claude-parent-1",
            Some("%20"),
            Some("claude-main"),
            "/tmp/proj",
        );
        claude_parent.agent = AgentKind::Claude;
        claude_parent.state = SessionState::NeedsPermission;
        {
            let mut st = super::super::lock(&core.inner.state);
            st.sessions
                .insert(claude_parent.session_id.clone(), claude_parent.clone());
        }
        core.on_session_event(
            &claude_parent,
            &mk_ev(
                &claude_parent.session_id,
                AgentKind::Claude,
                Some("%20"),
                EventKind::NeedsPermission,
                "PermissionRequest",
                "Approve bash?",
            ),
            None,
            true,
        )
        .await;
        let perm = rx
            .try_recv()
            .expect("parent NeedsPermission routed with is_sub=true must still notify");
        assert_eq!(perm.kind, NoticeKind::Blocked);

        // Positive control 2: Normal root AGY session emitting `Error` STILL notifies.
        core.on_session_event(
            &parent,
            &mk_ev(
                &parent.session_id,
                AgentKind::Agy,
                Some("%12"),
                EventKind::Error,
                "error",
                "root API error",
            ),
            None,
            false,
        )
        .await;
        let root_err = rx.try_recv().expect("root session Error must still notify");
        assert_eq!(root_err.kind, NoticeKind::Error);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn non_tmux_background_sessions_suppress_all_notifications_and_attention() {
        let dir = std::env::temp_dir().join(format!("starfane-router-nontmux-{}", id::new_id("T")));
        let mut cfg = StarfaneConfig::default();
        cfg.paths.tmux = "/usr/bin/false".into();
        cfg.zellij.enabled = false;
        cfg.feishu.enabled = true;
        cfg.notify.away_digest_after_secs = 0;
        cfg.notify.cooldown_secs = 0;
        let core = Core::new(&DaemonConfig {
            socket: dir.join("starfane.sock"),
            state_dir: dir.join("state"),
            web_dir: None,
            config: cfg,
            foreground: true,
        })
        .unwrap();
        let mut rx = core.take_notice_rx().unwrap();

        let mk_ev = |sid: &SessionId,
                     pane: Option<&str>,
                     kind: EventKind,
                     native_event: &str,
                     msg: &str| NormalizedEvent {
            v: PROTO_VERSION,
            id: EventId::new(id::new_id("E")),
            ts_ms: id::now_ms(),
            agent: AgentKind::Codex,
            custom_agent: None,
            kind,
            confidence: Confidence::Exact,
            session_id: sid.clone(),
            subagent_id: None,
            pane: pane.map(PaneId::new),
            cwd: Some("/Users/demo/Documents/Codex/2026-12-24/new-chat-7".into()),
            model: Some("gpt-6.3-astra".into()),
            native_event: native_event.into(),
            transcript_path: None,
            bind_token: None,
            detail: EventDetail {
                last_message: Some(msg.to_string()),
                error: (kind == EventKind::Error).then(|| msg.to_string()),
                ..EventDetail::default()
            },
        };

        // 1. Codex Desktop / non-tmux background session (pane: None, tmux_target: None).
        let mut s_desktop = mk_session(
            "01a2a6c4-cb81-7212-9c79-5bea4005ee9d",
            None,
            None,
            "/Users/demo/Documents/Codex/2026-12-24/new-chat-7",
        );
        s_desktop.state = SessionState::NeedsPermission;

        // 2. Real tmux session as positive control.
        let mut s_tmux = mk_session("tmux-codex-1", Some("%42"), Some("dev-api"), "/tmp/api");
        s_tmux.discovered_only = false;
        s_tmux.state = SessionState::NeedsPermission;

        {
            let mut st = super::super::lock(&core.inner.state);
            st.sessions
                .insert(s_desktop.session_id.clone(), s_desktop.clone());
            st.sessions
                .insert(s_tmux.session_id.clone(), s_tmux.clone());
        }

        // Attention (Web Inbox) must ignore non-tmux background session while keeping real tmux session.
        let att = core.snapshot().attention;
        assert!(
            !att.iter()
                .any(|a| a.session_id.as_ref() == Some(&s_desktop.session_id)),
            "non-tmux background session must not surface in attention: {att:?}"
        );
        assert!(
            att.iter()
                .any(|a| a.session_id.as_ref() == Some(&s_tmux.session_id)),
            "real tmux blocked session must still surface in attention"
        );

        // TurnComplete, NeedsPermission, NeedsInput, Error, recovery alerts, and away digest must all emit 0 notices.
        for (kind, native, msg) in [
            (
                EventKind::NeedsPermission,
                "PermissionRequest",
                "Approve exec?",
            ),
            (EventKind::NeedsInput, "Notification", "Need input"),
            (EventKind::Error, "StopFailure", "Transient failure"),
            (EventKind::TurnComplete, "Stop", "Turn done"),
        ] {
            core.on_session_event(
                &s_desktop,
                &mk_ev(&s_desktop.session_id, None, kind, native, msg),
                None,
                false,
            )
            .await;
        }
        let err_ev = mk_ev(
            &s_desktop.session_id,
            None,
            EventKind::Error,
            "StopFailure",
            "API error",
        );
        core.notify_recovery_alert(&s_desktop, &err_ev, Some("retry skipped"), true)
            .await;

        let away_notice = build_notice_with_output(
            NoticeKind::TurnComplete,
            &s_desktop,
            &mk_ev(
                &s_desktop.session_id,
                None,
                EventKind::TurnComplete,
                "Stop",
                "desktop idle",
            ),
            Some("desktop idle"),
        );
        assert!(core
            .enqueue_away_turn_complete_at(s_desktop.clone(), away_notice, 1_000, 0)
            .is_none());
        core.flush_away_digest().await;
        assert!(
            rx.try_recv().is_err(),
            "non-tmux background session must never emit outbound notifications"
        );

        // Positive control: explicit Feishu reply waiter on a session still delivers 1 round-trip reply.
        core.mark_feishu_reply_waiter(Some(&s_desktop.session_id), None);
        core.on_session_event(
            &s_desktop,
            &mk_ev(
                &s_desktop.session_id,
                None,
                EventKind::TurnComplete,
                "Stop",
                "explicit reply",
            ),
            None,
            false,
        )
        .await;
        let waiter_notice = rx
            .try_recv()
            .expect("explicit Feishu reply waiter must still deliver");
        assert!(waiter_notice.body_md.contains("explicit reply"));

        // Positive control: real tmux session NeedsPermission still notifies.
        core.on_session_event(
            &s_tmux,
            &mk_ev(
                &s_tmux.session_id,
                Some("%42"),
                EventKind::NeedsPermission,
                "PermissionRequest",
                "Approve bash?",
            ),
            None,
            false,
        )
        .await;
        let tmux_perm = rx
            .try_recv()
            .expect("real tmux NeedsPermission must still notify");
        assert_eq!(tmux_perm.kind, NoticeKind::Blocked);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn turn_complete_records_turn_unread_immediately_and_escalates_or_clears() {
        let dir = std::env::temp_dir().join(format!("starfane-turn-unread-{}", id::new_id("T")));
        let mut cfg = StarfaneConfig::default();
        cfg.feishu.enabled = true;
        cfg.notify.away_digest_after_secs = 600;
        cfg.notify.cooldown_secs = 0;
        let core = Core::new(&DaemonConfig {
            socket: dir.join("starfane.sock"),
            state_dir: dir.join("state"),
            web_dir: None,
            config: cfg,
            foreground: true,
        })
        .unwrap();
        let mut rx = core.take_notice_rx().unwrap();

        let mk_turn_ev = |sid: &SessionId, pane: &str, msg: &str| NormalizedEvent {
            v: PROTO_VERSION,
            id: EventId::new(id::new_id("E")),
            ts_ms: id::now_ms(),
            agent: AgentKind::Agy,
            custom_agent: None,
            kind: EventKind::TurnComplete,
            confidence: Confidence::Exact,
            session_id: sid.clone(),
            subagent_id: None,
            pane: Some(PaneId::new(pane)),
            cwd: Some("/Users/wujie/Work/workflow".into()),
            model: None,
            native_event: "AfterAgent".into(),
            transcript_path: None,
            bind_token: None,
            detail: EventDetail {
                last_message: Some(msg.to_string()),
                ..EventDetail::default()
            },
        };

        let mut s1 = mk_session(
            "turn-u1",
            Some("%61"),
            Some("win-1"),
            "/Users/wujie/Work/workflow",
        );
        s1.state = SessionState::Idle;
        s1.state_since_ms = 10_000;
        let mut s2 = mk_session(
            "turn-u2",
            Some("%62"),
            Some("win-2"),
            "/Users/wujie/Work/workflow",
        );
        s2.state = SessionState::Idle;
        s2.state_since_ms = 20_000;
        let mut s_feishu = mk_session(
            "turn-waiter",
            Some("%63"),
            Some("win-3"),
            "/Users/wujie/Work/workflow",
        );
        s_feishu.state = SessionState::Idle;
        s_feishu.state_since_ms = 30_000;
        {
            let mut st = super::super::lock(&core.inner.state);
            st.sessions.insert(s1.session_id.clone(), s1.clone());
            st.sessions.insert(s2.session_id.clone(), s2.clone());
            st.sessions
                .insert(s_feishu.session_id.clone(), s_feishu.clone());
        }

        // 1. Normal TurnComplete immediately enters Web Inbox as TURN_UNREAD and queues 10-min Feishu notice.
        core.on_session_event(
            &s1,
            &mk_turn_ev(&s1.session_id, "%61", "第一轮回复"),
            None,
            false,
        )
        .await;
        assert!(
            rx.try_recv().is_err(),
            "normal TurnComplete must wait 10 min before pushing to Feishu"
        );
        let attn1 = core.snapshot().attention;
        assert!(
            attn1.iter().any(|a| a.kind == attention::TURN_UNREAD
                && a.session_id.as_ref() == Some(&s1.session_id)),
            "expected immediate TURN_UNREAD in Web attention, got: {attn1:?}"
        );
        assert!(super::super::lock(&core.inner.state)
            .pending_away_notices
            .contains_key(&s1.session_id));

        // 2. Reading s1 on Web clears TURN_UNREAD immediately AND cancels the 10-min Feishu push.
        let seen_out = core
            .mark_session_seen(&s1.session_id, Some(10_000), true)
            .unwrap();
        assert!(seen_out.suppressed_pending);
        assert!(!core
            .snapshot()
            .attention
            .iter()
            .any(|a| a.session_id.as_ref() == Some(&s1.session_id)));
        core.flush_away_digest_at(id::now_ms() + 601_000, false)
            .await;
        assert!(
            rx.try_recv().is_err(),
            "Web-read session must never push to Feishu after 10 min"
        );

        // 3. Unread s2 stays in TURN_UNREAD, pushes to Feishu after 10 min without duplicating cards,
        //    upgrades in-place to FEISHU_UNREAD if unread on Feishu, and clears if read on Feishu.
        core.on_session_event(
            &s2,
            &mk_turn_ev(&s2.session_id, "%62", "待阅输出"),
            None,
            false,
        )
        .await;
        let due_ms = super::super::lock(&core.inner.state)
            .pending_away_notices
            .get(&s2.session_id)
            .expect("s2 away notice queued")
            .due_ms;
        core.flush_away_digest_at(due_ms + 1, false).await;
        let pushed = rx
            .try_recv()
            .expect("unread session must push to Feishu after 10 min");
        assert!(pushed.body_md.contains("待阅输出"));
        let attn_after_push: Vec<_> = core
            .snapshot()
            .attention
            .into_iter()
            .filter(|a| a.session_id.as_ref() == Some(&s2.session_id))
            .collect();
        assert_eq!(
            attn_after_push.len(),
            1,
            "must not duplicate Inbox card at 10m push"
        );
        assert_eq!(attn_after_push[0].kind, attention::TURN_UNREAD);

        assert!(core.escalate_feishu_unread_to_inbox(
            &s2.session_id,
            20_000,
            "om_feishu_msg_2",
            due_ms + 1,
            None,
        ));
        let attn_upgraded: Vec<_> = core
            .snapshot()
            .attention
            .into_iter()
            .filter(|a| a.session_id.as_ref() == Some(&s2.session_id))
            .collect();
        assert_eq!(attn_upgraded.len(), 1);
        assert_eq!(attn_upgraded[0].kind, attention::FEISHU_UNREAD);

        assert!(core.clear_feishu_unread_for_turn(&s2.session_id, 20_000));
        assert!(!core
            .snapshot()
            .attention
            .iter()
            .any(|a| a.session_id.as_ref() == Some(&s2.session_id)));

        // 4. Direct Feishu conversation (`feishu_reply_waiter`) pushes with 0 delay and does not inject TURN_UNREAD.
        core.mark_feishu_reply_waiter(Some(&s_feishu.session_id), s_feishu.pane.as_ref());
        core.on_session_event(
            &s_feishu,
            &mk_turn_ev(&s_feishu.session_id, "%63", "飞书直连秒回"),
            None,
            false,
        )
        .await;
        let fast_reply = rx
            .try_recv()
            .expect("Feishu reply waiter must push immediately");
        assert!(fast_reply.body_md.contains("飞书直连秒回"));
        assert!(!core
            .snapshot()
            .attention
            .iter()
            .any(|a| a.session_id.as_ref() == Some(&s_feishu.session_id)));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
