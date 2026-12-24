//! Persistent daemon state (serialized as `<state>/state.json`).

use serde::{Deserialize, Serialize};
use starfane_proto::*;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct AutoSpawnPolicyOverride {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_suspend_mins: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_awake_idle_per_host: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suspended_archive_hours: Option<u64>,
}

pub const MAX_CHECKPOINTS_PER_SESSION: usize = 40;
pub const MAX_CHECKPOINT_SESSIONS: usize = 120;
pub const ENDED_SESSION_RETENTION_MS: u64 = 24 * 3_600_000;
pub const ENDED_SUBAGENT_RETENTION_MS: u64 = 2 * 3_600_000;
pub const DISCOVERED_ONLY_ENDED_RETENTION_MS: u64 = 6 * 3_600_000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionCheckpoint {
    pub id: String,
    pub session_id: SessionId,
    pub created_ms: u64,
    pub prompt_preview: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_hint: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_root: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tree_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
}

/// Runtime-only protection against stale `ps` argv / unchanged transcript / TUI repaint
/// overwriting a freshly switched model or reasoning effort.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ModelSwitchPin {
    pub switched_at_ms: u64,
    pub prev_model: Option<String>,
    pub prev_effort: Option<String>,
    pub baseline_transcript_len: Option<u64>,
    pub inplace_slash: bool,
}

/// Active conversation-cut watermark after an in-place native `/rewind` on append-only JSONL
/// agents (AGY / Claude Code) so Reading Mode immediately hides rewound turns until a new post-rewind
/// prompt arrives or the underlying log is rewritten.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingRewindCut {
    /// 1-based non-synthetic user turn index to hide (this turn and everything after it).
    pub cut_before_user_turn: usize,
    #[serde(default)]
    pub total_messages_at_rewind: usize,
    #[serde(default)]
    pub transcript_file_len: u64,
    pub cut_ms: u64,
}

