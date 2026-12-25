//! `DaemonCommand` — shared by UDS, REST, Feishu and CLI (contracts §1.8).

use crate::agent::{AgentKind, Effort};
use crate::artifact::handoff::{
    AccessMode, HandoffIntent, HandoffPacket, HandoffStatus, HandoffStatusEntry, HandoffTarget,
};
use crate::artifact::plan::PlanDoc;
use crate::artifact::rca::RcaReport;
use crate::artifact::report::FinalReport;
use crate::artifact::review::{
    FalsifierSubmission, FalsifierVerdict, FeedbackLabel, G1Result, G2Outcome, ReviewReport,
};
use crate::artifact::triage::TriageReport;
use crate::artifact::{AuthorRef, TestRun};
use crate::id::{
    ArtifactId, BindToken, FindingId, HandoffId, HostId, PaneId, PipelineId, ReviewId, SessionId,
};
use crate::memory::MemoryScope;
use crate::pipeline::{
    ArtifactKind, PipelineOptions, PipelineSource, PipelineSpec, PlaybookKind, StageBinding,
    StageKind,
};
use crate::session::{HostRecord, PaneResolution, SessionRecord, StageRef};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// serde default helper (`true`).
pub fn default_true() -> bool {
    true
}

/// Transient request message: variant size disparity is irrelevant here and
/// boxing would change the frozen field types, so the lint is allowed.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum DaemonCommand {
    /// -> `{"pong":true,"version":String}`
    Ping,
    /// -> `StateSnapshot`
    GetState,
    /// -> `Vec<SessionRecord>`
    ListSessions {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host_id: Option<HostId>,
        #[serde(default)]
        include_subagents: bool,
        #[serde(default)]
        include_ended: bool,
    },
    /// -> `ListHostsResponse`
    ListHosts {
        #[serde(default = "default_true")]
        include_policies: bool,
        #[serde(default = "default_true")]
        include_syncs: bool,
    },
    /// -> `SessionFilesResponse`
    SessionFiles {
        session_id: SessionId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        query: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        grep: Option<String>,
        #[serde(default)]
        regex: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path_prefix: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<usize>,
    },
    /// -> `SessionFileReadResponse`
    ReadSessionFile {
        session_id: SessionId,
        path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        line_start: Option<usize>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        line_end: Option<usize>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_bytes: Option<usize>,
    },
    /// -> `SessionGitDiffResponse`
    SessionGitDiff {
        session_id: SessionId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        file: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        context: Option<usize>,
        #[serde(default)]
        stat_only: bool,
    },
    /// -> `SessionRecord`
    AckSession { session_id: SessionId },
    /// -> `IdentityResolution`
    ResolveIdentity {
        agent: AgentKind,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cwd: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pane: Option<PaneId>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bind_token: Option<BindToken>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_hint: Option<SessionId>,
        /// Ancestor PID chain of the calling process (self -> ppid -> ...), used as a
        /// deterministic fallback when an agent CLI (e.g. Codex) strips `TMUX_PANE` from
        /// MCP subprocesses.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pid_chain: Vec<u32>,
    },
    /// -> `Vec<InboxItem>`
    ReadInbox {
        session_id: SessionId,
        #[serde(default = "default_true")]
        mark_delivered: bool,
    },
    /// -> `CreateHandoffResult`
    CreateHandoff { draft: HandoffDraft },
    /// -> `{}`
    AckHandoff {
        session_id: SessionId,
        handoff_id: HandoffId,
        status: HandoffStatus,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
    },
    /// -> `SubmitOutcome`
    SubmitArtifact {
        session_id: SessionId,
        artifact: ArtifactPayload,
    },
    /// -> `FalsifierOutcome`
    SubmitFalsifierVerdict {
        session_id: SessionId,
        submission: FalsifierSubmission,
    },
    /// -> `{}`
    ReportProgress {
        session_id: SessionId,
        text: String,
        #[serde(default)]
        notify_human: bool,
    },
    /// -> `ParsedBinding` (defaults applied; type lives in starfane-binding)
    ParseUtterance {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        playbook: Option<PlaybookKind>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project: Option<String>,
    },
    /// -> `PipelineSpec` (AwaitingBindingConfirm)
    CreatePipeline { req: CreatePipelineReq },
    /// -> `PipelineSpec` (Running)
    ConfirmPipeline {
        pipeline_id: PipelineId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        overrides: Option<BTreeMap<StageKind, StageBinding>>,
    },
    /// -> `PipelineSpec`
    PipelineAction {
        pipeline_id: PipelineId,
        action: PipelineAction,
    },
    /// -> `Vec<PipelineSpec>`
    ListPipelines {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project: Option<String>,
        #[serde(default)]
        include_done: bool,
    },
    /// -> `PipelineSpec`
    GetPipeline { pipeline_id: PipelineId },
    /// -> `ArtifactPayload`
    GetArtifact { id: ArtifactId },
    /// -> `Vec<HandoffPacket>`
    ListHandoffs {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<SessionId>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pipeline_id: Option<PipelineId>,
    },
    /// -> `ReviewRecord`
    GetReview { review_id: ReviewId },
    /// -> `Vec<ReviewRecord>`
    ListReviews {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pipeline_id: Option<PipelineId>,
    },
    /// -> `{}`
    ReviewFeedback {
        review_id: ReviewId,
        finding_id: FindingId,
        label: FeedbackLabel,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
        by: String,
    },
    /// -> `AdjudicatedFinding`
    HumanVerdict {
        review_id: ReviewId,
        finding_id: FindingId,
        verdict: FalsifierVerdict,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
        by: String,
    },
    /// -> `Vec<PrecisionStat>`
    GetPrecision {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agent: Option<AgentKind>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
    },
    /// -> `DeliveryReport` (empty `allow` = `[L0, L1, L2]`)
    Dispatch {
        target: DispatchTarget,
        text: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        attachments: Vec<PasteAttachment>,
        #[serde(default)]
        allow: Vec<DeliveryLevel>,
        /// Explicit interactive send from UI: keep only hard tmux safety checks
        /// (`pane_dead`, `pane_in_mode`, `pane_synchronized`) and inject immediately.
        #[serde(default)]
        interactive: bool,
    },
    /// -> `{"session_id": SessionId, "pane_id": PaneId, "host_id": HostId, "tmux_target": String, "tmux_label": Option<String>, "agent": AgentKind, "model": Option<String>, "effort": Option<String>, "cwd": String}`
    SpawnSession {
        agent: AgentKind,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host_id: Option<HostId>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        effort: Option<Effort>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        service_tier: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project_root: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tmux_session: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prompt: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from_session: Option<SessionId>,
    },
    /// -> `{"message_id": String}`
    FeishuTest { text: String },
    /// -> `BackupSaveOutcome`
    TmuxBackup {
        #[serde(default)]
        force: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host_id: Option<String>,
        #[serde(default)]
        all_hosts: bool,
    },
    /// -> `RestoreReport`
    TmuxRestore {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        file: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        restore_agents: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        restore_mode: Option<String>,
        #[serde(default)]
        dry_run: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host_id: Option<String>,
    },
    /// -> `Vec<SnapshotSummary>`
    ListTmuxBackups {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host_id: Option<String>,
        #[serde(default)]
        all_hosts: bool,
    },
    /// -> `MigratePreflightReport`
    MigratePreflight {
        session_id: SessionId,
        target_host: HostId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target_dir: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mode: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        code_sync: Option<String>,
    },
    /// -> `MigrateJobRecord`
    MigrateSession {
        session_id: SessionId,
        target_host: HostId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target_dir: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mode: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        code_sync: Option<String>,
        #[serde(default = "default_true")]
        suspend_source: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tmux_session: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        window_name: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        extra_excludes: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        effort: Option<String>,
    },
    /// -> `MigrateJobRecord`
    GetMigrationJob { job_id: String },
    /// -> `{"hits": Vec<MemorySearchHit>, "stats": MemoryStats}`
    MemorySearch {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        query: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scope: Option<MemoryScope>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tag: Option<String>,
        #[serde(default)]
        include_archived: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<usize>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from_session: Option<SessionId>,
    },
    /// -> `{"memory": MemoryRecord, "deduplicated": bool}`
    MemorySave {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scope: Option<MemoryScope>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project: Option<String>,
        title: String,
        content: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        tags: Vec<String>,
        #[serde(default)]
        pinned: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source_agent: Option<AgentKind>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from_session: Option<SessionId>,
    },
    /// -> `{"memory": MemoryRecord}`
    MemoryUpdate {
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scope: Option<MemoryScope>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        content: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tags: Option<Vec<String>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pinned: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        archived: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from_session: Option<SessionId>,
    },
    /// -> `{"id": String, "archived": bool, "deleted": bool}`
    MemoryForget {
        id: String,
        #[serde(default)]
        hard_delete: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from_session: Option<SessionId>,
    },
    /// -> `{}`
    Shutdown,
}

impl DaemonCommand {
    /// snake_case command name (the `cmd` tag value).
    pub fn name(&self) -> &'static str {
        match self {
            DaemonCommand::Ping => "ping",
            DaemonCommand::GetState => "get_state",
            DaemonCommand::ListSessions { .. } => "list_sessions",
            DaemonCommand::ListHosts { .. } => "list_hosts",
            DaemonCommand::SessionFiles { .. } => "session_files",
            DaemonCommand::ReadSessionFile { .. } => "read_session_file",
            DaemonCommand::SessionGitDiff { .. } => "session_git_diff",
            DaemonCommand::AckSession { .. } => "ack_session",
            DaemonCommand::ResolveIdentity { .. } => "resolve_identity",
            DaemonCommand::ReadInbox { .. } => "read_inbox",
            DaemonCommand::CreateHandoff { .. } => "create_handoff",
            DaemonCommand::AckHandoff { .. } => "ack_handoff",
            DaemonCommand::SubmitArtifact { .. } => "submit_artifact",
            DaemonCommand::SubmitFalsifierVerdict { .. } => "submit_falsifier_verdict",
            DaemonCommand::ReportProgress { .. } => "report_progress",
            DaemonCommand::ParseUtterance { .. } => "parse_utterance",
            DaemonCommand::CreatePipeline { .. } => "create_pipeline",
            DaemonCommand::ConfirmPipeline { .. } => "confirm_pipeline",
            DaemonCommand::PipelineAction { .. } => "pipeline_action",
            DaemonCommand::ListPipelines { .. } => "list_pipelines",
            DaemonCommand::GetPipeline { .. } => "get_pipeline",
            DaemonCommand::GetArtifact { .. } => "get_artifact",
            DaemonCommand::ListHandoffs { .. } => "list_handoffs",
            DaemonCommand::GetReview { .. } => "get_review",
            DaemonCommand::ListReviews { .. } => "list_reviews",
            DaemonCommand::ReviewFeedback { .. } => "review_feedback",
            DaemonCommand::HumanVerdict { .. } => "human_verdict",
            DaemonCommand::GetPrecision { .. } => "get_precision",
            DaemonCommand::Dispatch { .. } => "dispatch",
            DaemonCommand::SpawnSession { .. } => "spawn_session",
            DaemonCommand::FeishuTest { .. } => "feishu_test",
            DaemonCommand::TmuxBackup { .. } => "tmux_backup",
            DaemonCommand::TmuxRestore { .. } => "tmux_restore",
            DaemonCommand::ListTmuxBackups { .. } => "list_tmux_backups",
            DaemonCommand::MigratePreflight { .. } => "migrate_preflight",
            DaemonCommand::MigrateSession { .. } => "migrate_session",
            DaemonCommand::GetMigrationJob { .. } => "get_migration_job",
            DaemonCommand::MemorySearch { .. } => "memory_search",
            DaemonCommand::MemorySave { .. } => "memory_save",
            DaemonCommand::MemoryUpdate { .. } => "memory_update",
            DaemonCommand::MemoryForget { .. } => "memory_forget",
            DaemonCommand::Shutdown => "shutdown",
        }
    }
}