#[derive(Debug, Clone)]
pub(crate) struct PendingAwayItem {
    pub session: SessionRecord,
    pub notice: crate::notice::Notice,
    pub due_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct InboxEntry {
    pub item: InboxItem,
    #[serde(default)]
    pub delivered: bool,
    /// Pointer not yet confirmed; retry L2 on the next idle transition.
    #[serde(default)]
    pub poke_pending: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct StoredArtifact {
    pub payload: ArtifactPayload,
    #[serde(default)]
    pub project_root: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct StoredReview {
    pub record: ReviewRecord,
    pub project_root: String,
    /// Tree G2 verifies against (worktree or project root).
    pub repo_dir: String,
    pub reviewer: AuthorRef,
    #[serde(default)]
    pub pipeline_id: Option<PipelineId>,
    /// Session currently asked to falsify (if any).
    #[serde(default)]
    pub falsifier_session: Option<SessionId>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum BindPurpose {
    Stage {
        pipeline_id: PipelineId,
        stage: StageKind,
    },
    Falsifier {
        review_id: ReviewId,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct PendingBind {
    pub purpose: BindPurpose,
    pub agent: AgentKind,
    #[serde(default)]
    pub pane: Option<PaneId>,
    /// Filled once the spawned session's first hook arrives.
    #[serde(default)]
    pub session_id: Option<SessionId>,
    pub created_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct WorktreeInfo {
    pub path: String,
    pub branch: String,
    pub base: String,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct PaneWatch {
    pub last_hash: u64,
    pub stable_ticks: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct NotifierThreadEntry {
    pub notifier_id: String,
    pub thread_key: String,
    pub chat_id: String,
    pub root_message_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_thread_id: Option<String>,
    pub active_session_id: SessionId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pane_id: Option<PaneId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tmux_target: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_id: Option<String>,
    #[serde(default)]
    pub anchor_sig: String,
    #[serde(default)]
    pub created_ms: u64,
    #[serde(default)]
    pub updated_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct FeishuP2pFallbackBinding {
    pub chat_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pane_id: Option<PaneId>,
    pub session_id: SessionId,
    #[serde(default)]
    pub updated_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub(crate) struct FeishuUnreadInboxItem {
    pub session_id: SessionId,
    pub state_since_ms: u64,
    pub message_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub sent_ms: u64,
    pub escalated_ms: u64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub(crate) struct State {
    #[serde(default)]
    pub sessions: BTreeMap<SessionId, SessionRecord>,
    #[serde(default)]
    pub pipelines: BTreeMap<PipelineId, PipelineSpec>,
    #[serde(default)]
    pub handoffs: BTreeMap<HandoffId, HandoffPacket>,
    #[serde(default)]
    pub inbox: BTreeMap<SessionId, Vec<InboxEntry>>,
    #[serde(default)]
    pub artifacts: BTreeMap<ArtifactId, StoredArtifact>,
    #[serde(default)]
    pub reviews: BTreeMap<ReviewId, StoredReview>,
    #[serde(default)]
    pub binds: BTreeMap<BindToken, PendingBind>,
    #[serde(default)]
    pub worktrees: BTreeMap<PipelineId, WorktreeInfo>,
    #[serde(default)]
    pub feishu_muted_until: Option<u64>,
    #[serde(default)]
    pub global_mute_until_ms: Option<u64>,
    #[serde(default)]
    pub channel_mutes: BTreeMap<String, u64>,
    /// Feishu message id → pipeline (thread routing).
    #[serde(default)]
    pub feishu_msgs: BTreeMap<String, PipelineId>,
    /// Feishu session-notification card message id → session reply target (bounded to 512 entries).
    #[serde(default)]
    pub feishu_session_msgs: BTreeMap<String, crate::notice::SessionReplyTarget>,
    /// Insertion order for bounded pruning of `feishu_session_msgs`.
    #[serde(default)]
    pub feishu_session_msg_order: Vec<String>,
    /// Session id → root Feishu message id for continuous per-session thread replies (bounded to 512 entries).
    #[serde(default)]
    pub feishu_session_threads: BTreeMap<SessionId, String>,
    /// Insertion order for bounded pruning of `feishu_session_threads`.
    #[serde(default)]
    pub feishu_session_thread_order: Vec<SessionId>,
    /// Unified per-workspace/pane thread registry keyed by `"{notifier_id}|{thread_key}"` (bounded to 512).
    #[serde(default)]
    pub notifier_threads: BTreeMap<String, NotifierThreadEntry>,
    #[serde(default)]
    pub notifier_thread_order: Vec<String>,
    /// Dedicated local session bound to P2P Feishu fallback messages.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub feishu_p2p_fallback: Option<FeishuP2pFallbackBinding>,
    #[serde(default)]
    pub unconfirmed: Vec<AttentionItem>,
    /// Persisted Feishu turn-complete notices escalated to the Web Inbox while unread.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub feishu_unread_inbox: Vec<FeishuUnreadInboxItem>,
    /// Persisted mutable host display names (`HostId -> display_name`).
    #[serde(default)]
    pub host_display_names: HashMap<HostId, String>,
    /// Managed Mutagen sync sessions keyed by Mutagen sync name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub syncs: BTreeMap<String, crate::sync::ManagedSyncRecord>,
    /// Agent/system auto-spawned root session IDs (governed by idle auto-suspend + LRU cap).
    #[serde(default, skip_serializing_if = "HashSet::is_empty")]
    pub auto_spawned_sessions: HashSet<SessionId>,
    /// Agent/system auto-spawned tmux/zellij pane IDs (survives legacy -> real session ID swaps).
    #[serde(default, skip_serializing_if = "HashSet::is_empty")]
    pub auto_spawned_panes: HashSet<PaneId>,
    /// Optional Web UI runtime override for auto-spawned idle auto-suspend & LRU cap.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_spawn_policy_override: Option<AutoSpawnPolicyOverride>,
    /// Per-session pre-turn & pre-rewind workspace checkpoints (`session_id -> chronological list`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub session_checkpoints: BTreeMap<SessionId, Vec<SessionCheckpoint>>,
    /// Per-session active transcript truncation watermark after in-place rewind on append-only logs.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub pending_rewind_cuts: BTreeMap<SessionId, PendingRewindCut>,
    /// Live runtime status table for local + federated remote hosts.
    #[serde(skip)]
    pub hosts: HashMap<HostId, HostRecord>,
    /// (session, kind) → last notice ms.
    #[serde(skip)]
    pub cooldown: HashMap<(SessionId, EventKind), u64>,
    /// Sessions / panes awaiting an immediate Feishu round-trip reply (`"s:<sid>"` / `"p:<pane>"` -> deadline_ms).
    #[serde(skip)]
    pub feishu_reply_waiters: HashMap<String, u64>,
    /// Cross-session 30s notice content dedup: `(agent, norm_cwd, pane_or_empty, kind, norm_body_prefix_120) -> last_sent_ms`.
    #[serde(skip)]
    pub notice_fingerprints:
        HashMap<(AgentKind, String, String, crate::notice::NoticeKind, String), u64>,
    /// cwd → git root cache.
    #[serde(skip)]
    pub git_roots: HashMap<String, Option<String>>,
    /// Per-pane output hash tracker for `discovered_only` legacy sessions.
    #[serde(skip)]
    pub pane_watch: HashMap<PaneId, PaneWatch>,
    /// Deduplication cache for `mirror_tmux_status` (`@starfane_state` / `@agent_state` etc.).
    #[serde(skip)]
    pub last_mirrored_tmux: HashMap<PaneId, (SessionState, Option<StageKind>, Option<PipelineId>)>,
    /// Coalesced turn-complete notices waiting for their per-session away-digest deadline.
    #[serde(skip)]
    pub pending_away_notices: BTreeMap<SessionId, PendingAwayItem>,
    /// Next scheduled away-digest timer wake deadline (ms since epoch), if armed.
    #[serde(skip)]
    pub away_digest_wake_ms: Option<u64>,
    /// Monotonic generation counter used to ignore superseded away-digest timers.
    #[serde(skip)]
    pub away_digest_gen: u64,
    /// Web UI turn read-receipts: `session_id -> highest state_since_ms` seen in foreground Web UI.
    #[serde(skip)]
    pub web_seen_turns: HashMap<SessionId, u64>,
    /// Web UI active-watching presence: `session_id -> last active foreground Web view timestamp ms`.
    #[serde(skip)]
    pub web_presence: HashMap<SessionId, u64>,
    /// Sliding window timestamps (ms) of outbound Feishu notices for burst rate limiting.
    #[serde(skip)]
    pub feishu_sent_ms: VecDeque<u64>,
    /// Timestamp (ms) when a rate-limit summary notice was last emitted for the current window.
    #[serde(skip)]
    pub feishu_rate_warned_window_ms: Option<u64>,
    /// Per-session live model-switch pin protecting against stale discovery/transcript overwrites.
    #[serde(skip)]
    pub model_switch_pins: HashMap<SessionId, ModelSwitchPin>,
    /// Insertion order for bounded pruning of `feishu_msgs` (max 2,048 entries).
    #[serde(skip)]
    pub feishu_msg_order: VecDeque<String>,
    /// Secondary O(1) index from external message / thread IDs (`root_message_id`,
    /// `external_thread_id`) to `notifier_threads` map key.
    #[serde(skip)]
    pub notifier_threads_by_ext: HashMap<String, String>,
    /// Handoff IDs whose `body_md` has been demoted to cold SQLite storage (`Done > 24h`, >2 KiB).
    #[serde(skip)]
    pub cold_handoff_ids: HashSet<HandoffId>,
}

/// Lightweight clone of ONLY the serialized fields of `State` so snapshot serialization and
/// `fsync` run on `spawn_blocking` without holding `Mutex<State>`.
#[derive(Debug, Serialize)]
pub(crate) struct PersistentStateSnapshot {
    pub sessions: BTreeMap<SessionId, SessionRecord>,
    pub pipelines: BTreeMap<PipelineId, PipelineSpec>,
    pub handoffs: BTreeMap<HandoffId, HandoffPacket>,
    #[serde(skip)]
    pub cold_handoff_ids: HashSet<HandoffId>,
    pub inbox: BTreeMap<SessionId, Vec<InboxEntry>>,
    pub artifacts: BTreeMap<ArtifactId, StoredArtifact>,
    pub reviews: BTreeMap<ReviewId, StoredReview>,
    pub binds: BTreeMap<BindToken, PendingBind>,
    pub worktrees: BTreeMap<PipelineId, WorktreeInfo>,
    pub feishu_muted_until: Option<u64>,
    pub global_mute_until_ms: Option<u64>,
    pub channel_mutes: BTreeMap<String, u64>,
    pub feishu_msgs: BTreeMap<String, PipelineId>,
    pub feishu_session_msgs: BTreeMap<String, crate::notice::SessionReplyTarget>,
    pub feishu_session_msg_order: Vec<String>,
    pub feishu_session_threads: BTreeMap<SessionId, String>,
    pub feishu_session_thread_order: Vec<SessionId>,
    pub notifier_threads: BTreeMap<String, NotifierThreadEntry>,
    pub notifier_thread_order: Vec<String>,
    pub feishu_p2p_fallback: Option<FeishuP2pFallbackBinding>,
    pub unconfirmed: Vec<AttentionItem>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub feishu_unread_inbox: Vec<FeishuUnreadInboxItem>,
    pub host_display_names: HashMap<HostId, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub syncs: BTreeMap<String, crate::sync::ManagedSyncRecord>,
    #[serde(default, skip_serializing_if = "HashSet::is_empty")]
    pub auto_spawned_sessions: HashSet<SessionId>,
    #[serde(default, skip_serializing_if = "HashSet::is_empty")]
    pub auto_spawned_panes: HashSet<PaneId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_spawn_policy_override: Option<AutoSpawnPolicyOverride>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub session_checkpoints: BTreeMap<SessionId, Vec<SessionCheckpoint>>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub pending_rewind_cuts: BTreeMap<SessionId, PendingRewindCut>,
}

/// True when `session` is not attached to any tmux/zellij terminal pane or target
/// (e.g. Desktop app threads like Codex.app / DeepSeek Harness.app, or standalone non-tmux CLI runs).
pub(crate) fn is_non_tmux_background_session(session: &SessionRecord) -> bool {
    session.pane.is_none() && session.tmux_target.is_none()
}

/// True when `session` resides in the dedicated agent auto-spawn tmux/zellij group (`starfane-sessions`).
pub(crate) fn is_in_auto_spawn_tmux_session(session: &SessionRecord) -> bool {
    let auto_sess = starfane_tmux::DEFAULT_AGENT_AUTO_SESSION;
    let host = session.effective_host_id();
    if session.tmux_target.as_deref().is_some_and(|raw| {
        let t = super::strip_host_colon_prefix(raw, host);
        t.strip_prefix(auto_sess)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(':'))
            || t.strip_prefix("zj:")
                .and_then(|rest| rest.strip_prefix(auto_sess))
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
    }) {
        return true;
    }
    session.tmux_label.as_deref().is_some_and(|raw| {
        let l = super::strip_host_colon_prefix(raw, host);
        l.strip_prefix(auto_sess)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('-'))
    })
}

/// True when a subagent session is actively running or awaiting interaction (`Ended`/`Idle`/`Error` are inactive).
pub(crate) fn is_subagent_active(state: SessionState) -> bool {
    matches!(
        state,
        SessionState::Starting
            | SessionState::Working
            | SessionState::NeedsPermission
            | SessionState::NeedsInput
    )
}

/// True when pane binding came from an exact signal rather than CWD fallback or unknown.
pub(crate) fn is_exact_pane_resolution(res: PaneResolution) -> bool {
    matches!(
        res,
        PaneResolution::BindToken | PaneResolution::Env | PaneResolution::PidTree
    )
}

/// Detach any pane and stale tmux target/label metadata from `rec`.
pub(crate) fn clear_tmux_binding(rec: &mut SessionRecord) {
    rec.pane = None;
    rec.pane_resolution = PaneResolution::Unknown;
    rec.tmux_target = None;
    rec.tmux_label = None;
}

impl State {
    /// Clone ONLY persisted fields for lock-free disk serialization on `spawn_blocking`.
    pub fn persistent_snapshot(&self) -> PersistentStateSnapshot {
        PersistentStateSnapshot {
            sessions: self.sessions.clone(),
            pipelines: self.pipelines.clone(),
            handoffs: self.handoffs.clone(),
            cold_handoff_ids: self.cold_handoff_ids.clone(),
            inbox: self.inbox.clone(),
            artifacts: self.artifacts.clone(),
            reviews: self.reviews.clone(),
            binds: self.binds.clone(),
            worktrees: self.worktrees.clone(),
            feishu_muted_until: self.feishu_muted_until,
            global_mute_until_ms: self.global_mute_until_ms,
            channel_mutes: self.channel_mutes.clone(),
            feishu_msgs: self.feishu_msgs.clone(),
            feishu_session_msgs: self.feishu_session_msgs.clone(),
            feishu_session_msg_order: self.feishu_session_msg_order.clone(),
            feishu_session_threads: self.feishu_session_threads.clone(),
            feishu_session_thread_order: self.feishu_session_thread_order.clone(),
            notifier_threads: self.notifier_threads.clone(),
            notifier_thread_order: self.notifier_thread_order.clone(),
            feishu_p2p_fallback: self.feishu_p2p_fallback.clone(),
            unconfirmed: self.unconfirmed.clone(),
            feishu_unread_inbox: self.feishu_unread_inbox.clone(),
            host_display_names: self.host_display_names.clone(),
            syncs: self.syncs.clone(),
            auto_spawned_sessions: self.auto_spawned_sessions.clone(),
            auto_spawned_panes: self.auto_spawned_panes.clone(),
            auto_spawn_policy_override: self.auto_spawn_policy_override.clone(),
            session_checkpoints: self.session_checkpoints.clone(),
            pending_rewind_cuts: self.pending_rewind_cuts.clone(),
        }
    }

    pub(crate) fn is_auto_spawned(&self, sid: Option<&SessionId>, pane: Option<&PaneId>) -> bool {
        sid.is_some_and(|s| self.auto_spawned_sessions.contains(s))
            || pane.is_some_and(|p| self.auto_spawned_panes.contains(p))
    }

    pub(crate) fn is_p2p_fallback_session(&self, s: &SessionRecord) -> bool {
        let Some(ref b) = self.feishu_p2p_fallback else {
            return false;
        };
        b.session_id == s.session_id || (b.pane_id.is_some() && b.pane_id == s.pane)
    }

    /// True when `session` was spawned by an agent/system automation (tracked in
    /// `auto_spawned_sessions`/`auto_spawned_panes`, or hosted in the dedicated
    /// `starfane-sessions` tmux/zellij auto-spawn group).
    pub(crate) fn is_session_auto_spawned(&self, session: &SessionRecord) -> bool {
        self.is_auto_spawned(Some(&session.session_id), session.pane.as_ref())
            || is_in_auto_spawn_tmux_session(session)
    }

    pub(crate) fn mark_auto_spawned(&mut self, sid: &SessionId, pane: Option<&PaneId>) {
        self.auto_spawned_sessions.insert(sid.clone());
        if let Some(p) = pane {
            self.auto_spawned_panes.insert(p.clone());
        }
    }

    pub(crate) fn clear_auto_spawned(&mut self, sid: &SessionId, pane: Option<&PaneId>) {
        self.auto_spawned_sessions.remove(sid);
        if let Some(p) = pane {
            let still_used_by_other = self.sessions.values().any(|s| {
                !s.is_subagent
                    && s.session_id != *sid
                    && s.state != SessionState::Ended
                    && s.pane.as_ref() == Some(p)
                    && self.auto_spawned_sessions.contains(&s.session_id)
            });
            if !still_used_by_other {
                self.auto_spawned_panes.remove(p);
            }
        }
    }

    /// One-time startup migration: promote legacy `feishu_muted_until` from older `state.json`
    /// snapshots into `global_mute_until_ms` when no new mute fields are present.
    pub fn migrate_legacy_feishu_mute(&mut self, now_ms: u64) -> bool {
        if self.global_mute_until_ms.is_none()
            && self.channel_mutes.is_empty()
            && self.feishu_muted_until.is_some_and(|t| t > now_ms)
        {
            self.global_mute_until_ms = self.feishu_muted_until;
            return true;
        }
        false
    }

    /// Prune expired mute deadlines (`<= now_ms`) and keep `feishu_muted_until` synced.
    pub fn prune_expired_mutes(&mut self, now_ms: u64) -> bool {
        let mut changed = false;
        if self.global_mute_until_ms.is_some_and(|t| t <= now_ms) {
            self.global_mute_until_ms = None;
            changed = true;
        }
        let before = self.channel_mutes.len();
        self.channel_mutes.retain(|_, &mut t| t > now_ms);
        if self.channel_mutes.len() != before {
            changed = true;
        }
        let eff_feishu = match (
            self.global_mute_until_ms,
            self.channel_mutes
                .get(crate::notify::DEFAULT_FEISHU_NOTIFIER_ID)
                .copied(),
        ) {
            (Some(g), Some(c)) => Some(g.max(c)),
            (Some(g), None) => Some(g),
            (None, Some(c)) => Some(c),
            (None, None) => None,
        };
        if self.feishu_muted_until != eff_feishu {
            self.feishu_muted_until = eff_feishu;
            changed = true;
        }
        changed
    }

    /// Cascade `SessionState::Ended` to all live non-ended subagents belonging to `parent_id`
    /// when the parent session exits naturally (hook `SessionEnd`, pane exit, or replacement).
    pub fn cascade_end_subagents_of(
        &mut self,
        parent_id: &SessionId,
        now_ms: u64,
    ) -> Vec<SessionRecord> {
        let child_ids: Vec<SessionId> = self
            .sessions
            .values()
            .filter(|s| {
                s.is_subagent
                    && s.parent_session_id.as_ref() == Some(parent_id)
                    && s.state != SessionState::Ended
            })
            .map(|s| s.session_id.clone())
            .collect();
        let mut ended_children = Vec::with_capacity(child_ids.len());
        for cid in child_ids {
            if let Some(child) = self.sessions.get_mut(&cid) {
                child.state = SessionState::Ended;
                child.state_since_ms = now_ms;
                child.pane = None;
                ended_children.push(child.clone());
            }
        }
        if let Some(parent) = self.sessions.get_mut(parent_id) {
            parent.active_subagents = 0;
        }
        ended_children
    }

    /// Purge legacy Codex memory/suggestion probes, expired non-pipeline `Ended` sessions,
    /// and orphaned subagents whose parent session no longer exists (>24h silent)
    /// along with all associated per-session runtime/metadata maps.
    pub fn prune_stale_sessions(&mut self, now_ms: u64) -> usize {
        let mut purged_ids: Vec<SessionId> = self
            .sessions
            .iter()
            .filter(|(_, s)| {
                let is_legacy_probe = crate::core::ingest::is_codex_memory_task(
                    s.agent,
                    s.cwd.as_deref(),
                    s.transcript_path.as_deref(),
                ) || (s.agent == AgentKind::Codex
                    && s.last_message.as_deref().map(str::trim) == Some("{\"suggestions\":[]}"));
                if is_legacy_probe {
                    return true;
                }
                if s.state == SessionState::Ended && s.stage.is_none() {
                    let retention_ms = if s.is_subagent {
                        ENDED_SUBAGENT_RETENTION_MS
                    } else if s.discovered_only {
                        DISCOVERED_ONLY_ENDED_RETENTION_MS
                    } else {
                        ENDED_SESSION_RETENTION_MS
                    };
                    let last_activity_ms = s.last_event_ms.max(s.state_since_ms);
                    return now_ms.saturating_sub(last_activity_ms) > retention_ms;
                }
                if s.is_subagent && s.stage.is_none() {
                    let parent_missing = s
                        .parent_session_id
                        .as_ref()
                        .is_none_or(|pid| !self.sessions.contains_key(pid));
                    if parent_missing {
                        let last_activity_ms = s.last_event_ms.max(s.state_since_ms);
                        return now_ms.saturating_sub(last_activity_ms)
                            > ENDED_SESSION_RETENTION_MS;
                    }
                }
                false
            })
            .map(|(id, _)| id.clone())
            .collect();
        purged_ids.sort();
        purged_ids.dedup();
        let count = purged_ids.len();
        if count == 0 {
            return 0;
        }
        let purged_set: HashSet<SessionId> = purged_ids.iter().cloned().collect();
        for sid in &purged_ids {
            self.sessions.remove(sid);
            self.inbox.remove(sid);
            self.feishu_session_threads.remove(sid);
            self.session_checkpoints.remove(sid);
            self.pending_rewind_cuts.remove(sid);
            self.model_switch_pins.remove(sid);
            self.auto_spawned_sessions.remove(sid);
            self.pending_away_notices.remove(sid);
            self.web_seen_turns.remove(sid);
            self.web_presence.remove(sid);
        }
        self.feishu_session_thread_order
            .retain(|x| !purged_set.contains(x));
        self.cooldown.retain(|(s, _), _| !purged_set.contains(s));
        count
    }

    /// Inbox key for a spawned session whose id is not known yet.
    pub fn bind_inbox_key(token: &BindToken) -> SessionId {
        SessionId(format!("bind:{}", token.0))
    }

    pub fn push_inbox(&mut self, session: &SessionId, item: InboxItem) {
        self.inbox
            .entry(session.clone())
            .or_default()
            .push(InboxEntry {
                item,
                delivered: false,
                poke_pending: true,
            });
        self.recount_unread(session);
    }

    pub fn recount_unread(&mut self, session: &SessionId) {
        let unread = self
            .inbox
            .get(session)
            .map(|v| v.iter().filter(|e| !e.delivered).count() as u32)
            .unwrap_or(0);
        if let Some(s) = self.sessions.get_mut(session) {
            s.unread_inbox = unread;
        }
    }

    /// Move inbox entries from a bind key to the real session id.
    pub fn adopt_bind_inbox(&mut self, token: &BindToken, session: &SessionId) {
        if let Some(entries) = self.inbox.remove(&Self::bind_inbox_key(token)) {
            self.inbox
                .entry(session.clone())
                .or_default()
                .extend(entries);
            self.recount_unread(session);
        }
    }

    /// Migrate Feishu session-thread root and reply-target mappings when a legacy
    /// `tmux-%N` session record is upgraded/merged into a real hook `session_id`.
    pub fn migrate_session_feishu_thread(&mut self, from: &SessionId, to: &SessionId) {
        if from == to {
            return;
        }
        if let Some(root_mid) = self.feishu_session_threads.remove(from) {
            self.feishu_session_thread_order.retain(|s| s != from);
            if !self.feishu_session_threads.contains_key(to) {
                self.feishu_session_threads.insert(to.clone(), root_mid);
                self.feishu_session_thread_order.push(to.clone());
            }
        }
        for target in self.feishu_session_msgs.values_mut() {
            if target.session_id == *from {
                target.session_id = to.clone();
            }
        }
    }

    /// Merge a synthetic `discovered_only` legacy record (`leg_id`) into a real hook-backed
    /// record (`real_id`), inheriting tmux pane/label/metadata, inbox items, and Feishu thread.
    pub fn merge_legacy_into_real(&mut self, leg_id: &SessionId, real_id: &SessionId) -> bool {
        if leg_id == real_id || !self.sessions.contains_key(real_id) {
            return false;
        }
        self.migrate_session_rollover_links(leg_id, real_id);
        let Some(legacy) = self.sessions.remove(leg_id) else {
            return false;
        };
        if let Some(p) = &legacy.pane {
            self.pane_watch.remove(p);
        }
        if let Some(entries) = self.inbox.remove(leg_id) {
            self.inbox
                .entry(real_id.clone())
                .or_default()
                .extend(entries);
            self.recount_unread(real_id);
        }
        self.migrate_session_feishu_thread(leg_id, real_id);
        self.migrate_session_checkpoints(leg_id, real_id);
        self.migrate_session_handoffs(leg_id, real_id);
        self.reparent_children(leg_id, real_id);
        for sync_rec in self.syncs.values_mut() {
            if sync_rec.session_id == *leg_id {
                sync_rec.session_id = real_id.clone();
            }
        }
        let was_auto = self.auto_spawned_sessions.remove(leg_id)
            || legacy
                .pane
                .as_ref()
                .is_some_and(|p| self.auto_spawned_panes.contains(p));
        let real_pane = self.sessions.get(real_id).and_then(|r| r.pane.clone());
        let carried_pane = legacy.pane.clone().or(real_pane);
        if was_auto
            || carried_pane
                .as_ref()
                .is_some_and(|p| self.auto_spawned_panes.contains(p))
        {
            self.mark_auto_spawned(real_id, carried_pane.as_ref());
        }
        if let Some(real) = self.sessions.get_mut(real_id) {
            if real.pane.is_none() && legacy.pane.is_some() {
                real.pane = legacy.pane;
                real.pane_resolution = legacy.pane_resolution;
            }
            if real.tmux_target.is_none() && legacy.tmux_target.is_some() {
                real.tmux_target = legacy.tmux_target;
            }
            if real.tmux_label.is_none() && legacy.tmux_label.is_some() {
                real.tmux_label = legacy.tmux_label;
            }
            if real.git_root.is_none() && legacy.git_root.is_some() {
                real.git_root = legacy.git_root;
            }
            if real.model.is_none() && legacy.model.is_some() {
                real.model = legacy.model;
            }
            if real.effort.is_none() && legacy.effort.is_some() {
                real.effort = legacy.effort;
            }
            if real.transcript_path.is_none() && legacy.transcript_path.is_some() {
                real.transcript_path = legacy.transcript_path;
            }
            if real.metrics.is_none() && legacy.metrics.is_some() {
                real.metrics = legacy.metrics;
            }
        }
        true
    }

    /// Migrate `from`/`to` session references in persisted handoffs when upgrading `old_id -> new_id`.
    pub(crate) fn migrate_session_handoffs(&mut self, old_id: &SessionId, new_id: &SessionId) {
        if old_id == new_id {
            return;
        }
        for handoff in self.handoffs.values_mut() {
            if handoff.from.session_id == *old_id {
                handoff.from.session_id = new_id.clone();
            }
            if handoff.to.session_id.as_ref() == Some(old_id) {
                handoff.to.session_id = Some(new_id.clone());
            }
        }
    }

    /// Migrate `rollover_from`/`rollover_to` lineage pointers when upgrading or re-keying `old_id -> new_id`.
    pub(crate) fn migrate_session_rollover_links(
        &mut self,
        old_id: &SessionId,
        new_id: &SessionId,
    ) {
        if old_id == new_id {
            return;
        }
        let (old_from, old_to) = self
            .sessions
            .get(old_id)
            .map(|s| (s.rollover_from.clone(), s.rollover_to.clone()))
            .unwrap_or((None, None));
        if let Some(target) = self.sessions.get_mut(new_id) {
            if target.rollover_from.is_none() && old_from.as_ref() != Some(new_id) {
                target.rollover_from = old_from;
            }
            if target.rollover_to.is_none() && old_to.as_ref() != Some(new_id) {
                target.rollover_to = old_to;
            }
        }
        for s in self.sessions.values_mut() {
            if s.rollover_to.as_ref() == Some(old_id) {
                s.rollover_to = Some(new_id.clone());
            }
            if s.rollover_from.as_ref() == Some(old_id) {
                s.rollover_from = Some(new_id.clone());
            }
        }
    }

    /// Reparent any child subagent records pointing at `from_parent` onto `to_parent`,
    /// keeping `subagent_count` and `active_subagents` consistent.
    pub fn reparent_children(&mut self, from_parent: &SessionId, to_parent: &SessionId) {
        if from_parent == to_parent {
            return;
        }
        let mut total: u32 = 0;
        let mut active: u32 = 0;
        for s in self.sessions.values_mut() {
            if s.session_id == *to_parent {
                continue;
            }
            if s.parent_session_id.as_ref() == Some(from_parent) {
                s.parent_session_id = Some(to_parent.clone());
            }
            if s.parent_session_id.as_ref() == Some(to_parent) && s.is_subagent {
                total += 1;
                if is_subagent_active(s.state) {
                    active += 1;
                }
            }
        }
        if let Some(parent) = self.sessions.get_mut(to_parent) {
            if total > 0 {
                parent.subagent_count = parent.subagent_count.max(total);
                parent.active_subagents = active;
            }
        }
    }

    /// Self-heal an AGY root session that was mistakenly folded as a subagent (e.g. under a
    /// synthetic `tmux-%N` record in pre-v0.1.12 snapshots) once `presence/<conv_id>.lock`
    /// proves it is the live root conversation of `pane`.
    /// Also retires any rival non-`Ended` AGY roots on `pane` that lack ownership.
    /// Returns `Some(old_parent_if_different)` when promotion happened.
    pub fn promote_misfolded_agy_root(
        &mut self,
        root_id: &SessionId,
        leg_id: &SessionId,
        pane: &PaneId,
    ) -> Option<Option<SessionId>> {
        let needs_promote = self
            .sessions
            .get(root_id)
            .is_some_and(|s| s.agent == AgentKind::Agy && s.is_subagent);
        if !needs_promote {
            return None;
        }
        for s in self.sessions.values_mut() {
            if s.session_id != *root_id
                && s.session_id != *leg_id
                && !s.is_subagent
                && s.agent == AgentKind::Agy
                && s.pane.as_ref() == Some(pane)
                && s.state != SessionState::Ended
            {
                s.state = SessionState::Ended;
                clear_tmux_binding(s);
            }
        }
        let old_parent = self.sessions.get_mut(root_id).and_then(|rec| {
            let prev = rec.parent_session_id.take();
            rec.is_subagent = false;
            rec.discovered_only = false;
            rec.confidence = Confidence::Exact;
            rec.pane = Some(pane.clone());
            prev
        });
        self.merge_legacy_into_real(leg_id, root_id);
        let updated_old_parent = old_parent.filter(|op| op != leg_id && op != root_id);
        if let Some(op) = &updated_old_parent {
            let (mut total, mut active) = (0u32, 0u32);
            for s in self.sessions.values() {
                if s.is_subagent && s.parent_session_id.as_ref() == Some(op) {
                    total += 1;
                    if is_subagent_active(s.state) {
                        active += 1;
                    }
                }
            }
            if let Some(parent) = self.sessions.get_mut(op) {
                parent.subagent_count = total;
                parent.active_subagents = active;
            }
        }
        Some(updated_old_parent)
    }

    /// Deduplicate any split `(discovered_only tmux-%N, real hook session)` pairs that share
    /// the same pane or transcript/rollout UUID on the same host (used on startup snapshot load).
    pub fn dedup_split_sessions(&mut self) -> bool {
        struct RealSplitRef {
            id: SessionId,
            host: String,
            agent: AgentKind,
            pane: Option<PaneId>,
            tp: Option<String>,
        }
        let real_ids: Vec<RealSplitRef> = self
            .sessions
            .values()
            .filter(|s| !s.discovered_only && !s.is_subagent && s.state != SessionState::Ended)
            .map(|s| RealSplitRef {
                id: s.session_id.clone(),
                host: s.effective_host_id().to_string(),
                agent: s.agent,
                pane: s.pane.clone(),
                tp: s.transcript_path.clone(),
            })
            .collect();
        let mut pairs: Vec<(SessionId, SessionId)> = Vec::new();
        for real in &real_ids {
            let match_sid = unqualified_session_id(&real.host, &real.id);
            for leg in self.sessions.values() {
                if !leg.discovered_only
                    || leg.is_subagent
                    || leg.agent != real.agent
                    || leg.effective_host_id() != real.host.as_str()
                {
                    continue;
                }
                let pane_match = real.pane.is_some() && leg.pane == real.pane;
                let tr_match = transcript_matches_session(
                    real.agent,
                    &match_sid,
                    real.tp.as_deref(),
                    leg.transcript_path.as_deref(),
                );
                if pane_match || tr_match {
                    pairs.push((leg.session_id.clone(), real.id.clone()));
                }
            }
        }
        let mut changed = false;
        for (leg_id, real_id) in pairs {
            if self.merge_legacy_into_real(&leg_id, &real_id) {
                changed = true;
            }
        }
        changed
    }

    /// Clear stale tmux metadata on non-tmux (`pane == None`) sessions that previously held a
    /// `tmux_target`, `tmux_label`, or speculative `CwdMatch` binding before being detached.
    /// For pane-less `Suspended` sessions (e.g. rolled-over predecessors), clears `tmux_target`
    /// and `pane_resolution` while preserving `tmux_label` for workspace grouping & `<window>-prev` wake.
    pub fn sanitize_orphan_tmux_metadata(&mut self) -> bool {
        let mut changed = false;
        for s in self.sessions.values_mut() {
            if s.is_subagent || s.discovered_only || s.pane.is_some() {
                continue;
            }
            let has_tmux_meta = s.tmux_target.is_some() || s.tmux_label.is_some();
            if s.state == SessionState::Suspended {
                if s.tmux_target.is_some() || s.pane_resolution != PaneResolution::Unknown {
                    s.pane_resolution = PaneResolution::Unknown;
                    s.tmux_target = None;
                    changed = true;
                }
            } else if s.state != SessionState::Ended {
                if has_tmux_meta || s.pane_resolution != PaneResolution::Unknown {
                    clear_tmux_binding(s);
                    changed = true;
                }
            } else if s.pane_resolution == PaneResolution::CwdMatch && has_tmux_meta {
                clear_tmux_binding(s);
                changed = true;
            }
        }
        changed
    }

    pub fn insert_feishu_msg(&mut self, mid: String, pid: PipelineId) {
        const MAX_FEISHU_MSGS: usize = 2048;
        if !self.feishu_msgs.contains_key(&mid) {
            self.feishu_msg_order.push_back(mid.clone());
        }
        self.feishu_msgs.insert(mid, pid);
        while self.feishu_msg_order.len() > MAX_FEISHU_MSGS {
            if let Some(oldest) = self.feishu_msg_order.pop_front() {
                self.feishu_msgs.remove(&oldest);
            }
        }
    }

    pub fn rebuild_notifier_thread_ext_index(&mut self) {
        self.notifier_threads_by_ext.clear();
        for (mk, entry) in &self.notifier_threads {
            if !entry.root_message_id.is_empty() {
                self.notifier_threads_by_ext
                    .insert(entry.root_message_id.clone(), mk.clone());
            }
            if let Some(ref ext) = entry.external_thread_id {
                if !ext.is_empty() {
                    self.notifier_threads_by_ext.insert(ext.clone(), mk.clone());
                }
            }
        }
    }

    pub fn upsert_notifier_thread_entry(&mut self, map_key: String, entry: NotifierThreadEntry) {
        const MAX_NOTIFIER_THREADS: usize = 512;
        if let Some(prev) = self.notifier_threads.get(&map_key) {
            self.notifier_threads_by_ext.remove(&prev.root_message_id);
            if let Some(ref ext) = prev.external_thread_id {
                self.notifier_threads_by_ext.remove(ext);
            }
        }
        if !self.notifier_threads.contains_key(&map_key) {
            self.notifier_thread_order.push(map_key.clone());
        }
        if !entry.root_message_id.is_empty() {
            self.notifier_threads_by_ext
                .insert(entry.root_message_id.clone(), map_key.clone());
        }
        if let Some(ref ext) = entry.external_thread_id {
            if !ext.is_empty() {
                self.notifier_threads_by_ext
                    .insert(ext.clone(), map_key.clone());
            }
        }
        self.notifier_threads.insert(map_key, entry);
        while self.notifier_thread_order.len() > MAX_NOTIFIER_THREADS {
            let oldest = self.notifier_thread_order.remove(0);
            self.remove_notifier_thread_ext_only(&oldest);
            self.notifier_threads.remove(&oldest);
        }
    }

    fn remove_notifier_thread_ext_only(&mut self, map_key: &str) {
        if let Some(prev) = self.notifier_threads.get(map_key) {
            self.notifier_threads_by_ext.remove(&prev.root_message_id);
            if let Some(ref ext) = prev.external_thread_id {
                self.notifier_threads_by_ext.remove(ext);
            }
        }
    }

    pub fn remove_notifier_thread_entry(&mut self, map_key: &str) -> Option<NotifierThreadEntry> {
        self.notifier_thread_order.retain(|k| k != map_key);
        let removed = self.notifier_threads.remove(map_key)?;
        self.notifier_threads_by_ext
            .remove(&removed.root_message_id);
        if let Some(ref ext) = removed.external_thread_id {
            self.notifier_threads_by_ext.remove(ext);
        }
        Some(removed)
    }

    /// Demote `body_md` (> 2 KiB) from `Done` handoffs older than 24h after they are safely
    /// stored in SQLite; full bodies are hydrated transparently on demand from SQLite.
    pub fn demote_cold_handoffs(&mut self, now_ms: u64) -> usize {
        const COLD_AFTER_MS: u64 = 24 * 3_600_000;
        const COLD_BODY_MIN_BYTES: usize = 2048;
        let mut demoted = 0usize;
        for (id, h) in &mut self.handoffs {
            if h.status == HandoffStatus::Done
                && now_ms.saturating_sub(h.created_ms) > COLD_AFTER_MS
                && h.body_md.len() > COLD_BODY_MIN_BYTES
            {
                h.body_md.clear();
                h.body_md.shrink_to_fit();
                self.cold_handoff_ids.insert(id.clone());
                demoted += 1;
            }
        }
        demoted
    }

    /// Prune already-delivered inbox items (`Message` or `Handoff`, since full handoff records
    /// live in `State::handoffs` / SQLite) and pre-v0.1.11 ghost entries, refreshing `unread_inbox`.
    pub fn cleanup_stale_message_inbox(&mut self) -> bool {
        let mut changed = false;
        let sids: Vec<SessionId> = self.inbox.keys().cloned().collect();
        for sid in sids {
            if let Some(entries) = self.inbox.get_mut(&sid) {
                let before = entries.len();
                entries.retain(|e| {
                    !(e.delivered || (e.item.kind == InboxKind::Message && !e.poke_pending))
                });
                if entries.len() != before {
                    changed = true;
                }
            }
            if self.inbox.get(&sid).is_some_and(Vec::is_empty) {
                self.inbox.remove(&sid);
            }
            let prev_unread = self.sessions.get(&sid).map(|s| s.unread_inbox).unwrap_or(0);
            self.recount_unread(&sid);
            let next_unread = self.sessions.get(&sid).map(|s| s.unread_inbox).unwrap_or(0);
            if prev_unread != next_unread {
                changed = true;
            }
        }
        changed
    }

    pub fn session_for_pane(&self, pane: &PaneId) -> Option<&SessionRecord> {
        self.sessions
            .values()
            .filter(|s| {
                !s.is_subagent && s.pane.as_ref() == Some(pane) && s.state != SessionState::Ended
            })
            .max_by_key(|s| {
                (
                    is_exact_pane_resolution(s.pane_resolution),
                    !s.discovered_only,
                    s.last_event_ms,
                )
            })
    }

    /// Known project roots (from sessions and pipelines).
    pub fn project_roots(&self) -> Vec<String> {
        let mut roots: Vec<String> = self
            .sessions
            .values()
            .filter_map(|s| s.git_root.clone())
            .chain(self.pipelines.values().map(|p| p.project.root.clone()))
            .collect();
        roots.sort();
        roots.dedup();
        roots
    }

    pub(crate) fn push_session_checkpoint(&mut self, ckpt: SessionCheckpoint) {
        let list = self
            .session_checkpoints
            .entry(ckpt.session_id.clone())
            .or_default();
        list.push(ckpt);
        if list.len() > MAX_CHECKPOINTS_PER_SESSION {
            let overflow = list.len() - MAX_CHECKPOINTS_PER_SESSION;
            list.drain(0..overflow);
        }
        if self.session_checkpoints.len() > MAX_CHECKPOINT_SESSIONS {
            let candidate = self
                .session_checkpoints
                .iter()
                .filter(|(sid, _)| {
                    self.sessions
                        .get(*sid)
                        .is_none_or(|s| s.state == SessionState::Ended)
                })
                .min_by_key(|(_, entries)| entries.last().map(|e| e.created_ms).unwrap_or(0))
                .map(|(sid, _)| sid.clone());
            if let Some(evict_sid) = candidate {
                self.session_checkpoints.remove(&evict_sid);
            }
        }
    }

    pub(crate) fn migrate_session_checkpoints(
        &mut self,
        from_sid: &SessionId,
        to_sid: &SessionId,
    ) -> bool {
        if from_sid == to_sid {
            return false;
        }
        if let Some(cut) = self.pending_rewind_cuts.remove(from_sid) {
            self.pending_rewind_cuts
                .entry(to_sid.clone())
                .or_insert(cut);
        }
        if let Some(pin) = self.model_switch_pins.remove(from_sid) {
            self.model_switch_pins.entry(to_sid.clone()).or_insert(pin);
        }
        let Some(mut moved) = self.session_checkpoints.remove(from_sid) else {
            return false;
        };
        if moved.is_empty() {
            return false;
        }
        for c in &mut moved {
            c.session_id = to_sid.clone();
        }
        let dest = self.session_checkpoints.entry(to_sid.clone()).or_default();
        dest.extend(moved);
        dest.sort_by_key(|c| c.created_ms);
        if dest.len() > MAX_CHECKPOINTS_PER_SESSION {
            let overflow = dest.len() - MAX_CHECKPOINTS_PER_SESSION;
            dest.drain(0..overflow);
        }
        true
    }
}

/// Strip ONLY an explicit `<host_id>:` federation prefix when `host_id != LOCAL_HOST_ID`,
/// preserving special local prefixes such as `zj:` or `bind:`.
pub(crate) fn unqualified_session_id(host_id: &str, sid: &SessionId) -> SessionId {
    if host_id != LOCAL_HOST_ID {
        let prefix = format!("{host_id}:");
        if let Some(stripped) = sid.as_str().strip_prefix(&prefix) {
            if !stripped.is_empty() {
                return SessionId::new(stripped);
            }
        }
    }
    sid.clone()
}

/// True when a `discovered_only` session's `transcript_path` matches a real hook session either
/// by exact path equality or by embedded rollout/session UUID in the filename.
pub(crate) fn transcript_matches_session(
    agent: AgentKind,
    real_sid: &SessionId,
    real_tp: Option<&str>,
    candidate_tp: Option<&str>,
) -> bool {
    let Some(cand) = candidate_tp.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    if let Some(rtp) = real_tp.map(str::trim).filter(|s| !s.is_empty()) {
        if rtp == cand {
            return true;
        }
    }
    let sid = real_sid.as_str().trim();
    if sid.is_empty() || sid.starts_with("tmux-") {
        return false;
    }
    if crate::core::metrics::extract_session_id_from_transcript_path(
        agent,
        std::path::Path::new(cand),
    )
    .as_deref()
        == Some(sid)
    {
        return true;
    }
    sid.len() >= 12
        && std::path::Path::new(cand)
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|fname| fname.contains(sid))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_rec(
        id: &str,
        agent: AgentKind,
        pane: Option<&str>,
        discovered_only: bool,
    ) -> SessionRecord {
        SessionRecord {
            session_id: SessionId::new(id),
            agent,
            custom_agent: None,
            pane: pane.map(PaneId::new),
            pane_resolution: PaneResolution::Env,
            cwd: Some("/Users/demo/work/app-a".into()),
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
            confidence: if discovered_only {
                Confidence::Heuristic
            } else {
                Confidence::Exact
            },
            tmux_target: None,
            tmux_label: None,
            discovered_only,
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
    fn promotes_misfolded_agy_root_and_reparents_children() {
        let mut st = State::default();
        let leg_id = SessionId::new("tmux-%17");
        let root_id = SessionId::new("66fac8b3-93ac-4c7d-814c-b79bb0ec9c28");
        let child_id = SessionId::new("sub-worker-1");
        let pane17 = PaneId::new("%17");

        let mut leg = mk_rec(leg_id.as_str(), AgentKind::Agy, Some("%17"), true);
        leg.tmux_target = Some("prome:0.0".into());
        leg.tmux_label = Some("prome-prometheus-ros".into());
        leg.subagent_count = 2;
        leg.active_subagents = 2;
        st.sessions.insert(leg_id.clone(), leg);

        let mut root = mk_rec(root_id.as_str(), AgentKind::Agy, Some("%17"), false);
        root.state = SessionState::Working;
        root.is_subagent = true;
        root.parent_session_id = Some(leg_id.clone());
        st.sessions.insert(root_id.clone(), root);

        let mut child = mk_rec(child_id.as_str(), AgentKind::Agy, Some("%17"), false);
        child.state = SessionState::Working;
        child.is_subagent = true;
        child.parent_session_id = Some(leg_id.clone());
        st.sessions.insert(child_id.clone(), child);

        let mut rival = mk_rec("rival-cwd-hijack", AgentKind::Agy, Some("%17"), false);
        rival.pane_resolution = PaneResolution::CwdMatch;
        rival.tmux_target = Some("prome:0.0".into());
        rival.tmux_label = Some("prome-prometheus-ros".into());
        rival.last_event_ms = 9999;
        st.sessions.insert(rival.session_id.clone(), rival);

        let promoted = st.promote_misfolded_agy_root(&root_id, &leg_id, &pane17);
        assert!(promoted.is_some());
        assert!(!st.sessions.contains_key(&leg_id));
        let rival_after = st
            .sessions
            .get(&SessionId::new("rival-cwd-hijack"))
            .unwrap();
        assert_eq!(rival_after.state, SessionState::Ended);
        assert!(rival_after.pane.is_none());
        assert_eq!(rival_after.pane_resolution, PaneResolution::Unknown);
        assert!(rival_after.tmux_target.is_none());
        assert!(rival_after.tmux_label.is_none());

        let root_after = st.sessions.get(&root_id).expect("promoted root");
        assert!(!root_after.is_subagent);
        assert!(root_after.parent_session_id.is_none());
        assert!(!root_after.discovered_only);
        assert_eq!(root_after.pane.as_ref(), Some(&pane17));
        assert_eq!(
            root_after.tmux_label.as_deref(),
            Some("prome-prometheus-ros")
        );
        assert_eq!(root_after.subagent_count, 1);
        assert_eq!(root_after.active_subagents, 1);

        let child_after = st.sessions.get(&child_id).expect("reparented child");
        assert!(child_after.is_subagent);
        assert_eq!(child_after.parent_session_id.as_ref(), Some(&root_id));
    }

    #[test]
    fn sanitizes_orphan_tmux_metadata_without_touching_live_panes() {
        let mut st = State::default();

        let mut ghost_live = mk_rec("ghost-live", AgentKind::Agy, None, false);
        ghost_live.pane_resolution = PaneResolution::CwdMatch;
        ghost_live.tmux_target = Some("learning:7.0".into());
        ghost_live.tmux_label = Some("learning-cloud-server".into());
        st.sessions
            .insert(ghost_live.session_id.clone(), ghost_live);

        let mut ghost_ended = mk_rec("ghost-ended", AgentKind::Agy, None, false);
        ghost_ended.state = SessionState::Ended;
        ghost_ended.pane_resolution = PaneResolution::CwdMatch;
        ghost_ended.tmux_target = Some("learning:7.0".into());
        ghost_ended.tmux_label = Some("learning-cloud-server".into());
        st.sessions
            .insert(ghost_ended.session_id.clone(), ghost_ended);

        let mut live_exact = mk_rec("live-exact", AgentKind::Agy, Some("%42"), false);
        live_exact.tmux_target = Some("learning:7.0".into());
        live_exact.tmux_label = Some("learning-cloud-server".into());
        st.sessions
            .insert(live_exact.session_id.clone(), live_exact);

        let mut ended_exact = mk_rec("ended-exact", AgentKind::Claude, None, false);
        ended_exact.state = SessionState::Ended;
        ended_exact.pane_resolution = PaneResolution::Env;
        ended_exact.tmux_target = Some("learning:2.1".into());
        ended_exact.tmux_label = Some("learning-openkernel".into());
        st.sessions
            .insert(ended_exact.session_id.clone(), ended_exact);

        assert!(st.sanitize_orphan_tmux_metadata());
        assert!(!st.sanitize_orphan_tmux_metadata());

        let gl = &st.sessions[&SessionId::new("ghost-live")];
        assert!(gl.pane.is_none());
        assert_eq!(gl.pane_resolution, PaneResolution::Unknown);
        assert!(gl.tmux_target.is_none());
        assert!(gl.tmux_label.is_none());

        let ge = &st.sessions[&SessionId::new("ghost-ended")];
        assert_eq!(ge.pane_resolution, PaneResolution::Unknown);
        assert!(ge.tmux_target.is_none());
        assert!(ge.tmux_label.is_none());

        let le = &st.sessions[&SessionId::new("live-exact")];
        assert_eq!(le.pane.as_ref().map(|p| p.as_str()), Some("%42"));
        assert_eq!(le.tmux_target.as_deref(), Some("learning:7.0"));

        let ee = &st.sessions[&SessionId::new("ended-exact")];
        assert_eq!(ee.tmux_target.as_deref(), Some("learning:2.1"));

        // Pane-less Suspended session (e.g. rolled-over predecessor): clear tmux_target &
        // pane_resolution, but preserve tmux_label for workspace grouping & <window>-prev wake.
        let mut susp_detached = mk_rec("susp-rolled-over", AgentKind::Claude, None, false);
        susp_detached.state = SessionState::Suspended;
        susp_detached.pane_resolution = PaneResolution::Env;
        susp_detached.tmux_target = Some("learning:6.0".into());
        susp_detached.tmux_label = Some("learning-workflow".into());
        susp_detached.rollover_to = Some(SessionId::new("next-uuid"));
        st.sessions
            .insert(susp_detached.session_id.clone(), susp_detached);
        assert!(st.sanitize_orphan_tmux_metadata());
        assert!(!st.sanitize_orphan_tmux_metadata());
        let sd = &st.sessions[&SessionId::new("susp-rolled-over")];
        assert_eq!(sd.pane_resolution, PaneResolution::Unknown);
        assert!(sd.tmux_target.is_none());
        assert_eq!(sd.tmux_label.as_deref(), Some("learning-workflow"));
    }

    #[test]
    fn migrate_session_rollover_links_updates_both_directions_on_legacy_upgrade() {
        let mut st = State::default();
        let old_id = SessionId::new("old-uuid");
        let leg_id = SessionId::new("tmux-%11");
        let real_id = SessionId::new("new-uuid");

        let mut old_rec = mk_rec(old_id.as_str(), AgentKind::Claude, None, false);
        old_rec.state = SessionState::Suspended;
        old_rec.rollover_to = Some(leg_id.clone());
        st.sessions.insert(old_id.clone(), old_rec);

        let mut leg_rec = mk_rec(leg_id.as_str(), AgentKind::Claude, Some("%11"), true);
        leg_rec.rollover_from = Some(old_id.clone());
        st.sessions.insert(leg_id.clone(), leg_rec);

        let real_rec = mk_rec(real_id.as_str(), AgentKind::Claude, Some("%11"), false);
        st.sessions.insert(real_id.clone(), real_rec);

        assert!(st.merge_legacy_into_real(&leg_id, &real_id));
        assert_eq!(
            st.sessions[&old_id].rollover_to.as_ref(),
            Some(&real_id),
            "predecessor rollover_to must follow legacy -> real UUID promotion"
        );
        assert_eq!(
            st.sessions[&real_id].rollover_from.as_ref(),
            Some(&old_id),
            "successor rollover_from must be preserved across legacy -> real UUID promotion"
        );
    }

    #[test]
    fn dedup_split_sessions_never_merges_across_hosts() {
        let mut st = State::default();
        let conv = "7d7da2f3-b998-4a47-a6ce-c34175f0dba7";
        let local_tp = format!(
            "/Users/wujie/.gemini/antigravity-cli/brain/{conv}/.system_generated/logs/transcript.jsonl"
        );
        let remote_tp = format!(
            "/Users/xiling/.gemini/antigravity-cli/brain/{conv}/.system_generated/logs/transcript.jsonl"
        );

        let mut local_real = mk_rec(conv, AgentKind::Agy, Some("%62"), false);
        local_real.transcript_path = Some(local_tp.clone());
        st.sessions
            .insert(local_real.session_id.clone(), local_real);

        let mut remote_leg = mk_rec(
            "mac-xiling:tmux-%41",
            AgentKind::Agy,
            Some("mac-xiling:%41"),
            true,
        );
        remote_leg.host_id = Some(HostId::new("mac-xiling"));
        remote_leg.transcript_path = Some(remote_tp);
        st.sessions
            .insert(remote_leg.session_id.clone(), remote_leg);

        // Same-host split legacy record SHOULD still merge into `local_real`.
        let mut local_leg = mk_rec("tmux-%62", AgentKind::Agy, Some("%62"), true);
        local_leg.transcript_path = Some(local_tp);
        st.sessions.insert(local_leg.session_id.clone(), local_leg);

        assert!(st.dedup_split_sessions());
        assert!(!st.sessions.contains_key(&SessionId::new("tmux-%62")));
        assert!(st.sessions.contains_key(&SessionId::new(conv)));
        assert!(
            st.sessions
                .contains_key(&SessionId::new("mac-xiling:tmux-%41")),
            "dedup_split_sessions must not merge or delete remote host discovered session"
        );
        // Second call has no cross-host merge left to do.
        assert!(!st.dedup_split_sessions());
    }

    #[test]
    fn syncs_persist_across_snapshot_roundtrip_and_migrate_on_merge() {
        let mut st = State::default();
        let leg = mk_rec("vps-1:tmux-%8", AgentKind::Claude, Some("vps-1:%8"), true);
        st.sessions.insert(leg.session_id.clone(), leg);
        let real = mk_rec(
            "vps-1:real-uuid",
            AgentKind::Claude,
            Some("vps-1:%8"),
            false,
        );
        st.sessions.insert(real.session_id.clone(), real);

        let rec = crate::sync::ManagedSyncRecord {
            id: "sf-vps-1-tmux-8-12345678".into(),
            session_id: SessionId::new("vps-1:tmux-%8"),
            host_id: HostId::new("vps-1"),
            ssh_target: "root@vps-1".into(),
            local_path: "/tmp/local".into(),
            remote_path: "/root/proj".into(),
            created_ms: 42,
            paused_by_suspend: false,
            workspace_host: None,
            workspace_group: None,
        };
        st.syncs.insert(rec.id.clone(), rec);

        let snap_json = serde_json::to_string(&st.persistent_snapshot()).unwrap();
        let loaded: State = serde_json::from_str(&snap_json).unwrap();
        assert_eq!(loaded.syncs.len(), 1);
        assert_eq!(
            loaded.syncs["sf-vps-1-tmux-8-12345678"].session_id.as_str(),
            "vps-1:tmux-%8"
        );

        let mut migrated = loaded;
        assert!(migrated.merge_legacy_into_real(
            &SessionId::new("vps-1:tmux-%8"),
            &SessionId::new("vps-1:real-uuid"),
        ));
        assert_eq!(
            migrated.syncs["sf-vps-1-tmux-8-12345678"]
                .session_id
                .as_str(),
            "vps-1:real-uuid"
        );
    }

    #[test]
    fn merge_legacy_into_real_migrates_handoffs_to_and_from_session_ids() {
        let mut st = State::default();
        let leg = SessionId::new("tmux-%47");
        let real = SessionId::new("01a24ea0-real-uuid");
        st.sessions.insert(
            leg.clone(),
            mk_rec("tmux-%47", AgentKind::Codex, Some("%47"), true),
        );
        st.sessions.insert(
            real.clone(),
            mk_rec("01a24ea0-real-uuid", AgentKind::Codex, Some("%47"), false),
        );
        let hid_to = HandoffId::new("H-TO-LEGACY");
        let hid_from = HandoffId::new("H-FROM-LEGACY");
        st.handoffs.insert(
            hid_to.clone(),
            HandoffPacket {
                v: 1,
                id: hid_to.clone(),
                pipeline_id: None,
                created_ms: 150,
                from: AuthorRef {
                    agent: AgentKind::Agy,
                    session_id: SessionId::new("caller"),
                    model: None,
                },
                to: HandoffTarget {
                    agent: Some(AgentKind::Codex),
                    session_id: Some(leg.clone()),
                    pane: None,
                    stage: None,
                },
                intent: HandoffIntent::Review,
                mode: AccessMode::ReadOnly,
                repo: None,
                summary: "review".into(),
                body_md: "body".into(),
                self_test: None,
                todo: vec![],
                refs: vec![],
                diff: None,
                status: HandoffStatus::Pending,
                updated_ms: None,
            },
        );
        st.handoffs.insert(
            hid_from.clone(),
            HandoffPacket {
                v: 1,
                id: hid_from.clone(),
                pipeline_id: None,
                created_ms: 160,
                from: AuthorRef {
                    agent: AgentKind::Codex,
                    session_id: leg.clone(),
                    model: None,
                },
                to: HandoffTarget {
                    agent: Some(AgentKind::Agy),
                    session_id: Some(SessionId::new("caller")),
                    pane: None,
                    stage: None,
                },
                intent: HandoffIntent::Fyi,
                mode: AccessMode::ReadOnly,
                repo: None,
                summary: "reply".into(),
                body_md: "done".into(),
                self_test: None,
                todo: vec![],
                refs: vec![],
                diff: None,
                status: HandoffStatus::Pending,
                updated_ms: None,
            },
        );

        assert!(st.merge_legacy_into_real(&leg, &real));
        assert_eq!(st.handoffs[&hid_to].to.session_id.as_ref(), Some(&real));
        assert_eq!(st.handoffs[&hid_from].from.session_id, real);
    }

    #[test]
    fn feishu_unread_inbox_persists_across_snapshot_roundtrip() {
        let mut st = State::default();
        let empty_json = serde_json::to_value(st.persistent_snapshot()).unwrap();
        assert!(empty_json.get("feishu_unread_inbox").is_none());

        st.feishu_unread_inbox.push(FeishuUnreadInboxItem {
            session_id: SessionId::new("sess-1"),
            state_since_ms: 1_000,
            message_id: "om_msg_1".into(),
            title: Some("Claude finished".into()),
            sent_ms: 1_050,
            escalated_ms: 601_050,
        });
        st.feishu_unread_inbox.push(FeishuUnreadInboxItem {
            session_id: SessionId::new("sess-2"),
            state_since_ms: 2_000,
            message_id: "om_msg_2".into(),
            title: None,
            sent_ms: 2_050,
            escalated_ms: 602_050,
        });

        let snap_json = serde_json::to_string(&st.persistent_snapshot()).unwrap();
        let loaded: State = serde_json::from_str(&snap_json).unwrap();
        assert_eq!(loaded.feishu_unread_inbox, st.feishu_unread_inbox);
    }

    #[test]
    fn notifier_thread_entry_continuity_metadata_backcompat_and_roundtrip() {
        let legacy_json = r#"{
            "notifier_id": "feishu",
            "thread_key": "pane:local:%12",
            "chat_id": "oc_chat_1",
            "root_message_id": "om_root_1",
            "active_session_id": "sess-1",
            "pane_id": "%12",
            "anchor_sig": "sig-1",
            "created_ms": 100,
            "updated_ms": 200
        }"#;
        let legacy: NotifierThreadEntry = serde_json::from_str(legacy_json).unwrap();
        assert_eq!(legacy.tmux_target, None);
        assert_eq!(legacy.resume_id, None);
        let legacy_val = serde_json::to_value(&legacy).unwrap();
        assert!(legacy_val.get("tmux_target").is_none());
        assert!(legacy_val.get("resume_id").is_none());

        let mut st = State::default();
        let enriched = NotifierThreadEntry {
            tmux_target: Some("work:0.1".into()),
            resume_id: Some("res-abc-123".into()),
            ..legacy
        };
        st.notifier_threads
            .insert("feishu|pane:local:%12".into(), enriched.clone());

        let snap_json = serde_json::to_string(&st.persistent_snapshot()).unwrap();
        let loaded: State = serde_json::from_str(&snap_json).unwrap();
        let roundtripped = loaded
            .notifier_threads
            .get("feishu|pane:local:%12")
            .expect("roundtripped notifier thread entry");
        assert_eq!(roundtripped, &enriched);
        assert_eq!(roundtripped.tmux_target.as_deref(), Some("work:0.1"));
        assert_eq!(roundtripped.resume_id.as_deref(), Some("res-abc-123"));
    }

    #[test]
    fn prune_stale_sessions_enforces_retention_for_discovered_and_hook_ended_sessions() {
        let now_ms = 1_800_000_000_000u64;
        let mut st = State::default();

        // 1. Live non-ended session -> kept regardless of age.
        let mut live = mk_rec("live-idle", AgentKind::Claude, None, false);
        live.last_event_ms = now_ms - ENDED_SESSION_RETENTION_MS - 10_000;
        live.state_since_ms = live.last_event_ms;
        st.sessions.insert(live.session_id.clone(), live);

        // 2. Discovered-only ended < 6h -> kept; > 6h -> pruned (+ checkpoints).
        let mut disc_recent = mk_rec("disc-recent-ended", AgentKind::Codex, None, true);
        disc_recent.last_event_ms = now_ms - DISCOVERED_ONLY_ENDED_RETENTION_MS + 60_000;
        disc_recent.state = SessionState::Ended;
        disc_recent.state_since_ms = disc_recent.last_event_ms;
        st.sessions
            .insert(disc_recent.session_id.clone(), disc_recent);

        let mut disc_old = mk_rec("disc-old-ended", AgentKind::Codex, None, true);
        disc_old.last_event_ms = now_ms - DISCOVERED_ONLY_ENDED_RETENTION_MS - 1_000;
        disc_old.state = SessionState::Ended;
        disc_old.state_since_ms = disc_old.last_event_ms;
        st.sessions.insert(disc_old.session_id.clone(), disc_old);
        st.session_checkpoints.insert(
            SessionId::new("disc-old-ended"),
            vec![SessionCheckpoint {
                id: "cp-1".into(),
                session_id: SessionId::new("disc-old-ended"),
                created_ms: 1,
                prompt_preview: "p".into(),
                prompt_text: None,
                turn_hint: None,
                git_root: None,
                tree_sha: None,
                head_sha: None,
                kind: None,
            }],
        );

        // 3. Hook-backed ended at 10h -> kept (< 24h); at 25h -> pruned.
        let mut hook_recent = mk_rec("hook-recent-ended", AgentKind::Agy, None, false);
        hook_recent.last_event_ms = now_ms - 10 * 3_600_000;
        hook_recent.state = SessionState::Ended;
        hook_recent.state_since_ms = hook_recent.last_event_ms;
        st.sessions
            .insert(hook_recent.session_id.clone(), hook_recent);

        let mut hook_old = mk_rec("hook-old-ended", AgentKind::Agy, None, false);
        hook_old.last_event_ms = now_ms - ENDED_SESSION_RETENTION_MS - 3_600_000;
        hook_old.state = SessionState::Ended;
        hook_old.state_since_ms = hook_old.last_event_ms;
        st.sessions.insert(hook_old.session_id.clone(), hook_old);

        // 4. Pipeline-staged ended > 24h -> kept for pipeline history.
        let mut pipe_old = mk_rec("pipe-old-ended", AgentKind::Claude, None, false);
        pipe_old.last_event_ms = now_ms - ENDED_SESSION_RETENTION_MS - 3_600_000;
        pipe_old.state = SessionState::Ended;
        pipe_old.state_since_ms = pipe_old.last_event_ms;
        pipe_old.stage = Some(StageRef {
            pipeline_id: PipelineId::new("pipe-1"),
            stage: StageKind::Plan,
        });
        st.sessions.insert(pipe_old.session_id.clone(), pipe_old);

        let pruned = st.prune_stale_sessions(now_ms);
        assert_eq!(pruned, 2);
        assert!(st.sessions.contains_key(&SessionId::new("live-idle")));
        assert!(st
            .sessions
            .contains_key(&SessionId::new("disc-recent-ended")));
        assert!(st
            .sessions
            .contains_key(&SessionId::new("hook-recent-ended")));
        assert!(st.sessions.contains_key(&SessionId::new("pipe-old-ended")));
        assert!(!st.sessions.contains_key(&SessionId::new("disc-old-ended")));
        assert!(!st.sessions.contains_key(&SessionId::new("hook-old-ended")));
        assert!(!st
            .session_checkpoints
            .contains_key(&SessionId::new("disc-old-ended")));

        // 5. Orphaned idle subagent >24h with missing parent is pruned; live-parent subagent stays.
        let mut orphan_sub = mk_rec("sub-orphan-old", AgentKind::Agy, None, false);
        orphan_sub.is_subagent = true;
        orphan_sub.parent_session_id = Some(SessionId::new("missing-parent"));
        orphan_sub.state = SessionState::Idle;
        orphan_sub.last_event_ms = now_ms - ENDED_SESSION_RETENTION_MS - 1_000;
        orphan_sub.state_since_ms = orphan_sub.last_event_ms;
        st.sessions
            .insert(orphan_sub.session_id.clone(), orphan_sub);

        let mut active_parent_sub = mk_rec("sub-attached", AgentKind::Agy, None, false);
        active_parent_sub.is_subagent = true;
        active_parent_sub.parent_session_id = Some(SessionId::new("live-idle"));
        active_parent_sub.state = SessionState::Idle;
        active_parent_sub.last_event_ms = now_ms - ENDED_SESSION_RETENTION_MS - 1_000;
        active_parent_sub.state_since_ms = active_parent_sub.last_event_ms;
        st.sessions
            .insert(active_parent_sub.session_id.clone(), active_parent_sub);

        assert_eq!(st.prune_stale_sessions(now_ms), 1);
        assert!(!st.sessions.contains_key(&SessionId::new("sub-orphan-old")));
        assert!(st.sessions.contains_key(&SessionId::new("sub-attached")));

        let cascaded = st.cascade_end_subagents_of(&SessionId::new("live-idle"), now_ms);
        assert_eq!(cascaded.len(), 1);
        assert_eq!(cascaded[0].state, SessionState::Ended);
        assert_eq!(
            st.sessions
                .get(&SessionId::new("sub-attached"))
                .unwrap()
                .state,
            SessionState::Ended
        );

        // 6. Ended subagent retained for 2h (not 24h): 3h old pruned, 1h old kept.
        let mut sub_recent_end = mk_rec("sub-end-1h", AgentKind::Agy, None, false);
        sub_recent_end.is_subagent = true;
        sub_recent_end.parent_session_id = Some(SessionId::new("live-idle"));
        sub_recent_end.state = SessionState::Ended;
        sub_recent_end.last_event_ms = now_ms - 3_600_000;
        sub_recent_end.state_since_ms = sub_recent_end.last_event_ms;
        st.sessions
            .insert(sub_recent_end.session_id.clone(), sub_recent_end);

        let mut sub_old_end = mk_rec("sub-end-3h", AgentKind::Agy, None, false);
        sub_old_end.is_subagent = true;
        sub_old_end.parent_session_id = Some(SessionId::new("live-idle"));
        sub_old_end.state = SessionState::Ended;
        sub_old_end.last_event_ms = now_ms - ENDED_SUBAGENT_RETENTION_MS - 3_600_000;
        sub_old_end.state_since_ms = sub_old_end.last_event_ms;
        st.sessions
            .insert(sub_old_end.session_id.clone(), sub_old_end);

        assert_eq!(st.prune_stale_sessions(now_ms), 1);
        assert!(st.sessions.contains_key(&SessionId::new("sub-end-1h")));
        assert!(!st.sessions.contains_key(&SessionId::new("sub-end-3h")));
    }
}