/// Header fields (`id` / `created_ms` / `author`) may be omitted; the daemon overwrites them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ArtifactPayload {
    Plan(PlanDoc),
    Review(ReviewReport),
    Triage(TriageReport),
    Rca(RcaReport),
    Report(FinalReport),
}

impl ArtifactPayload {
    pub fn kind(&self) -> ArtifactKind {
        match self {
            ArtifactPayload::Plan(_) => ArtifactKind::Plan,
            ArtifactPayload::Review(_) => ArtifactKind::Review,
            ArtifactPayload::Triage(_) => ArtifactKind::Triage,
            ArtifactPayload::Rca(_) => ArtifactKind::Rca,
            ArtifactPayload::Report(_) => ArtifactKind::Report,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SubmitOutcome {
    pub artifact_id: ArtifactId,
    /// G1 passed (report-level for reviews).
    pub accepted: bool,
    #[serde(default)]
    pub g1: G1Result,
    /// review: keyed by finding_id; triage/rca: `"hypotheses[0]"` / `"root_cause"`.
    #[serde(default)]
    pub g2: BTreeMap<String, G2Outcome>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_id: Option<ReviewId>,
    #[serde(default)]
    pub pending_falsifier: Vec<FindingId>,
    /// Next-step hint for the agent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<String>,
}

/// Return data of `SubmitFalsifierVerdict`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FalsifierOutcome {
    pub accepted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub g2: Option<G2Outcome>,
    pub effective: FalsifierVerdict,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandoffDraft {
    pub from_session: SessionId,
    pub to: HandoffTarget,
    pub intent: HandoffIntent,
    pub mode: AccessMode,
    pub summary: String,
    pub body_md: String,
    #[serde(default)]
    pub todo: Vec<String>,
    #[serde(default)]
    pub refs: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub self_test: Option<TestRun>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub include_diff: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow_cross_project: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow_human_session: Option<bool>,
}

/// Request body for `POST /api/peer/handoffs/deliver` (Hub -> Peer handoff deposit).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PeerHandoffDeliverRequest {
    /// Unqualified local `session_id` on the receiving peer.
    pub target_session_id: SessionId,
    pub packet: HandoffPacket,
    pub inbox_item: InboxItem,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wake_line: Option<String>,
}

/// Response payload for `POST /api/peer/handoffs/deliver`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerHandoffDeliverResponse {
    pub handoff_id: HandoffId,
    pub delivery: DeliveryReport,
}

/// Return data of `CreateHandoff`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CreateHandoffResult {
    pub handoff_id: HandoffId,
    pub delivery: DeliveryReport,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum IdentityResolution {
    Resolved {
        session_id: SessionId,
        via: PaneResolution,
    },
    Ambiguous {
        candidates: Vec<SessionRecord>,
    },
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InboxKind {
    Task,
    Handoff,
    Message,
    ReviewFindings,
    FalsifyRequest,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InboxItem {
    pub id: String,
    pub kind: InboxKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<AuthorRef>,
    pub created_ms: u64,
    pub title: String,
    /// Fully rendered; usable directly as the agent's task description.
    pub body_md: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stage: Option<StageRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact: Option<ArtifactId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handoff_id: Option<HandoffId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_id: Option<ReviewId>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CreatePipelineReq {
    pub playbook: PlaybookKind,
    pub project_root: String,
    pub goal: String,
    /// Missing stages fall back to team.toml defaults.
    #[serde(default)]
    pub bindings: BTreeMap<StageKind, StageBinding>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub options: Option<PipelineOptions>,
    pub source: PipelineSource,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum PipelineAction {
    ApprovePlan,
    RequestChanges { note: String },
    Cancel,
    ContinueDeep,
    StopDeep,
    AdoptMitigation,
    RetryStage { stage: StageKind },
    SkipStage { stage: StageKind },
}

/// A pasted text snippet or uploaded image attached to a [`DaemonCommand::Dispatch`] request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PasteAttachment {
    /// Attachment kind: `"text"` (default) or `"image"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub content: String,
    /// Server-side path under `<state_dir>/inputs/` for `"image"` attachments.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Optional inline anchor token inside `Dispatch.text` (e.g. `"[粘贴 #1]"` or `"[图片 #1]"`).
    /// When present and found in `text`, the attachment is expanded in-place to preserve
    /// the user's exact interleaving order of quotes, images, and follow-up questions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DispatchTarget {
    Session {
        id: SessionId,
    },
    Pane {
        id: PaneId,
    },
    Stage {
        pipeline_id: PipelineId,
        stage: StageKind,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryLevel {
    L0Inbox,
    L1CodexQueue,
    L2Inject,
    L4Spawn,
}

impl DeliveryLevel {
    /// Used when `Dispatch.allow` is empty.
    pub const DEFAULT_ALLOW: [DeliveryLevel; 3] = [
        DeliveryLevel::L0Inbox,
        DeliveryLevel::L1CodexQueue,
        DeliveryLevel::L2Inject,
    ];
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryStatus {
    Delivered,
    Queued,
    Unconfirmed,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GateCheck {
    PaneAlive,
    NotInMode,
    NotSynchronized,
    AgentIdle,
    UserInactive,
    InputEmpty,
    Ack,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GateReport {
    pub passed: bool,
    pub checks: Vec<(GateCheck, bool)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl GateReport {
    /// Build from individual check results; `passed` = all true.
    pub fn from_checks(checks: Vec<(GateCheck, bool)>, detail: Option<String>) -> Self {
        let passed = !checks.is_empty() && checks.iter().all(|(_, ok)| *ok);
        GateReport {
            passed,
            checks,
            detail,
        }
    }

    pub fn failed_checks(&self) -> Vec<GateCheck> {
        self.checks
            .iter()
            .filter(|(_, ok)| !ok)
            .map(|(c, _)| *c)
            .collect()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryReport {
    pub level: DeliveryLevel,
    pub status: DeliveryStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gate: Option<GateReport>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pane: Option<PaneId>,
    /// Optional ACK status detail (e.g. `"unverified_legacy"` for discovered-only panes).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ack: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttentionItem {
    /// `binding_confirm` | `plan_approval` | `blocked` | `needs_human_finding` |
    /// `triage_ready` | `delivery_unconfirmed` | `feishu_unread`
    pub kind: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pipeline_id: Option<PipelineId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<SessionId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_id: Option<ReviewId>,
    pub since_ms: u64,
}

/// Attention kinds (`AttentionItem.kind`).
pub mod attention {
    pub const BINDING_CONFIRM: &str = "binding_confirm";
    pub const PLAN_APPROVAL: &str = "plan_approval";
    pub const BLOCKED: &str = "blocked";
    pub const NEEDS_HUMAN_FINDING: &str = "needs_human_finding";
    pub const TRIAGE_READY: &str = "triage_ready";
    pub const DELIVERY_UNCONFIRMED: &str = "delivery_unconfirmed";
    pub const TURN_UNREAD: &str = "turn_unread";
    pub const FEISHU_UNREAD: &str = "feishu_unread";
}

/// Active AGY `LogProgress` disk-burn alert surfaced by Starfane's Disk-Burn Guard.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskBurnAlert {
    pub id: String,
    pub host_id: String,
    pub host_display_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<SessionId>,
    pub session_label: String,
    pub file_path: String,
    pub file_name: String,
    pub file_size_bytes: u64,
    pub estimated_write_bps: u64,
    pub consecutive_rewrites: u32,
    pub first_seen_ms: u64,
    pub updated_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StateSnapshot {
    pub v: u32,
    pub version: String,
    pub started_ms: u64,
    #[serde(default)]
    pub sessions: Vec<SessionRecord>,
    #[serde(default)]
    pub pipelines: Vec<PipelineSpec>,
    #[serde(default)]
    pub attention: Vec<AttentionItem>,
    pub event_seq: u64,
    /// Active handoff statuses (`handoff_id -> {status, updated_ms}`) for peer sync.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub handoff_statuses: BTreeMap<HandoffId, HandoffStatusEntry>,
    /// Active AGY `task-*.log` disk-burn alerts across local & SSH hosts.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub disk_alerts: Vec<DiskBurnAlert>,
    /// Observed AGY conversation DB+WAL sizes in bytes keyed by session_id (in-memory only).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub agy_db_sizes: BTreeMap<SessionId, u64>,
}

/// Configured `[agents.<kind>]` host routing policy returned by `list_hosts`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentHostPolicyInfo {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_host: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_hosts: Vec<String>,
}

/// In-memory Mutagen sync mapping summary returned by `list_hosts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostSyncSummary {
    pub id: String,
    pub session_id: SessionId,
    pub host_id: HostId,
    pub local_path: String,
    pub remote_path: String,
    #[serde(default)]
    pub paused_by_suspend: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
}

/// Cached summary of installed skills on a host (included in `ListHostsResponse` when scanned).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostSkillsSummary {
    pub count: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub names: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scanned_ms: Option<u64>,
}

/// Host entry in `ListHostsResponse`, flattening [`HostRecord`] with known project roots.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostListItem {
    #[serde(flatten)]
    pub host: HostRecord,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub known_projects: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skills_summary: Option<HostSkillsSummary>,
}

/// Return data of `DaemonCommand::ListHosts`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListHostsResponse {
    #[serde(default)]
    pub hosts: Vec<HostListItem>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub agent_policies: BTreeMap<String, AgentHostPolicyInfo>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub syncs: Vec<HostSyncSummary>,
}

/// Workspace file entry returned by `DaemonCommand::SessionFiles` when `grep` is omitted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionFileItem {
    pub path: String,
    pub name: String,
    pub dir: String,
    /// `"prefix"`, `"substring"`, `"fuzzy"`, or `"top"`.
    pub match_kind: String,
}

/// Workspace grep match returned by `DaemonCommand::SessionFiles` when `grep` is set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionGrepMatch {
    pub path: String,
    pub line: usize,
    pub text: String,
}

/// Return data of `DaemonCommand::SessionFiles`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionFilesResponse {
    pub session_id: SessionId,
    pub host_id: String,
    pub is_remote: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root: Option<String>,
    #[serde(default)]
    pub query: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grep: Option<String>,
    #[serde(default)]
    pub total_indexed: usize,
    #[serde(default)]
    pub truncated: bool,
    /// `"git"`, `"walk"`, `"remote_git"`, `"remote_walk"`, `"grep"`, `"remote_grep"`, or `"none"`.
    pub source: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub items: Vec<SessionFileItem>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub matches: Vec<SessionGrepMatch>,
}

/// Return data of `DaemonCommand::ReadSessionFile`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionFileReadResponse {
    pub session_id: SessionId,
    pub host_id: String,
    pub path: String,
    pub canonical_path: String,
    pub line_start: usize,
    pub line_end: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_lines: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_bytes: Option<u64>,
    #[serde(default)]
    pub truncated: bool,
    pub content: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionGitDiffSummary {
    pub files_changed: usize,
    pub insertions: usize,
    pub deletions: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionGitDiffLine {
    /// `"ctx"`, `"add"`, or `"del"`.
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old_lineno: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_lineno: Option<u32>,
    pub content: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionGitDiffHunk {
    pub header: String,
    pub old_start: u32,
    pub new_start: u32,
    #[serde(default)]
    pub lines: Vec<SessionGitDiffLine>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionGitDiffFile {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old_path: Option<String>,
    /// `"modified" | "added" | "deleted" | "renamed" | "copied" | "untracked"`
    pub status: String,
    pub insertions: usize,
    pub deletions: usize,
    #[serde(default)]
    pub binary: bool,
    #[serde(default)]
    pub truncated: bool,
    #[serde(default)]
    pub hunks: Vec<SessionGitDiffHunk>,
}

/// Return data of `DaemonCommand::SessionGitDiff`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionGitDiffResponse {
    pub session_id: String,
    pub host_id: String,
    pub is_git_repo: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo_root: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default)]
    pub summary: SessionGitDiffSummary,
    #[serde(default)]
    pub files: Vec<SessionGitDiffFile>,
    #[serde(default)]
    pub truncated: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenUsageTotals {
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default)]
    pub cache_read_tokens: u64,
    #[serde(default)]
    pub total_tokens: u64,
}

impl TokenUsageTotals {
    /// Construct normalized token totals (`total_tokens = input_tokens + output_tokens`).
    pub fn from_counts(input_tokens: u64, output_tokens: u64, cache_read_tokens: u64) -> Self {
        Self {
            input_tokens,
            output_tokens,
            cache_read_tokens,
            total_tokens: input_tokens.saturating_add(output_tokens),
        }
    }

    pub fn add_assign(&mut self, rhs: &TokenUsageTotals) {
        self.input_tokens = self.input_tokens.saturating_add(rhs.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(rhs.output_tokens);
        self.cache_read_tokens = self.cache_read_tokens.saturating_add(rhs.cache_read_tokens);
        self.total_tokens = self.input_tokens.saturating_add(self.output_tokens);
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DailyUsageBucket {
    pub date: String,
    #[serde(flatten)]
    pub totals: TokenUsageTotals,
    #[serde(default)]
    pub by_agent: BTreeMap<String, TokenUsageTotals>,
    #[serde(default)]
    pub session_count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionUsageRankItem {
    pub session_id: SessionId,
    pub agent: AgentKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default)]
    pub active: bool,
    #[serde(flatten)]
    pub totals: TokenUsageTotals,
    #[serde(default)]
    pub last_active_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageSummaryResponse {
    pub days: usize,
    pub tz_offset: String,
    pub today_date: String,
    pub today: TokenUsageTotals,
    pub last_7_days: TokenUsageTotals,
    pub last_30_days: TokenUsageTotals,
    pub range_totals: TokenUsageTotals,
    #[serde(default)]
    pub by_agent_range: BTreeMap<String, TokenUsageTotals>,
    #[serde(default)]
    pub daily: Vec<DailyUsageBucket>,
    #[serde(default)]
    pub top_sessions: Vec<SessionUsageRankItem>,
    pub updated_ms: u64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn command_tags() {
        let c: DaemonCommand = serde_json::from_value(json!({
            "cmd": "read_inbox", "session_id": "s1"
        }))
        .unwrap();
        match &c {
            DaemonCommand::ReadInbox {
                mark_delivered,
                session_id,
            } => {
                assert!(*mark_delivered);
                assert_eq!(session_id.as_str(), "s1");
            }
            other => panic!("unexpected {other:?}"),
        }
        assert_eq!(c.name(), "read_inbox");
        let v = serde_json::to_value(DaemonCommand::GetState).unwrap();
        assert_eq!(v, json!({"cmd": "get_state"}));
    }

    #[test]
    fn pipeline_action_and_dispatch_shapes() {
        let a = PipelineAction::RequestChanges { note: "x".into() };
        assert_eq!(
            serde_json::to_value(&a).unwrap(),
            json!({"action":"request_changes","note":"x"})
        );
        let d = DispatchTarget::Stage {
            pipeline_id: PipelineId::new("P-1"),
            stage: StageKind::Implement,
        };
        assert_eq!(
            serde_json::to_value(&d).unwrap(),
            json!({"type":"stage","pipeline_id":"P-1","stage":"implement"})
        );
    }

    #[test]
    fn gate_report_passed() {
        let g = GateReport::from_checks(
            vec![(GateCheck::PaneAlive, true), (GateCheck::InputEmpty, false)],
            None,
        );
        assert!(!g.passed);
        assert_eq!(g.failed_checks(), vec![GateCheck::InputEmpty]);
        assert!(!GateReport::from_checks(vec![], None).passed);
        let v = serde_json::to_value(&g).unwrap();
        assert_eq!(v["checks"][0], json!(["pane_alive", true]));
    }

    #[test]
    fn identity_resolution_shape() {
        let r = IdentityResolution::Resolved {
            session_id: SessionId::new("s"),
            via: PaneResolution::BindToken,
        };
        assert_eq!(
            serde_json::to_value(&r).unwrap(),
            json!({"status":"resolved","session_id":"s","via":"bind_token"})
        );
        assert_eq!(
            serde_json::to_value(IdentityResolution::Unknown).unwrap(),
            json!({"status":"unknown"})
        );
    }
}
