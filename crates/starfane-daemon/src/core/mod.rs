//! `Core`: shared daemon state + command dispatch (contracts §7).

pub mod agent_upgrade;
pub mod backup;
pub use backup::{AllHostsBackupReport, HostBackupOutcome, HostBackupStatus};
pub mod codex_history;
mod delivery;
pub(crate) mod discover;
pub mod disk_guard;
mod engine;
pub mod git_diff;
pub mod hosts_admin;
mod ingest;
pub(crate) mod linked_docs;
pub(crate) mod local_files;
pub(crate) mod memory;
pub(crate) mod metrics;
pub mod model_switch;
pub(crate) mod models;
pub mod net_probe;
pub mod pairing;
pub mod ports;
pub mod qr_svg;
pub(crate) mod quota;
pub(crate) mod recovery;
mod review;
pub mod rewind;
pub mod rollover;
pub(crate) mod router;
pub(crate) mod session_search;
pub mod skills;
pub(crate) mod slash;
pub(crate) mod state;
mod tasks;
pub(crate) mod transcript;
pub use transcript::TranscriptQuery;
pub(crate) mod uploads;
pub(crate) mod usage;
pub(crate) mod util;
pub(crate) mod workspace_files;

use crate::access::AccessGate;
use crate::config::{StarfaneConfig, TeamConfig};
use crate::nodes::{
    build_remote_providers_with_shared_mirror, HostProbeOutcome, HostPushSignal, LocalMuxPool,
    NodeProvider, NodeSnapshot,
};
use crate::notice::{FeishuSender, Notice, NoticeKind};
use crate::notify::{NotifyRouteContext, NotifyRouter};
use crate::store::{write_private, Store};
use crate::{DaemonConfig, DaemonError};
use starfane_proto::*;
use state::State;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, RwLock};
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, mpsc, oneshot, watch, Notify};

/// Result of preparing and staging a workspace-bound Mutagen sync prior to remote spawn.
pub struct PreparedWorkspaceSync {
    pub record: crate::sync::ManagedSyncRecord,
    pub resolved_remote_dir: String,
    pub sync_warning: Option<String>,
}

const SNAPSHOT_INTERVAL: Duration = Duration::from_secs(3);
const SPOOL_INTERVAL: Duration = Duration::from_secs(5);
const MAINTENANCE_INITIAL_DELAY: Duration = Duration::from_secs(10);
const MAINTENANCE_INTERVAL: Duration = Duration::from_secs(6 * 3600);
const SESSION_PRUNE_INTERVAL: Duration = Duration::from_secs(3600);
const DISCOVER_INTERVAL: Duration = Duration::from_secs(3);
const REMOTE_SYNC_BUSY_FAST_INTERVAL: Duration = Duration::from_secs(3);
const REMOTE_SYNC_BUSY_SLOW_INTERVAL: Duration = Duration::from_secs(5);
const REMOTE_SYNC_RECENT_IDLE_INTERVAL: Duration = Duration::from_secs(5);
const REMOTE_SYNC_IDLE_INTERVAL: Duration = Duration::from_secs(8);
const REMOTE_PEER_SSE_RECONCILE_INTERVAL: Duration = Duration::from_secs(30);
const REMOTE_IDLE_LONG_MS: u64 = 60_000;
const REMOTE_BACKOFF_SLACK_MS: u64 = 25;
const REMOTE_RETRY_MAX_SLEEP_MS: u64 = 65_000;
const EVENT_CHANNEL: usize = 1024;
const MIGRATION_HISTORY_LIMIT: usize = 64;
const FEISHU_RATE_WINDOW_MS: u64 = 60_000;

type RemoteSlashCacheMap =
    HashMap<(String, Option<AgentKind>), (Instant, slash::SlashCommandsResponse)>;
type CachedLocalModelCatalog = (Instant, Vec<(u64, u64)>, models::ModelCatalog, bool);
const MAX_FEISHU_NOTICES_PER_WINDOW: usize = 6;
/// Maximum serialized byte size of inline `appended_messages` in `DaemonEvent::Output` (32 KiB).
pub(crate) const MAX_INLINE_OUTPUT_BYTES: usize = 32 * 1024;
/// Maximum byte length of inline `live_tail` in `DaemonEvent::Output` (8 KiB).
pub(crate) const MAX_INLINE_LIVE_TAIL_BYTES: usize = 8 * 1024;
/// Maximum number of messages serialized inline in a single `DaemonEvent::Output` push.
pub(crate) const MAX_INLINE_OUTPUT_MESSAGES: usize = 64;

/// Off-state IO caches (SQLite, `lsof`, transcript telemetry) kept outside `Mutex<State>`
/// so blocking disk/subprocess queries never contend with control-plane reads/writes.
#[derive(Debug, Default)]
pub(crate) struct TelemetryCaches {
    pub agy_step_timings_cache: metrics::AgyStepTimingCache,
    pub codex_threads_cache: metrics::CodexThreadCache,
    pub agy_convs_cache: metrics::AgyConvCache,
    pub agy_presence_cache: metrics::AgyPresenceCache,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FeishuRateDecision {
    Allow,
    EmitThrottleSummary,
    Drop,
}

/// Global sliding-window rate limiter protecting Feishu against unexpected notification storms.
pub(crate) fn check_feishu_rate_limit(st: &mut State, now_ms: u64) -> FeishuRateDecision {
    while let Some(&oldest) = st.feishu_sent_ms.front() {
        if now_ms.saturating_sub(oldest) >= FEISHU_RATE_WINDOW_MS {
            st.feishu_sent_ms.pop_front();
        } else {
            break;
        }
    }
    if st.feishu_sent_ms.len() < MAX_FEISHU_NOTICES_PER_WINDOW {
        st.feishu_sent_ms.push_back(now_ms);
        return FeishuRateDecision::Allow;
    }
    if st
        .feishu_rate_warned_window_ms
        .is_some_and(|w| now_ms.saturating_sub(w) < FEISHU_RATE_WINDOW_MS)
    {
        return FeishuRateDecision::Drop;
    }
    st.feishu_rate_warned_window_ms = Some(now_ms);
    FeishuRateDecision::EmitThrottleSummary
}

#[derive(Clone)]
pub struct Core {
    pub(crate) inner: Arc<Inner>,
}

/// Shared SSE broadcast payload with lazy single-serialization `OnceLock` cache.
#[derive(Debug)]
pub struct BroadcastEvent {
    pub event: DaemonEvent,
    sse_json: OnceLock<Option<String>>,
}

impl BroadcastEvent {
    pub fn new(event: DaemonEvent) -> Self {
        Self {
            event,
            sse_json: OnceLock::new(),
        }
    }

    pub fn sse_json(&self) -> Option<&str> {
        self.sse_json
            .get_or_init(|| serde_json::to_string(&self.event).ok())
            .as_deref()
    }
}

impl std::ops::Deref for BroadcastEvent {
    type Target = DaemonEvent;

    fn deref(&self) -> &Self::Target {
        &self.event
    }
}

pub(crate) struct SseSubscriberGuard {
    count: Arc<AtomicUsize>,
}

impl Drop for SseSubscriberGuard {
    fn drop(&mut self) {
        self.count.fetch_sub(1, Ordering::AcqRel);
    }
}

pub(crate) const CAPTURE_CACHE_TTL: Duration = Duration::from_millis(40);
pub(crate) const CAPTURE_CACHE_MAX_ENTRIES: usize = 64;

pub(crate) type CaptureKey = (PaneId, starfane_tmux::CaptureRequest);
pub(crate) type CaptureWaiter =
    watch::Receiver<Option<Result<starfane_tmux::PanePreview, ApiError>>>;

#[derive(Default)]
pub(crate) struct CaptureCache {
    pub(crate) entries: HashMap<CaptureKey, (u64, Instant, starfane_tmux::PanePreview)>,
    pub(crate) gen: HashMap<PaneId, u64>,
    pub(crate) in_flight: HashMap<CaptureKey, CaptureWaiter>,
}

pub(crate) struct Inner {
    pub cfg: StarfaneConfig,
    pub config_path: PathBuf,
    pub state_dir: PathBuf,
    pub web_dir: Option<PathBuf>,
    pub started_ms: u64,
    pub web_token: String,
    pub state: Mutex<State>,
    pub events: broadcast::Sender<Arc<BroadcastEvent>>,
    pub replay: Mutex<VecDeque<Arc<BroadcastEvent>>>,
    pub seq: AtomicU64,
    pub(crate) sse_subscribers: Arc<AtomicUsize>,
    pub(crate) sse_wake: Arc<Notify>,
    pub notice_tx: mpsc::UnboundedSender<Notice>,
    pub notice_rx: Mutex<Option<mpsc::UnboundedReceiver<Notice>>>,
    pub im_notice_tx: broadcast::Sender<crate::im::ImOutboundNotice>,
    pub feishu: RwLock<Option<Arc<dyn FeishuSender>>>,
    pub(crate) feishu_diag: Arc<crate::feishu_diag::FeishuDiagnosticsTracker>,
    pub tmux: starfane_tmux::Tmux,
    pub mux: LocalMuxPool,
    pub access_gate: AccessGate,
    pub notify_router: NotifyRouter,
    pub shared_remote_mirror: Arc<crate::remote_mirror::RemoteTranscriptMirror>,
    pub node_configs: RwLock<Vec<crate::config::NodeConfig>>,
    pub remote_nodes: RwLock<HashMap<HostId, Arc<dyn NodeProvider>>>,
    pub remote_wake: RwLock<HashMap<HostId, Arc<Notify>>>,
    pub remote_cancel: RwLock<HashMap<HostId, watch::Sender<bool>>>,
    pub supervisors_started: AtomicBool,
    pub store: Store,
    pub acks: Mutex<HashMap<SessionId, Vec<oneshot::Sender<()>>>>,
    pub dirty: AtomicBool,
    pub snapshot_in_flight: AtomicBool,
    pub shutdown: Notify,
    pub shutdown_tx: watch::Sender<bool>,
    pub startup_restore_done: AtomicBool,
    pub last_attention: Mutex<Vec<AttentionItem>>,
    pub model_catalog: Mutex<Option<CachedLocalModelCatalog>>,
    pub model_catalog_lock: tokio::sync::Mutex<()>,
    pub model_catalog_refreshing: AtomicBool,
    pub remote_model_catalogs: Mutex<HashMap<String, (Instant, models::ModelCatalog)>>,
    pub slash_cache: Mutex<slash::SlashCache>,
    pub remote_slash_cache: Mutex<RemoteSlashCacheMap>,
    pub telemetry: Mutex<TelemetryCaches>,
    pub transcript_index: Arc<transcript::TranscriptIndexCache>,
    pub(crate) doc_registry: Arc<linked_docs::DocMatcherRegistry>,
    pub(crate) doc_resolvers: Vec<Arc<dyn linked_docs::DocTitleResolver>>,
    pub(crate) doc_title_cache: Arc<linked_docs::DocTitleCache>,
    pub(crate) recovery: Mutex<recovery::RecoveryTracker>,
    pub(crate) idle_poke: Mutex<delivery::IdlePokeTracker>,
    pub discovery_cache: Mutex<discover::DiscoveryScanCache>,
    pub(crate) usage_ledger: Mutex<usage::UsageLedger>,
    pub(crate) quota: Arc<quota::QuotaManager>,
    pub(crate) sync_client: crate::sync::MutagenClient,
    pub(crate) migrations: Mutex<HashMap<String, crate::migrate::MigrateJobRecord>>,
    pub(crate) remote_auto_restored: Mutex<HashSet<(HostId, u64)>>,
    pub(crate) memory_sync: Mutex<memory::MemorySyncRuntime>,
    pub(crate) skills_cache: Mutex<skills::SkillsCache>,
    pub(crate) pairing: pairing::PairingService,
    pub(crate) ports_cache: Mutex<ports::PortsCache>,
    pub(crate) capture_cache: Mutex<CaptureCache>,
    pub(crate) disk_guard: Mutex<disk_guard::DiskGuardState>,
    pub(crate) agent_upgrades: Mutex<agent_upgrade::AgentUpgradeState>,
    pub(crate) event_batch_tx: OnceLock<mpsc::UnboundedSender<EventBatchMsg>>,
}

const EVENT_BATCH_MAX_SIZE: usize = 64;
const EVENT_BATCH_WINDOW: Duration = Duration::from_millis(100);

pub(crate) fn translate_interactive_keys_for_session(
    agent: AgentKind,
    state: SessionState,
    keys: &[String],
    has_text: bool,
) -> Vec<String> {
    if agent == AgentKind::Dsh
        && state == SessionState::Working
        && !has_text
        && keys.len() == 1
        && keys[0] == "Escape"
    {
        return vec!["C-c".to_string()];
    }
    keys.to_vec()
}

pub(crate) enum EventBatchMsg {
    Event(Box<NormalizedEvent>),
    Flush(oneshot::Sender<()>),
}

/// Level-triggered shutdown waiter whose future is unconditionally `Send`
/// (avoids keeping `watch::Ref` alive inside `tokio::select!` branches).
pub(crate) async fn wait_shutdown(rx: &mut watch::Receiver<bool>) {
    while !*rx.borrow_and_update() {
        if rx.changed().await.is_err() {
            return;
        }
    }
}

#[derive(serde::Serialize)]
struct DiscoveryPolicyView {
    global_auto_suspend_idle_mins: u64,
    auto_spawned_idle_suspend_mins: u64,
    auto_spawned_max_awake_idle_per_host: usize,
    auto_spawned_suspended_archive_hours: u64,
}

#[derive(serde::Serialize)]
struct StateApiData<'a> {
    v: u32,
    version: &'static str,
    started_ms: u64,
    sessions: Vec<SessionRecord>,
    pipelines: Vec<PipelineSpec>,
    attention: Vec<AttentionItem>,
    event_seq: u64,
    handoff_statuses: BTreeMap<HandoffId, HandoffStatusEntry>,
    feishu_muted_until_ms: Option<u64>,
    global_mute_until_ms: Option<u64>,
    channel_mutes: BTreeMap<String, u64>,
    any_muted: bool,
    notifiers: Vec<crate::notify::NotifierStatus>,
    hosts: Vec<HostRecord>,
    agent_policies: &'a crate::config::AgentsConfig,
    custom_agents: Vec<starfane_adapters::CustomAgentSpec>,
    #[serde(skip_serializing_if = "Option::is_none")]
    terminal_font: Option<&'a str>,
    has_user_term_font: bool,
    lang: &'static str,
    today_usage: starfane_proto::TokenUsageTotals,
    quota_snapshots: HashMap<String, quota::QuotaSnapshotResponse>,
    memory_count: usize,
    memory_sync: starfane_proto::MemoryAutoSyncStatus,
    ui_hash: &'a str,
    uptime_ms: u64,
    auto_spawned_ids: Vec<String>,
    discovery_policy: DiscoveryPolicyView,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    disk_alerts: Vec<DiskBurnAlert>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    agy_db_sizes: BTreeMap<SessionId, u64>,
}

pub(crate) fn session_state_zh(state: SessionState) -> &'static str {
    match state {
        SessionState::Unknown => "未知",
        SessionState::Starting => "启动中",
        SessionState::Working => "运行中",
        SessionState::Idle => "空闲",
        SessionState::NeedsPermission => "等待审批",
        SessionState::NeedsInput => "等待输入",
        SessionState::Error => "出错",
        SessionState::Suspended => "已休眠",
        SessionState::Ended => "已结束",
    }
}

pub(crate) fn strip_host_colon_prefix<'a>(raw: &'a str, host_id: &str) -> &'a str {
    let t = raw.trim();
    if host_id != LOCAL_HOST_ID {
        if let Some(rest) = t.strip_prefix(host_id).and_then(|s| s.strip_prefix(':')) {
            return rest.trim();
        }
    }
    t
}

fn notifier_entry_host_id(entry: &state::NotifierThreadEntry) -> &str {
    if let Some(rest) = entry
        .thread_key
        .strip_prefix("pane:")
        .or_else(|| entry.thread_key.strip_prefix("win:"))
    {
        if let Some((h, _)) = rest.split_once(':') {
            let h = h.trim();
            if !h.is_empty() {
                return h;
            }
        }
    }
    if let Some(ref p) = entry.pane_id {
        if let (Some(h), _) = starfane_tmux::split_host_prefix(p.as_str()) {
            return h;
        }
    }
    if let Some((prefix, _)) = entry.active_session_id.as_str().split_once(':') {
        let p = prefix.trim();
        if !p.is_empty() && p != "zj" {
            return p;
        }
    }
    LOCAL_HOST_ID
}

pub(crate) fn compute_thread_key(
    scope: crate::config::ThreadScope,
    host_id: &str,
    pane: Option<&PaneId>,
    tmux_target: Option<&str>,
    session_id: &SessionId,
) -> String {
    let clean_host = {
        let h = host_id.trim();
        if h.is_empty() {
            LOCAL_HOST_ID
        } else {
            h
        }
    };
    let strip_prefix =
        |s: &str| -> String { starfane_tmux::split_host_prefix(s.trim()).1.to_string() };
    match scope {
        crate::config::ThreadScope::Pane => {
            if let Some(p) = pane
                .map(|x| strip_prefix(x.as_str()))
                .filter(|s| !s.is_empty())
            {
                format!("pane:{clean_host}:{p}")
            } else {
                format!("sess:{session_id}")
            }
        }
        crate::config::ThreadScope::Window => {
            if let Some(t) = tmux_target.map(strip_prefix).filter(|s| !s.is_empty()) {
                let win = t.rsplit_once('.').map(|(w, _)| w).unwrap_or(&t);
                format!("win:{clean_host}:{win}")
            } else if let Some(p) = pane
                .map(|x| strip_prefix(x.as_str()))
                .filter(|s| !s.is_empty())
            {
                format!("pane:{clean_host}:{p}")
            } else {
                format!("sess:{session_id}")
            }
        }
        crate::config::ThreadScope::Session => format!("sess:{session_id}"),
    }
}

fn session_reply_target_from_state(
    st: &state::State,
    s: &SessionRecord,
) -> crate::notice::SessionReplyTarget {
    let host_id = s.effective_host_id().to_string();
    let hid = HostId::new(&host_id);
    let host_display = st
        .host_display_names
        .get(&hid)
        .cloned()
        .or_else(|| st.hosts.get(&hid).map(|h| h.display_name.clone()))
        .or_else(|| s.host_display_name.clone())
        .filter(|n| !n.trim().is_empty() && !n.trim().eq_ignore_ascii_case("local"))
        .unwrap_or_else(|| host_id.clone());
    crate::notice::SessionReplyTarget {
        session_id: s.session_id.clone(),
        pane_id: s.pane.clone(),
        tmux_label: s.tmux_label.clone().or_else(|| s.tmux_target.clone()),
        agent: s.agent,
        host_id: Some(host_id),
        host_display_name: Some(host_display),
        cwd: s.git_root.clone().or_else(|| s.cwd.clone()),
        model: s.model.clone(),
        tmux_target: s.tmux_target.clone(),
        state_label: Some(session_state_zh(s.state).to_string()),
    }
}

/// Lock helper: a poisoned mutex means a panic happened while mutating state;
/// keep serving with the inner data rather than taking the daemon down.
pub(crate) fn session_tmux_session_name(s: &SessionRecord) -> Option<String> {
    s.tmux_target
        .as_deref()
        .and_then(|t| t.split(':').next())
        .or_else(|| {
            s.tmux_label
                .as_deref()
                .and_then(|l| l.split_once(':').map(|(head, _)| head))
        })
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_string)
}

pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

fn map_sync_exec_err(msg: String) -> ApiError {
    let lower = msg.to_ascii_lowercase();
    if lower.contains("mutagen binary not found")
        || lower.contains("failed to spawn mutagen")
        || lower.contains("timed out")
    {
        ApiError::new(ErrorCode::Unavailable, msg)
    } else {
        ApiError::bad_request(msg)
    }
}

pub(crate) fn detect_local_available_agents(cfg: &crate::config::StarfaneConfig) -> Vec<AgentKind> {
    let env = starfane_adapters::DoctorEnv::capture();
    let mut avail = Vec::new();
    for ag in [
        AgentKind::Claude,
        AgentKind::Codex,
        AgentKind::Agy,
        AgentKind::Dsh,
    ] {
        let configured = cfg.agent_bin(ag);
        if starfane_adapters::resolve_configured_agent_bin(ag, &configured, &env).is_some() {
            avail.push(ag);
        }
    }
    avail
}

impl Core {
    /// Build a core (loads the snapshot if present).
    pub fn new(cfg: &DaemonConfig) -> Result<Core, DaemonError> {
        Self::new_with_config_path(cfg, None)
    }

    /// Build a core with an explicit `starfane.toml` path for runtime host config persistence.
    pub fn new_with_config_path(
        cfg: &DaemonConfig,
        config_path: Option<PathBuf>,
    ) -> Result<Core, DaemonError> {
        let config_path = config_path.unwrap_or_else(|| cfg.state_dir.join("starfane.toml"));
        let store = Store::new(cfg.state_dir.clone());
        store.ensure_dirs()?;
        let mut state: State = match store.load_state() {
            Ok(Some(s)) => s,
            Ok(None) => State::default(),
            Err(e) if store.snapshot_path().exists() && store.load_snapshot::<State>().is_err() => {
                // Keep the corrupt legacy file for inspection and start fresh.
                let bad = store.snapshot_path().with_extension("corrupt.json");
                log::error!("snapshot unreadable ({e}); moved to {}", bad.display());
                std::fs::rename(store.snapshot_path(), &bad)?;
                State::default()
            }
            Err(e) => return Err(e.into()),
        };
        if let Err(e) = store.migrate_legacy_audit_if_needed() {
            log::warn!("legacy audit migration skipped: {e}");
        }
        if let Err(e) =
            store.migrate_legacy_tmux_backups_if_needed(cfg.config.tmux.backup.max_snapshots)
        {
            log::warn!("legacy tmux backup migration skipped: {e}");
        }
        let startup_now = id::now_ms();
        // Purge legacy Codex memory/suggestion probes and expired non-pipeline Ended sessions.
        let mut purged_any = state.prune_stale_sessions(startup_now) > 0;
        // Retire non-Ended CwdMatch hijackers when an exact live owner holds the same pane or >1h stale.
        let exact_claimed_panes: std::collections::HashSet<PaneId> = state
            .sessions
            .values()
            .filter(|s| {
                !s.is_subagent
                    && !s.discovered_only
                    && s.state != SessionState::Ended
                    && state::is_exact_pane_resolution(s.pane_resolution)
            })
            .filter_map(|s| s.pane.clone())
            .collect();
        for s in state.sessions.values_mut() {
            if !s.is_subagent
                && !s.discovered_only
                && s.state != SessionState::Ended
                && s.pane_resolution == PaneResolution::CwdMatch
            {
                let stolen_pane = s
                    .pane
                    .as_ref()
                    .is_some_and(|p| exact_claimed_panes.contains(p));
                let stale_orphan = startup_now.saturating_sub(s.last_event_ms) > 3_600_000;
                if stolen_pane || stale_orphan {
                    s.state = SessionState::Ended;
                    state::clear_tmux_binding(s);
                    s.state_since_ms = startup_now;
                    purged_any = true;
                }
            }
        }
        if state.sanitize_orphan_tmux_metadata() {
            purged_any = true;
        }
        if state.dedup_split_sessions() {
            purged_any = true;
        }
        if state.cleanup_stale_message_inbox() {
            purged_any = true;
        }
        if state.migrate_legacy_feishu_mute(startup_now) {
            purged_any = true;
        }
        if state.prune_expired_mutes(startup_now) {
            purged_any = true;
        }
        if prune_feishu_unread_for_state(&mut state) {
            purged_any = true;
        }
        let (events, _) = broadcast::channel(EVENT_CHANNEL);
        let (notice_tx, notice_rx) = mpsc::unbounded_channel();
        let (im_notice_tx, _) = broadcast::channel(128);
        let tmux = starfane_tmux::Tmux::new(
            PathBuf::from(cfg.config.tmux_bin()),
            cfg.config.tmux_socket(),
        )
        .with_custom_agents(cfg.config.custom_process_matchers());
        let mux = LocalMuxPool::new(
            tmux.clone(),
            PathBuf::from(cfg.config.zellij_bin()),
            cfg.config.zellij.enabled,
        );
        let access_gate = AccessGate::from_config(&cfg.config.web);
        let notify_router = NotifyRouter::from_config(&cfg.config);
        let doc_registry = Arc::new(linked_docs::DocMatcherRegistry::from_config(
            &cfg.config.docs,
        ));
        let mut doc_resolvers: Vec<Arc<dyn linked_docs::DocTitleResolver>> = Vec::new();
        if let Some((lark_cli, profile)) = cfg.config.effective_feishu_doc_resolver() {
            doc_resolvers.push(Arc::new(linked_docs::FeishuLarkCliResolver {
                lark_cli,
                profile,
            }));
        }
        let doc_title_cache = Arc::new(linked_docs::DocTitleCache::default());
        let transcript_index = Arc::new({
            let tc = transcript::TranscriptIndexCache::default();
            tc.set_doc_registry(Arc::clone(&doc_registry));
            tc
        });
        let usage_ledger = Mutex::new(usage::UsageLedger::load_from_store(&store));
        let sse_subscribers = Arc::new(AtomicUsize::new(0));
        let sse_wake = Arc::new(Notify::new());
        let shared_remote_mirror = Arc::new(crate::remote_mirror::RemoteTranscriptMirror::new(
            cfg.state_dir.clone(),
        ));
        let remote_nodes = build_remote_providers_with_shared_mirror(
            &cfg.config.nodes,
            &cfg.state_dir,
            Arc::clone(&shared_remote_mirror),
            transcript_index.clone(),
            Some((Arc::clone(&sse_subscribers), Arc::clone(&sse_wake))),
        );
        let remote_wake: HashMap<HostId, Arc<Notify>> = remote_nodes
            .keys()
            .map(|hid| (hid.clone(), Arc::new(Notify::new())))
            .collect();

        // Seed runtime host registry (local node ID stays `"local"`, displayed via real hostname / user alias).
        let local_id = HostId::new(LOCAL_HOST_ID);
        if state
            .host_display_names
            .get(&local_id)
            .is_some_and(|v| v.trim().eq_ignore_ascii_case("local") || v.trim().is_empty())
        {
            state.host_display_names.remove(&local_id);
        }
        let local_display = state
            .host_display_names
            .get(&local_id)
            .map(|s| s.trim())
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("local"))
            .map(str::to_string)
            .unwrap_or_else(|| {
                let d = cfg.config.node.display_name.trim();
                if !d.is_empty() && !d.eq_ignore_ascii_case("local") {
                    d.to_string()
                } else {
                    crate::config::detect_local_host_display_name()
                }
            });
        for s in state.sessions.values_mut() {
            if s.effective_host_id() == LOCAL_HOST_ID
                && s.host_display_name
                    .as_deref()
                    .is_none_or(|v| v.trim().is_empty() || v.trim().eq_ignore_ascii_case("local"))
            {
                s.host_display_name = Some(local_display.clone());
            }
        }
        let local_available_agents = detect_local_available_agents(&cfg.config);
        state.hosts.insert(
            local_id.clone(),
            HostRecord {
                id: local_id,
                display_name: local_display,
                kind: HostKind::Local,
                status: HostStatus::Online,
                active_endpoint: None,
                last_seen_ms: Some(startup_now),
                error: None,
                session_count: 0,
                rtt_ms: None,
                sync_ms: None,
                next_retry_ms: None,
                retry_paused: false,
                has_ssh_target: false,
                auto_suspend_idle_mins: {
                    let m = cfg.config.effective_auto_suspend_idle_mins(LOCAL_HOST_ID);
                    (m > 0).then_some(m)
                },
                available_agents: local_available_agents,
            },
        );
        for (hid, provider) in &remote_nodes {
            let display = state
                .host_display_names
                .get(hid)
                .cloned()
                .unwrap_or_else(|| provider.default_display_name().to_string());
            let kind = provider.kind();
            let auto_suspend_idle_mins = match kind {
                HostKind::Local | HostKind::Ssh => {
                    let m = cfg.config.effective_auto_suspend_idle_mins(hid.as_str());
                    (m > 0).then_some(m)
                }
                HostKind::Peer => None,
            };
            state.hosts.insert(
                hid.clone(),
                HostRecord {
                    id: hid.clone(),
                    display_name: display,
                    kind,
                    status: HostStatus::Offline,
                    active_endpoint: None,
                    last_seen_ms: None,
                    error: None,
                    session_count: 0,
                    rtt_ms: None,
                    sync_ms: None,
                    next_retry_ms: None,
                    retry_paused: false,
                    has_ssh_target: cfg.config.host_has_ssh_target(hid.as_str()),
                    auto_suspend_idle_mins,
                    available_agents: Vec::new(),
                },
            );
        }

        let feishu_diag = Arc::new(crate::feishu_diag::FeishuDiagnosticsTracker::new());
        feishu_diag.set_enabled(cfg.config.feishu.enabled);
        let web_token = load_or_create_web_token(&cfg.state_dir);
        let initial_mem_active = store
            .db()
            .ok()
            .and_then(|d| d.memory_stats().ok())
            .map(|s| s.active)
            .unwrap_or(0);
        let memory_sync = Mutex::new(memory::MemorySyncRuntime::new(
            &cfg.config.memory,
            initial_mem_active,
        ));
        Ok(Core {
            inner: Arc::new(Inner {
                cfg: cfg.config.clone(),
                config_path,
                state_dir: cfg.state_dir.clone(),
                web_dir: cfg.web_dir.clone(),
                started_ms: id::now_ms(),
                web_token,
                state: Mutex::new(state),
                events,
                replay: Mutex::new(VecDeque::with_capacity(SSE_REPLAY_CAPACITY)),
                seq: AtomicU64::new(0),
                sse_subscribers,
                sse_wake,
                notice_tx,
                notice_rx: Mutex::new(Some(notice_rx)),
                im_notice_tx,
                feishu: RwLock::new(None),
                feishu_diag,
                tmux,
                mux,
                access_gate,
                notify_router,
                shared_remote_mirror,
                node_configs: RwLock::new(cfg.config.nodes.clone()),
                remote_nodes: RwLock::new(remote_nodes),
                remote_wake: RwLock::new(remote_wake),
                remote_cancel: RwLock::new(HashMap::new()),
                supervisors_started: AtomicBool::new(false),
                store,
                acks: Mutex::new(HashMap::new()),
                dirty: AtomicBool::new(purged_any),
                snapshot_in_flight: AtomicBool::new(false),
                shutdown: Notify::new(),
                shutdown_tx: watch::channel(false).0,
                startup_restore_done: AtomicBool::new(false),
                last_attention: Mutex::new(Vec::new()),
                model_catalog: Mutex::new(None),
                model_catalog_lock: tokio::sync::Mutex::new(()),
                model_catalog_refreshing: AtomicBool::new(false),
                remote_model_catalogs: Mutex::new(HashMap::new()),
                slash_cache: Mutex::new(slash::SlashCache::default()),
                remote_slash_cache: Mutex::new(HashMap::new()),
                telemetry: Mutex::new(TelemetryCaches::default()),
                transcript_index,
                doc_registry,
                doc_resolvers,
                doc_title_cache,
                recovery: Mutex::new(recovery::RecoveryTracker::default()),
                idle_poke: Mutex::new(delivery::IdlePokeTracker::default()),
                discovery_cache: Mutex::new(discover::DiscoveryScanCache::default()),
                usage_ledger,
                quota: Arc::new(quota::QuotaManager::new()),
                sync_client: crate::sync::MutagenClient::new(cfg.config.effective_sync_config()),
                migrations: Mutex::new(HashMap::new()),
                remote_auto_restored: Mutex::new(HashSet::new()),
                memory_sync,
                skills_cache: Mutex::new(skills::SkillsCache::default()),
                pairing: pairing::PairingService::new(),
                ports_cache: Mutex::new(ports::PortsCache::default()),
                capture_cache: Mutex::new(CaptureCache::default()),
                disk_guard: Mutex::new(disk_guard::DiskGuardState::default()),
                agent_upgrades: Mutex::new(agent_upgrade::AgentUpgradeState::default()),
                event_batch_tx: OnceLock::new(),
            }),
        })
    }

    // ------------------------------------------------------------------
    // Public surface (web / lark / uds)
    // ------------------------------------------------------------------

    pub fn config(&self) -> &StarfaneConfig {
        &self.inner.cfg
    }
    pub fn config_path(&self) -> &Path {
        &self.inner.config_path
    }
    pub(crate) fn read_rw<T>(lock: &RwLock<T>) -> std::sync::RwLockReadGuard<'_, T> {
        lock.read().unwrap_or_else(|p| p.into_inner())
    }
    pub(crate) fn write_rw<T>(lock: &RwLock<T>) -> std::sync::RwLockWriteGuard<'_, T> {
        lock.write().unwrap_or_else(|p| p.into_inner())
    }
    pub(crate) fn remote_node(&self, hid: &HostId) -> Option<Arc<dyn NodeProvider>> {
        Self::read_rw(&self.inner.remote_nodes).get(hid).cloned()
    }
    pub(crate) fn has_remote_provider(&self, hid: &HostId) -> bool {
        Self::read_rw(&self.inner.remote_nodes).contains_key(hid)
    }
    pub(crate) fn remote_nodes_empty(&self) -> bool {
        Self::read_rw(&self.inner.remote_nodes).is_empty()
    }
    pub(crate) fn remote_host_ids(&self) -> Vec<HostId> {
        Self::read_rw(&self.inner.remote_nodes)
            .keys()
            .cloned()
            .collect()
    }
    pub(crate) fn remote_nodes_snapshot(&self) -> Vec<(HostId, Arc<dyn NodeProvider>)> {
        Self::read_rw(&self.inner.remote_nodes)
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }
    pub(crate) fn remote_wake_for(&self, hid: &HostId) -> Option<Arc<Notify>> {
        Self::read_rw(&self.inner.remote_wake).get(hid).cloned()
    }
    pub(crate) fn node_configs_snapshot(&self) -> Vec<crate::config::NodeConfig> {
        Self::read_rw(&self.inner.node_configs).clone()
    }
    pub(crate) fn node_config_for(&self, host_id: &str) -> Option<crate::config::NodeConfig> {
        let trimmed = host_id.trim();
        Self::read_rw(&self.inner.node_configs)
            .iter()
            .find(|n| n.id.trim() == trimmed)
            .cloned()
    }
    pub(crate) fn cfg_with_current_nodes(&self) -> StarfaneConfig {
        let mut cfg = self.inner.cfg.clone();
        cfg.nodes = self.node_configs_snapshot();
        cfg
    }
    pub(crate) fn effective_auto_suspend_idle_mins(&self, host_id: &str) -> u64 {
        let trimmed = host_id.trim();
        if trimmed.is_empty() || trimmed == LOCAL_HOST_ID {
            return self.inner.cfg.discovery.auto_suspend_idle_mins;
        }
        if let Some(node) = self.node_config_for(trimmed) {
            return node
                .auto_suspend_idle_mins
                .unwrap_or(self.inner.cfg.discovery.auto_suspend_idle_mins);
        }
        self.inner.cfg.discovery.auto_suspend_idle_mins
    }
    pub(crate) fn host_has_ssh_target(&self, host_id: &str) -> bool {
        let trimmed = host_id.trim();
        if trimmed.is_empty() || trimmed == LOCAL_HOST_ID {
            return false;
        }
        self.node_config_for(trimmed).is_some_and(|n| {
            n.kind == crate::config::NodeKindConfig::Ssh || !n.ssh_target.trim().is_empty()
        })
    }
    pub fn access_gate(&self) -> &AccessGate {
        &self.inner.access_gate
    }
    pub fn pairing(&self) -> &pairing::PairingService {
        &self.inner.pairing
    }
    pub(crate) fn subscribe_im_notices(&self) -> broadcast::Receiver<crate::im::ImOutboundNotice> {
        self.inner.im_notice_tx.subscribe()
    }

    pub fn notify_router(&self) -> &NotifyRouter {
        &self.inner.notify_router
    }
    pub fn started_ms(&self) -> u64 {
        self.inner.started_ms
    }
    pub fn web_token(&self) -> &str {
        &self.inner.web_token
    }
    pub fn web_dir(&self) -> Option<&Path> {
        self.inner.web_dir.as_deref()
    }
    pub fn state_dir(&self) -> &Path {
        &self.inner.state_dir
    }

    /// Local `<state_dir>/inputs` staging directory (shared with `core::uploads`).
    pub fn inputs_dir(&self) -> PathBuf {
        self.state_dir().join("inputs")
    }

    /// Thread-safe Feishu consumer health and delivery diagnostics tracker.
    pub fn feishu_diagnostics(&self) -> Arc<crate::feishu_diag::FeishuDiagnosticsTracker> {
        self.inner.feishu_diag.clone()
    }

    /// Stage inbound local files for `session_id`: returns direct UTF-8 paths for `local`
    /// sessions, or delegates to the remote host's `NodeProvider::stage_input_files`.
    pub async fn stage_input_files_for_session(
        &self,
        session_id: &SessionId,
        files: &[(String, PathBuf)],
    ) -> Result<HashMap<PathBuf, String>, ApiError> {
        let host_id = {
            let st = lock(&self.inner.state);
            let s = st
                .sessions
                .get(session_id)
                .ok_or_else(|| ApiError::not_found(format!("session {session_id}")))?;
            s.effective_host_id().to_string()
        };
        if host_id == LOCAL_HOST_ID {
            let mut mapped = HashMap::with_capacity(files.len());
            for (_, local_path) in files {
                let path_str = local_path.to_str().ok_or_else(|| {
                    ApiError::bad_request(format!(
                        "input file path is not valid UTF-8: {}",
                        local_path.display()
                    ))
                })?;
                mapped.insert(local_path.clone(), path_str.to_string());
            }
            return Ok(mapped);
        }
        let hid = HostId::new(host_id);
        let provider = self
            .remote_node(&hid)
            .ok_or_else(|| ApiError::not_found(format!("unknown remote host {hid}")))?;
        provider.stage_input_files(files).await
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Arc<BroadcastEvent>> {
        self.inner.events.subscribe()
    }

    /// Buffered events with `seq > last_seq` (for `Last-Event-ID`).
    pub fn replay_since(&self, last_seq: u64) -> Vec<Arc<BroadcastEvent>> {
        lock(&self.inner.replay)
            .iter()
            .filter(|e| e.seq() > last_seq)
            .cloned()
            .collect()
    }

    pub(crate) fn register_sse_subscriber(&self) -> SseSubscriberGuard {
        let prev = self.inner.sse_subscribers.fetch_add(1, Ordering::AcqRel);
        if prev == 0 {
            self.inner.sse_wake.notify_waiters();
        }
        SseSubscriberGuard {
            count: Arc::clone(&self.inner.sse_subscribers),
        }
    }

    pub fn take_notice_rx(&self) -> Option<mpsc::UnboundedReceiver<Notice>> {
        lock(&self.inner.notice_rx).take()
    }

    pub fn set_feishu(&self, sender: Arc<dyn FeishuSender>) {
        match self.inner.feishu.write() {
            Ok(mut g) => *g = Some(sender),
            Err(p) => *p.into_inner() = Some(sender),
        }
    }

    pub fn record_feishu_message(
        &self,
        pipeline: Option<&PipelineId>,
        chat_id: &str,
        message_id: &str,
    ) {
        let Some(pid) = pipeline else { return };
        let updated = {
            let mut st = lock(&self.inner.state);
            st.insert_feishu_msg(message_id.to_string(), pid.clone());
            match st.pipelines.get_mut(pid) {
                Some(p) if p.feishu_thread.is_none() => {
                    p.feishu_thread = Some(FeishuThreadRef {
                        chat_id: chat_id.to_string(),
                        root_message_id: message_id.to_string(),
                    });
                    Some(p.clone())
                }
                _ => None,
            }
        };
        self.mark_dirty();
        if let Some(p) = updated {
            self.persist_pipeline(&p);
        }
    }

    /// Explicitly replace a pipeline's thread root after the previous root message was deleted.
    pub fn replace_feishu_thread(&self, pipeline: &PipelineId, chat_id: &str, message_id: &str) {
        let updated = {
            let mut st = lock(&self.inner.state);
            st.insert_feishu_msg(message_id.to_string(), pipeline.clone());
            match st.pipelines.get_mut(pipeline) {
                Some(p) => {
                    p.feishu_thread = Some(FeishuThreadRef {
                        chat_id: chat_id.to_string(),
                        root_message_id: message_id.to_string(),
                    });
                    Some(p.clone())
                }
                None => None,
            }
        };
        self.mark_dirty();
        if let Some(p) = updated {
            self.persist_pipeline(&p);
        }
    }

    pub fn feishu_thread(&self, pipeline: &PipelineId) -> Option<FeishuThreadRef> {
        lock(&self.inner.state)
            .pipelines
            .get(pipeline)
            .and_then(|p| p.feishu_thread.clone())
    }

    pub fn pipeline_for_message(&self, message_id: &str) -> Option<PipelineId> {
        let st = lock(&self.inner.state);
        st.feishu_msgs.get(message_id).cloned().or_else(|| {
            st.pipelines
                .values()
                .find(|p| {
                    p.feishu_thread
                        .as_ref()
                        .is_some_and(|t| t.root_message_id == message_id)
                })
                .map(|p| p.id.clone())
        })
    }

    /// Record a sent Feishu session-notification card `message_id` → session target (bounded to 512 entries).
    pub fn record_feishu_session_message(
        &self,
        message_id: &str,
        target: crate::notice::SessionReplyTarget,
    ) {
        const MAX_SESSION_MSGS: usize = 512;
        if message_id.trim().is_empty() {
            return;
        }
        {
            let mut st = lock(&self.inner.state);
            let mid = message_id.to_string();
            if !st.feishu_session_msgs.contains_key(&mid) {
                st.feishu_session_msg_order.push(mid.clone());
            }
            st.feishu_session_msgs.insert(mid, target);
            while st.feishu_session_msg_order.len() > MAX_SESSION_MSGS {
                let oldest = st.feishu_session_msg_order.remove(0);
                st.feishu_session_msgs.remove(&oldest);
            }
        }
        self.mark_dirty();
    }

    pub fn resolve_feishu_thread_target(
        &self,
        message_id: &str,
    ) -> Option<crate::notice::SessionReplyTarget> {
        let st = lock(&self.inner.state);
        let candidate = if let Some(hit) = st.feishu_session_msgs.get(message_id) {
            Some(hit.clone())
        } else if let Some(entry) = st
            .notifier_threads_by_ext
            .get(message_id)
            .and_then(|mk| st.notifier_threads.get(mk))
            .or_else(|| {
                if st.notifier_threads_by_ext.is_empty() && !st.notifier_threads.is_empty() {
                    st.notifier_threads.values().find(|e| {
                        e.root_message_id == message_id
                            || e.external_thread_id.as_deref() == Some(message_id)
                    })
                } else {
                    None
                }
            })
        {
            st.sessions
                .get(&entry.active_session_id)
                .map(|s| session_reply_target_from_state(&st, s))
                .or_else(|| {
                    Some(crate::notice::SessionReplyTarget::basic(
                        entry.active_session_id.clone(),
                        entry.pane_id.clone(),
                        None,
                        AgentKind::Agy,
                    ))
                })
        } else {
            let sid = st
                .feishu_session_threads
                .iter()
                .find(|(_, root)| root.as_str() == message_id)
                .map(|(sid, _)| sid.clone())?;
            st.sessions
                .get(&sid)
                .map(|s| session_reply_target_from_state(&st, s))
        }?;

        if let Some(pane) = candidate.pane_id.as_ref() {
            let stored_live = st
                .sessions
                .get(&candidate.session_id)
                .is_some_and(|s| s.state != SessionState::Ended);
            if !stored_live {
                if let Some(live_owner) = st
                    .sessions
                    .values()
                    .filter(|s| {
                        !s.is_subagent
                            && s.state != SessionState::Ended
                            && s.pane.as_ref() == Some(pane)
                    })
                    .max_by_key(|s| (!s.discovered_only, s.last_event_ms))
                {
                    return Some(session_reply_target_from_state(&st, live_owner));
                }
            } else if let Some(live) = st.sessions.get(&candidate.session_id) {
                return Some(session_reply_target_from_state(&st, live));
            }
        } else if let Some(live) = st.sessions.get(&candidate.session_id) {
            return Some(session_reply_target_from_state(&st, live));
        }
        Some(candidate)
    }

    pub fn session_for_feishu_message(
        &self,
        message_id: &str,
    ) -> Option<crate::notice::SessionReplyTarget> {
        self.resolve_feishu_thread_target(message_id)
    }

    /// Return the root Feishu `message_id` for a session's continuous thread, if one exists.
    pub fn feishu_session_thread(&self, sid: &SessionId) -> Option<String> {
        lock(&self.inner.state)
            .feishu_session_threads
            .get(sid)
            .cloned()
    }

    /// Record or update the root Feishu `message_id` for a session's continuous thread (bounded to 512).
    pub fn record_feishu_session_thread(&self, sid: &SessionId, root_message_id: &str) {
        const MAX_SESSION_THREADS: usize = 512;
        if root_message_id.trim().is_empty() {
            return;
        }
        {
            let mut st = lock(&self.inner.state);
            let mid = root_message_id.to_string();
            if !st.feishu_session_threads.contains_key(sid) {
                st.feishu_session_thread_order.push(sid.clone());
            }
            st.feishu_session_threads.insert(sid.clone(), mid);
            while st.feishu_session_thread_order.len() > MAX_SESSION_THREADS {
                let oldest = st.feishu_session_thread_order.remove(0);
                st.feishu_session_threads.remove(&oldest);
            }
        }
        self.mark_dirty();
    }

    #[cfg(test)]
    pub(crate) fn notifier_thread(
        &self,
        notifier_id: &str,
        thread_key: &str,
    ) -> Option<state::NotifierThreadEntry> {
        self.lookup_notifier_thread(notifier_id, thread_key)
    }

    pub(crate) fn lookup_notifier_thread(
        &self,
        notifier_id: &str,
        thread_key: &str,
    ) -> Option<state::NotifierThreadEntry> {
        let key = format!("{notifier_id}|{thread_key}");
        lock(&self.inner.state).notifier_threads.get(&key).cloned()
    }

    pub(crate) fn find_notifier_thread_by_external_id(
        &self,
        notifier_id: &str,
        external_thread_id: &str,
    ) -> Option<state::NotifierThreadEntry> {
        let st = lock(&self.inner.state);
        st.notifier_threads
            .values()
            .filter(|e| {
                e.notifier_id == notifier_id
                    && (e.external_thread_id.as_deref() == Some(external_thread_id)
                        || e.root_message_id == external_thread_id)
            })
            .max_by_key(|e| e.updated_ms)
            .cloned()
    }

    pub(crate) fn resolve_session_reply_target_by_id(
        &self,
        sid: &SessionId,
    ) -> Option<crate::notice::SessionReplyTarget> {
        let st = lock(&self.inner.state);
        st.sessions
            .get(sid)
            .map(|s| session_reply_target_from_state(&st, s))
    }

    pub(crate) fn find_session_reply_target(
        &self,
        query: &str,
    ) -> Option<(crate::notice::SessionReplyTarget, Option<String>)> {
        let q = query.trim();
        if q.is_empty() {
            return None;
        }
        let st = lock(&self.inner.state);
        let found = st
            .sessions
            .get(&SessionId::new(q))
            .filter(|s| !s.is_subagent)
            .or_else(|| {
                let stripped = q.strip_prefix("s:").unwrap_or(q);
                st.sessions
                    .get(&SessionId::new(stripped))
                    .filter(|s| !s.is_subagent)
            })
            .or_else(|| {
                st.sessions
                    .values()
                    .filter(|s| {
                        !s.is_subagent
                            && s.state != SessionState::Ended
                            && (s.pane.as_ref().is_some_and(|p| p.as_str() == q)
                                || s.tmux_target.as_deref() == Some(q)
                                || s.tmux_label.as_deref() == Some(q)
                                || s.session_id.as_str().contains(q))
                    })
                    .max_by_key(|s| (!s.discovered_only, s.last_event_ms))
            })?;
        let tmux_sess = session_tmux_session_name(found);
        Some((session_reply_target_from_state(&st, found), tmux_sess))
    }

    pub(crate) async fn test_im_notifier(
        &self,
        notifier_id: &str,
        text: &str,
    ) -> Result<String, ApiError> {
        let nc = self
            .inner
            .cfg
            .notifiers
            .iter()
            .find(|n| n.enabled && n.interactive && n.id.trim() == notifier_id.trim())
            .cloned()
            .ok_or_else(|| {
                ApiError::not_found(format!("unknown interactive notifier {notifier_id}"))
            })?;
        crate::im::send_test_for_config(&nc, text).await
    }

    pub(crate) fn bind_session_to_im(
        &self,
        notifier_id: &str,
        query: &str,
    ) -> Result<crate::notice::SessionReplyTarget, ApiError> {
        let nid = notifier_id.trim();
        if !self
            .inner
            .cfg
            .notifiers
            .iter()
            .any(|n| n.enabled && n.interactive && n.id.trim() == nid)
        {
            return Err(ApiError::not_found(format!(
                "unknown interactive notifier {notifier_id}"
            )));
        }
        let (target, tmux_session) = self
            .find_session_reply_target(query)
            .ok_or_else(|| ApiError::not_found(format!("session or pane {query:?} not found")))?;
        let notice = Notice {
            key: format!("im-bind-{}-{}", nid, target.session_id),
            kind: NoticeKind::Progress,
            title: format!("Bound {} ({})", target.agent, target.session_id),
            body_md: "Session attached for bidirectional IM control.".into(),
            pipeline_id: None,
            session_id: Some(target.session_id.clone()),
            review_id: None,
            actions: Vec::new(),
            binding_form: Vec::new(),
            reply_session: Some(target.clone()),
            target_chat_override: None,
            interactive_prompt: None,
        };
        let _ = self.inner.im_notice_tx.send(crate::im::ImOutboundNotice {
            targets: vec![nid.to_string()],
            notice,
            tmux_session,
            force_deliver: true,
        });
        Ok(target)
    }

    pub(crate) fn upsert_notifier_thread(&self, entry: state::NotifierThreadEntry) {
        let map_key = format!("{}|{}", entry.notifier_id, entry.thread_key);
        lock(&self.inner.state).upsert_notifier_thread_entry(map_key, entry);
        self.mark_dirty();
    }

    pub(crate) fn remove_notifier_thread(&self, notifier_id: &str, thread_key: &str) {
        let map_key = format!("{notifier_id}|{thread_key}");
        let removed = lock(&self.inner.state)
            .remove_notifier_thread_entry(&map_key)
            .is_some();
        if removed {
            self.mark_dirty();
        }
    }

    pub(crate) fn session_resume_id(&self, session_id: &SessionId) -> Option<String> {
        let st = lock(&self.inner.state);
        let s = st.sessions.get(session_id)?;
        let raw = s
            .resume_id
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_string)
            .or_else(|| metrics::canonical_external_session_id(s))
            .or_else(|| {
                s.transcript_path.as_deref().and_then(|p| {
                    metrics::extract_session_id_from_transcript_path(s.agent, Path::new(p))
                })
            })?;
        let host = s.effective_host_id();
        let stripped = strip_host_colon_prefix(&raw, host);
        if stripped.is_empty() || stripped.starts_with("tmux-") || stripped.starts_with("zj:") {
            None
        } else {
            Some(stripped.to_string())
        }
    }

    pub(crate) fn find_or_migrate_notifier_thread(
        &self,
        notifier_id: &str,
        thread_key: &str,
        host_id: &str,
        tmux_target: Option<&str>,
        session_id: &SessionId,
        resume_id: Option<&str>,
    ) -> Option<state::NotifierThreadEntry> {
        let clean_host = {
            let t = host_id.trim();
            if t.is_empty() {
                LOCAL_HOST_ID
            } else {
                t
            }
        };
        let exact_key = format!("{notifier_id}|{thread_key}");
        let clean_target = tmux_target.and_then(|t| {
            let s = strip_host_colon_prefix(t, clean_host);
            (!s.is_empty()).then(|| s.to_string())
        });
        let clean_resume = resume_id.and_then(|r| {
            let s = strip_host_colon_prefix(r, clean_host);
            if s.is_empty() || s.starts_with("tmux-") || s.starts_with("zj:") {
                None
            } else {
                Some(s.to_string())
            }
        });
        let incoming_sid = {
            let s = strip_host_colon_prefix(session_id.as_str(), clean_host);
            if s.is_empty() || s.starts_with("tmux-") || s.starts_with("zj:") {
                None
            } else {
                Some(s)
            }
        };

        let migrated_entry = {
            let mut st = lock(&self.inner.state);
            if let Some(hit) = st.notifier_threads.get(&exact_key).cloned() {
                return Some(hit);
            }

            let by_id = st
                .notifier_threads
                .iter()
                .filter(|(_, e)| {
                    e.notifier_id == notifier_id && notifier_entry_host_id(e) == clean_host
                })
                .filter(|(_, e)| {
                    let e_res = e
                        .resume_id
                        .as_deref()
                        .map(|r| strip_host_colon_prefix(r, clean_host))
                        .filter(|s| {
                            !s.is_empty() && !s.starts_with("tmux-") && !s.starts_with("zj:")
                        });
                    let e_sid = Some(strip_host_colon_prefix(
                        e.active_session_id.as_str(),
                        clean_host,
                    ))
                    .filter(|s| !s.is_empty() && !s.starts_with("tmux-") && !s.starts_with("zj:"));
                    let matches_id = |cand: &str| e_res == Some(cand) || e_sid == Some(cand);
                    clean_resume.as_deref().is_some_and(matches_id)
                        || incoming_sid.is_some_and(matches_id)
                })
                .max_by_key(|(_, e)| e.updated_ms)
                .map(|(k, _)| k.clone());

            let old_map_key = by_id.or_else(|| {
                let target = clean_target.as_deref()?;
                st.notifier_threads
                    .iter()
                    .filter(|(_, e)| {
                        e.notifier_id == notifier_id && notifier_entry_host_id(e) == clean_host
                    })
                    .filter(|(_, e)| {
                        e.tmux_target
                            .as_deref()
                            .map(|t| strip_host_colon_prefix(t, clean_host))
                            .is_some_and(|t| !t.is_empty() && t == target)
                    })
                    .max_by_key(|(_, e)| e.updated_ms)
                    .map(|(k, _)| k.clone())
            })?;

            let mut entry = st.remove_notifier_thread_entry(&old_map_key)?;

            let migrated_pane_id = st
                .sessions
                .get(session_id)
                .and_then(|s| s.pane.clone())
                .or_else(|| {
                    let rest = thread_key.strip_prefix("pane:")?;
                    let (h, p) = rest.split_once(':')?;
                    if p.is_empty() {
                        return None;
                    }
                    if h == LOCAL_HOST_ID || h.is_empty() {
                        Some(PaneId::new(p))
                    } else {
                        Some(PaneId::new(format!("{h}:{p}")))
                    }
                });

            entry.thread_key = thread_key.to_string();
            entry.active_session_id = session_id.clone();
            if let Some(p) = migrated_pane_id {
                entry.pane_id = Some(p);
            }
            if let Some(tt) = clean_target {
                entry.tmux_target = Some(tt);
            }
            if let Some(rid) = clean_resume {
                entry.resume_id = Some(rid);
            }
            entry.updated_ms = id::now_ms();

            st.upsert_notifier_thread_entry(exact_key, entry.clone());
            entry
        };
        self.mark_dirty();
        Some(migrated_entry)
    }

    pub(crate) fn feishu_p2p_fallback(&self) -> Option<state::FeishuP2pFallbackBinding> {
        lock(&self.inner.state).feishu_p2p_fallback.clone()
    }

    pub(crate) fn set_feishu_p2p_fallback(&self, binding: state::FeishuP2pFallbackBinding) {
        lock(&self.inner.state).feishu_p2p_fallback = Some(binding);
        self.mark_dirty();
    }

    pub(crate) fn is_p2p_fallback_session(&self, s: &SessionRecord) -> bool {
        lock(&self.inner.state).is_p2p_fallback_session(s)
    }

    pub(crate) fn is_session_auto_spawned(&self, s: &SessionRecord) -> bool {
        lock(&self.inner.state).is_session_auto_spawned(s)
    }

    /// Mark a session/pane as awaiting a Feishu round-trip reply so its next `TurnComplete`
    /// bypasses `cooldown_secs` and `away_digest_after_secs` and delivers immediately.
    pub fn mark_feishu_reply_waiter(
        &self,
        session_id: Option<&SessionId>,
        pane_id: Option<&PaneId>,
    ) {
        const FEISHU_REPLY_WAITER_TTL_MS: u64 = 30 * 60 * 1000;
        let now = id::now_ms();
        let deadline = now + FEISHU_REPLY_WAITER_TTL_MS;
        let mut st = lock(&self.inner.state);
        if st.feishu_reply_waiters.len() > 128 {
            st.feishu_reply_waiters.retain(|_, exp| *exp > now);
        }
        if let Some(sid) = session_id {
            if !sid.as_str().trim().is_empty() {
                st.feishu_reply_waiters
                    .insert(format!("s:{}", sid.as_str().trim()), deadline);
            }
        }
        if let Some(pane) = pane_id {
            if !pane.as_str().trim().is_empty() {
                st.feishu_reply_waiters
                    .insert(format!("p:{}", pane.as_str().trim()), deadline);
            }
        }
    }

    pub(crate) fn has_feishu_reply_waiter(&self, s: &SessionRecord) -> bool {
        let now = id::now_ms();
        let st = lock(&self.inner.state);
        let s_key = format!("s:{}", s.session_id.as_str());
        if st
            .feishu_reply_waiters
            .get(&s_key)
            .is_some_and(|&d| d > now)
        {
            return true;
        }
        s.pane.as_ref().is_some_and(|p| {
            let p_key = format!("p:{}", p.as_str());
            st.feishu_reply_waiters
                .get(&p_key)
                .is_some_and(|&d| d > now)
        })
    }

    pub(crate) fn take_feishu_reply_waiter(&self, s: &SessionRecord) -> bool {
        let now = id::now_ms();
        let mut st = lock(&self.inner.state);
        st.feishu_reply_waiters.retain(|_, exp| *exp > now);
        let s_key = format!("s:{}", s.session_id.as_str());
        let mut hit = st.feishu_reply_waiters.remove(&s_key).is_some();
        if let Some(pane) = &s.pane {
            let p_key = format!("p:{}", pane.as_str());
            if st.feishu_reply_waiters.remove(&p_key).is_some() {
                hit = true;
            }
        }
        hit
    }

    pub(crate) fn host_display_name_for(&self, host_id: &str) -> String {
        let hid = HostId::new(host_id);
        let st = lock(&self.inner.state);
        st.host_display_names
            .get(&hid)
            .cloned()
            .or_else(|| st.hosts.get(&hid).map(|h| h.display_name.clone()))
            .filter(|n| !n.trim().is_empty() && !n.trim().eq_ignore_ascii_case("local"))
            .unwrap_or_else(|| host_id.to_string())
    }

    /// Return curated native `/` commands + 60s-cached local skills + Starfane shortcuts.
    pub async fn slash_commands(
        &self,
        agent: Option<AgentKind>,
    ) -> Result<slash::SlashCommandsResponse, ApiError> {
        self.slash_commands_for_host(agent, None).await
    }

    /// Host-aware slash catalog (`host_id` None/`""`/`"local"` uses local skills; `Peer` fetches
    /// from the remote daemon with a 60s TTL cache; `Ssh`/offline/error falls back to built-ins).
    pub async fn slash_commands_for_host(
        &self,
        agent: Option<AgentKind>,
        host_id: Option<&str>,
    ) -> Result<slash::SlashCommandsResponse, ApiError> {
        let resolved_host = self.resolve_quota_host(host_id.unwrap_or(""))?;
        let is_en = self.inner.cfg.web.is_en();
        if resolved_host == LOCAL_HOST_ID {
            let core = self.clone();
            return tokio::task::spawn_blocking(move || {
                let home = slash::user_home_dir();
                let mut cache = lock(&core.inner.slash_cache);
                let scanned = cache.get_or_refresh(home.as_deref());
                slash::build_catalog(agent, scanned, is_en)
            })
            .await
            .map_err(|e| ApiError::internal(e.to_string()));
        }

        const REMOTE_SLASH_TTL: Duration = Duration::from_secs(60);
        let cache_key = (resolved_host.clone(), agent);
        if let Some((ts, cached)) = lock(&self.inner.remote_slash_cache).get(&cache_key) {
            if ts.elapsed() < REMOTE_SLASH_TTL {
                return Ok(cached.clone());
            }
        }
        let hid = HostId::new(&resolved_host);
        if let Some(provider) = self.remote_node(&hid) {
            if matches!(provider.kind(), HostKind::Peer | HostKind::Ssh)
                && provider.circuit_status() != HostStatus::Offline
            {
                match provider.fetch_slash_commands(agent).await {
                    Ok(resp) => {
                        lock(&self.inner.remote_slash_cache)
                            .insert(cache_key, (Instant::now(), resp.clone()));
                        return Ok(resp);
                    }
                    Err(e) => {
                        log::debug!(
                            "remote slash catalog fetch failed on host {resolved_host}: {}",
                            e.message
                        );
                    }
                }
            }
        }
        Ok(slash::build_catalog(agent, &BTreeMap::new(), is_en))
    }

    /// Cached model catalog for `GET /api/models` (computed once via `spawn_blocking`).
    pub async fn model_catalog(&self) -> Result<models::ModelCatalog, ApiError> {
        self.model_catalog_for_host(None).await
    }

    /// Host-aware model catalog (`local` uses 5-min TTL + instant config/models_cache.json
    /// mtime invalidation; `Peer` proxies `GET /api/models`; `Ssh` reads remote Codex & AGY
    /// catalogs with a 120s TTL; `force_refresh` bypasses caches; always merges live session models).
    pub async fn model_catalog_for_host(
        &self,
        host_id: Option<&str>,
    ) -> Result<models::ModelCatalog, ApiError> {
        self.model_catalog_for_host_with_refresh(host_id, false)
            .await
    }

    pub async fn model_catalog_for_host_with_refresh(
        &self,
        host_id: Option<&str>,
        force_refresh: bool,
    ) -> Result<models::ModelCatalog, ApiError> {
        self.model_catalog_for_host_with_status(host_id, force_refresh)
            .await
            .map(|(cat, _)| cat)
    }

    /// Returns `(catalog, refreshed_live)` where `refreshed_live` is `false` when falling back
    /// to the builtin catalog (e.g. Bridge host or unreachable remote node).
    pub(crate) async fn model_catalog_for_host_with_status(
        &self,
        host_id: Option<&str>,
        force_refresh: bool,
    ) -> Result<(models::ModelCatalog, bool), ApiError> {
        let resolved_host = self.resolve_quota_host(host_id.unwrap_or(""))?;
        let observed: Vec<(AgentKind, String)> = {
            let st = lock(&self.inner.state);
            st.sessions
                .values()
                .filter(|s| {
                    !s.is_subagent
                        && s.custom_agent.is_none()
                        && s.state != SessionState::Ended
                        && s.effective_host_id() == resolved_host
                })
                .filter_map(|s| s.model.as_deref().map(|m| (s.agent, m.to_string())))
                .collect()
        };

        if resolved_host == LOCAL_HOST_ID {
            // 15-min TTL + instant mtime fingerprint invalidation + Stale-While-Revalidate +
            // async singleflight lock so concurrent requests never stampede `agy models`.
            const LOCAL_MODEL_TTL: Duration = Duration::from_secs(900);
            const LOCAL_MODEL_FALLBACK_TTL: Duration = Duration::from_secs(60);
            let home_env = self.effective_home_dir();
            let agy_bin = self.inner.cfg.agent_bin(AgentKind::Agy);
            let cur_fp =
                models::local_model_catalog_fingerprint(home_env.as_deref(), Some(&agy_bin));
            if !force_refresh {
                let cached_hit = lock(&self.inner.model_catalog).as_ref().map(
                    |(ts, cached_fp, cached_cat, agy_live_ok)| {
                        let ttl = if *agy_live_ok {
                            LOCAL_MODEL_TTL
                        } else {
                            LOCAL_MODEL_FALLBACK_TTL
                        };
                        let is_fresh = ts.elapsed() < ttl && *cached_fp == cur_fp;
                        (cached_cat.clone(), is_fresh)
                    },
                );
                if let Some((mut cat, is_fresh)) = cached_hit {
                    if !is_fresh
                        && self
                            .inner
                            .model_catalog_refreshing
                            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                            .is_ok()
                    {
                        let bg = self.clone();
                        tokio::spawn(async move {
                            let _guard = bg.inner.model_catalog_lock.lock().await;
                            let bg_home = bg.effective_home_dir();
                            let bg_bin = bg.inner.cfg.agent_bin(AgentKind::Agy);
                            let bg_fp = models::local_model_catalog_fingerprint(
                                bg_home.as_deref(),
                                Some(&bg_bin),
                            );
                            let res = tokio::task::spawn_blocking(move || {
                                models::discover_model_catalog_with_status(&bg_bin)
                            })
                            .await;
                            if let Ok((new_cat, agy_live_ok)) = res {
                                *lock(&bg.inner.model_catalog) =
                                    Some((Instant::now(), bg_fp, new_cat, agy_live_ok));
                            }
                            bg.inner
                                .model_catalog_refreshing
                                .store(false, Ordering::Release);
                        });
                    }
                    models::merge_observed_session_models(&mut cat, &observed);
                    return Ok((cat, true));
                }
            }
            let _sf_guard = self.inner.model_catalog_lock.lock().await;
            if !force_refresh {
                if let Some((ts, cached_fp, cached_cat, agy_live_ok)) =
                    lock(&self.inner.model_catalog).as_ref()
                {
                    let ttl = if *agy_live_ok {
                        LOCAL_MODEL_TTL
                    } else {
                        LOCAL_MODEL_FALLBACK_TTL
                    };
                    if ts.elapsed() < ttl && *cached_fp == cur_fp {
                        let mut cat = cached_cat.clone();
                        models::merge_observed_session_models(&mut cat, &observed);
                        return Ok((cat, true));
                    }
                }
            }
            let (cat, agy_live_ok) = tokio::task::spawn_blocking(move || {
                models::discover_model_catalog_with_status(&agy_bin)
            })
            .await
            .map_err(|e| ApiError::internal(e.to_string()))?;
            *lock(&self.inner.model_catalog) =
                Some((Instant::now(), cur_fp, cat.clone(), agy_live_ok));
            let mut merged = cat;
            models::merge_observed_session_models(&mut merged, &observed);
            return Ok((merged, true));
        }

        const REMOTE_MODEL_TTL: Duration = Duration::from_secs(300);
        if !force_refresh {
            if let Some((ts, cached)) = lock(&self.inner.remote_model_catalogs).get(&resolved_host)
            {
                if ts.elapsed() < REMOTE_MODEL_TTL {
                    let mut cat = cached.clone();
                    models::merge_observed_session_models(&mut cat, &observed);
                    return Ok((cat, true));
                }
            }
        }
        let hid = HostId::new(&resolved_host);
        if let Some(provider) = self.remote_node(&hid) {
            if matches!(provider.kind(), HostKind::Peer | HostKind::Ssh)
                && provider.circuit_status() != HostStatus::Offline
            {
                match provider
                    .fetch_model_catalog_with_refresh(force_refresh)
                    .await
                {
                    Ok(mut cat) => {
                        lock(&self.inner.remote_model_catalogs)
                            .insert(resolved_host, (Instant::now(), cat.clone()));
                        models::merge_observed_session_models(&mut cat, &observed);
                        return Ok((cat, true));
                    }
                    Err(e) => {
                        log::debug!(
                            "remote model catalog fetch failed on host {resolved_host}: {}",
                            e.message
                        );
                    }
                }
            }
        }
        let mut fallback = models::builtin_model_catalog();
        models::merge_observed_session_models(&mut fallback, &observed);
        Ok((fallback, false))
    }

    fn resolve_quota_host(&self, raw_host: &str) -> Result<String, ApiError> {
        let trimmed = raw_host.trim();
        let host = if trimmed.is_empty() {
            LOCAL_HOST_ID
        } else {
            trimmed
        };
        if host == LOCAL_HOST_ID {
            return Ok(host.to_string());
        }
        let hid = HostId::new(host);
        if self.has_remote_provider(&hid) {
            return Ok(host.to_string());
        }
        let known_in_state = lock(&self.inner.state).hosts.contains_key(&hid);
        if known_in_state {
            return Ok(host.to_string());
        }
        Err(ApiError::not_found(format!("unknown host {host}")))
    }

    /// Pure read-only lookup of cached on-demand quota reports (zero subprocesses or I/O).
    pub fn quota_cached(
        &self,
        host_id: &str,
        filter_agent: Option<AgentKind>,
    ) -> Result<quota::QuotaSnapshotResponse, ApiError> {
        let host = self.resolve_quota_host(host_id)?;
        Ok(self.inner.quota.cached_snapshot(&host, filter_agent))
    }

    pub(crate) fn quota_snapshots_map(&self) -> HashMap<String, quota::QuotaSnapshotResponse> {
        let remote_ids = self.remote_host_ids();
        let mut host_ids = Vec::with_capacity(1 + remote_ids.len());
        host_ids.push(LOCAL_HOST_ID.to_string());
        for hid in remote_ids {
            host_ids.push(hid.as_str().to_string());
        }
        for hid in lock(&self.inner.state).hosts.keys() {
            if !host_ids.iter().any(|h| h == hid.as_str()) {
                host_ids.push(hid.as_str().to_string());
            }
        }
        self.inner
            .quota
            .cached_snapshots_by_host(host_ids.iter().map(String::as_str))
    }

    /// Explicitly query live account quota on `host_id` for `agent` (or all supported agents).
    /// Triggered only on direct user request — never called from background loops or `GET /api/quota`.
    pub async fn refresh_quota(
        &self,
        host_id: &str,
        agent: Option<AgentKind>,
    ) -> Result<quota::QuotaSnapshotResponse, ApiError> {
        let host = self.resolve_quota_host(host_id)?;
        let remote_provider = if host == LOCAL_HOST_ID {
            None
        } else {
            let hid = HostId::new(&host);
            let p = self.remote_node(&hid).ok_or_else(|| {
                ApiError::new(
                    ErrorCode::Unavailable,
                    format!("host {host} has no active remote provider"),
                )
            })?;
            Some(p)
        };

        let target_agents: Vec<AgentKind> = match agent {
            Some(a) => vec![a],
            None => quota::QUOTA_AGENTS.to_vec(),
        };

        let mut agents = Vec::with_capacity(target_agents.len());
        let mut updated_ms: Option<u64> = None;

        if target_agents.len() <= 1 {
            for ag in target_agents {
                let report = self
                    .fetch_single_agent_quota(&host, remote_provider.as_ref(), ag)
                    .await;
                if let Some(ts) = report.fetched_at_ms {
                    updated_ms = Some(updated_ms.map_or(ts, |prev| prev.max(ts)));
                }
                agents.push(report);
            }
        } else {
            let mut join_set = tokio::task::JoinSet::new();
            for (idx, &ag) in target_agents.iter().enumerate() {
                let core = self.clone();
                let host_owned = host.clone();
                let node_opt = remote_provider.clone();
                join_set.spawn(async move {
                    let report = core
                        .fetch_single_agent_quota(&host_owned, node_opt.as_ref(), ag)
                        .await;
                    (idx, report)
                });
            }
            let mut slots: Vec<Option<quota::AgentQuotaReport>> = vec![None; target_agents.len()];
            while let Some(joined) = join_set.join_next().await {
                match joined {
                    Ok((idx, report)) => {
                        if let Some(slot) = slots.get_mut(idx) {
                            *slot = Some(report);
                        }
                    }
                    Err(e) => {
                        log::warn!("refresh_quota agent task join error on {host}: {e}");
                    }
                }
            }
            for (idx, ag) in target_agents.into_iter().enumerate() {
                let report = slots
                    .get_mut(idx)
                    .and_then(Option::take)
                    .unwrap_or_else(|| {
                        quota::error_report(
                            ag,
                            &host,
                            if remote_provider.is_some() {
                                "remote"
                            } else {
                                "internal"
                            },
                            "quota task terminated unexpectedly",
                            None,
                        )
                    });
                if let Some(ts) = report.fetched_at_ms {
                    updated_ms = Some(updated_ms.map_or(ts, |prev| prev.max(ts)));
                }
                agents.push(report);
            }
        }

        Ok(quota::QuotaSnapshotResponse {
            host_id: host,
            agents,
            updated_ms,
        })
    }

    async fn fetch_single_agent_quota(
        &self,
        host: &str,
        remote_provider: Option<&Arc<dyn crate::nodes::NodeProvider>>,
        ag: AgentKind,
    ) -> quota::AgentQuotaReport {
        if let Some(node) = remote_provider {
            let host_owned = host.to_string();
            let node_cloned = node.clone();
            return self
                .inner
                .quota
                .refresh_agent_with(host, ag, move || async move {
                    match node_cloned.fetch_quota(ag).await {
                        Ok(mut rep) => {
                            rep.host_id = host_owned;
                            rep
                        }
                        Err(err) => {
                            quota::error_report(ag, &host_owned, "remote", err.message, None)
                        }
                    }
                })
                .await;
        }
        let ctx = quota::QuotaQueryContext {
            host_id: host.to_string(),
            agy_bin: self.inner.cfg.agent_bin(AgentKind::Agy),
            codex_bin: self.inner.cfg.agent_bin(AgentKind::Codex),
        };
        if let Some(provider) = self.inner.quota.provider(ag).cloned() {
            self.inner
                .quota
                .refresh_agent_with(host, ag, move || async move { provider.fetch(&ctx).await })
                .await
        } else {
            quota::not_implemented_report(ag, host)
        }
    }

    /// Explicitly redeem one Codex rate-limit reset credit (`account/rateLimitResetCredit/consume`),
    /// optionally targeting `credit_id`, and cache the post-redemption refreshed snapshot.
    pub async fn consume_quota_reset_credit(
        &self,
        host_id: &str,
        agent: AgentKind,
        credit_id: Option<String>,
        idempotency_key: Option<String>,
    ) -> Result<quota::QuotaResetCreditOutcomeResponse, ApiError> {
        if agent != AgentKind::Codex {
            return Err(ApiError::bad_request(
                "quota reset credits are only supported for codex",
            ));
        }
        let clean_credit_id = match credit_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(c) => {
                if c.chars().any(char::is_control) {
                    return Err(ApiError::bad_request("credit_id contains control chars"));
                }
                Some(c.to_string())
            }
            None => None,
        };
        let clean_key = match idempotency_key
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(k) => {
                if k.chars().any(char::is_control) {
                    return Err(ApiError::bad_request(
                        "idempotency_key contains control chars",
                    ));
                }
                k.to_string()
            }
            None => quota_reset_uuid_v4(),
        };

        let host = self.resolve_quota_host(host_id)?;
        let res = if host == LOCAL_HOST_ID {
            let ctx = quota::QuotaQueryContext {
                host_id: host.clone(),
                agy_bin: self.inner.cfg.agent_bin(AgentKind::Agy),
                codex_bin: self.inner.cfg.agent_bin(AgentKind::Codex),
            };
            quota::consume_local_codex_reset_credit(&ctx, clean_credit_id.as_deref(), &clean_key)
                .await?
        } else {
            let hid = HostId::new(&host);
            let node = self.remote_node(&hid).ok_or_else(|| {
                ApiError::new(
                    ErrorCode::Unavailable,
                    format!("host {host} has no active remote provider"),
                )
            })?;
            let mut remote_res = node
                .consume_quota_reset_credit(agent, clean_credit_id.clone(), clean_key.clone())
                .await?;
            remote_res.host_id = host.clone();
            if let Some(ref mut rep) = remote_res.report {
                rep.host_id = host.clone();
            }
            remote_res
        };

        if let Some(ref rep) = res.report {
            self.inner.quota.store_report(&host, rep);
        }
        Ok(res)
    }
}

fn quota_reset_uuid_v4() -> String {
    use std::io::Read;
    let mut b = [0u8; 16];
    let ok = std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut b))
        .is_ok();
    if !ok {
        let now = id::now_ms().to_le_bytes();
        b[..8].copy_from_slice(&now);
        let fallback = id::new_id("rst");
        for (i, ch) in fallback.as_bytes().iter().take(8).enumerate() {
            b[8 + i] = *ch;
        }
    }
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7], b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]
    )
}

impl Core {
    /// Snapshot active global & per-channel notification mutes (pruning expired deadlines).
    pub fn mute_snapshot(&self) -> crate::notify::MuteSnapshot {
        let now_ms = id::now_ms();
        let (snap, pruned) = {
            let mut st = lock(&self.inner.state);
            let pruned = st.prune_expired_mutes(now_ms);
            (
                crate::notify::MuteSnapshot {
                    global_mute_until_ms: st.global_mute_until_ms,
                    channel_mutes: st.channel_mutes.clone(),
                },
                pruned,
            )
        };
        if pruned {
            self.mark_dirty();
        }
        snap
    }

    fn publish_notifiers(&self, snap: &crate::notify::MuteSnapshot) {
        let global_mute_until_ms = snap.global_mute_until_ms;
        let channel_mutes = snap.channel_mutes.clone();
        self.publish(|seq| DaemonEvent::Notifiers {
            seq,
            global_mute_until_ms,
            channel_mutes,
        });
    }

    /// Set or clear global mute (`Some(until_ms)` mutes all channels; `None` unmutes global AND all per-channel mutes).
    pub fn set_global_mute(&self, until_ms: Option<u64>) -> crate::notify::MuteSnapshot {
        let now_ms = id::now_ms();
        let snap = {
            let mut st = lock(&self.inner.state);
            st.prune_expired_mutes(now_ms);
            match until_ms {
                Some(ts) if ts > now_ms => {
                    st.global_mute_until_ms = Some(ts);
                }
                _ => {
                    st.global_mute_until_ms = None;
                    st.feishu_muted_until = None;
                    st.channel_mutes.clear();
                }
            }
            st.prune_expired_mutes(now_ms);
            crate::notify::MuteSnapshot {
                global_mute_until_ms: st.global_mute_until_ms,
                channel_mutes: st.channel_mutes.clone(),
            }
        };
        self.mark_dirty();
        self.publish_notifiers(&snap);
        snap
    }

    /// Set or clear a per-channel mute for a configured notifier ID.
    pub fn set_channel_mute(
        &self,
        id: &str,
        until_ms: Option<u64>,
    ) -> Result<crate::notify::MuteSnapshot, ApiError> {
        let id = id.trim();
        if !self.inner.notify_router.has_id(id) {
            return Err(ApiError::not_found(format!("unknown notifier {id}")));
        }
        let now_ms = id::now_ms();
        let snap = {
            let mut st = lock(&self.inner.state);
            st.prune_expired_mutes(now_ms);
            match until_ms {
                Some(ts) if ts > now_ms => {
                    st.channel_mutes.insert(id.to_string(), ts);
                }
                _ => {
                    st.channel_mutes.remove(id);
                }
            }
            st.prune_expired_mutes(now_ms);
            crate::notify::MuteSnapshot {
                global_mute_until_ms: st.global_mute_until_ms,
                channel_mutes: st.channel_mutes.clone(),
            }
        };
        self.mark_dirty();
        self.publish_notifiers(&snap);
        Ok(snap)
    }

    /// Secret-free JSON snapshot for `GET /api/notifiers`.
    pub fn notifiers_status_json(&self) -> serde_json::Value {
        let now_ms = id::now_ms();
        let mutes = self.mute_snapshot();
        let ids = self.inner.notify_router.list_ids();
        let details = self.inner.notify_router.list_statuses(&mutes, now_ms);
        serde_json::json!({
            "notifiers": ids,
            "details": details,
            "global_mute_until_ms": mutes.global_mute_until_ms,
            "channel_mutes": mutes.channel_mutes,
            "any_muted": mutes.any_muted(now_ms),
            "feishu_diagnostics": self.inner.feishu_diag.snapshot(),
        })
    }

    /// Backward-compatible Feishu mute API (updates global mute & emits SSE).
    pub fn set_feishu_mute(&self, until_ms: Option<u64>) {
        let _ = self.set_global_mute(until_ms);
    }

    /// Backward-compatible effective mute deadline for `feishu-default` (global OR per-channel).
    pub fn feishu_muted_until(&self) -> Option<u64> {
        let now_ms = id::now_ms();
        self.mute_snapshot()
            .effective_mute_until(crate::notify::DEFAULT_FEISHU_NOTIFIER_ID, now_ms)
    }

    /// Resolve a project by git-root basename / unique prefix / full path.
    pub fn find_project(&self, name_or_prefix: &str) -> Result<String, ApiError> {
        let needle = name_or_prefix.trim();
        if needle.is_empty() {
            return Err(ApiError::bad_request("project name is empty"));
        }
        let roots = lock(&self.inner.state).project_roots();
        if let Some(r) = roots.iter().find(|r| r.as_str() == needle) {
            return Ok(r.clone());
        }
        let exact: Vec<&String> = roots
            .iter()
            .filter(|r| util::project_name(r) == needle)
            .collect();
        if exact.len() == 1 {
            return Ok(exact[0].clone());
        }
        let prefixed: Vec<&String> = roots
            .iter()
            .filter(|r| util::project_name(r).starts_with(needle))
            .collect();
        match prefixed.len() {
            1 => Ok(prefixed[0].clone()),
            0 if Path::new(needle).is_absolute() && Path::new(needle).is_dir() => {
                Ok(needle.to_string())
            }
            0 => Err(ApiError::not_found(format!(
                "unknown project {needle:?}; known: {}",
                roots
                    .iter()
                    .map(|r| util::project_name(r))
                    .collect::<Vec<_>>()
                    .join(", ")
            ))),
            _ => Err(ApiError::new(
                ErrorCode::Conflict,
                format!(
                    "ambiguous project {needle:?}: {}",
                    prefixed
                        .iter()
                        .map(|r| r.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            )),
        }
    }

    pub fn audit(&self, source: &str, entry: serde_json::Value) {
        let line = serde_json::json!({"ts_ms": id::now_ms(), "source": source, "entry": entry});
        if let Err(e) = self.inner.store.append_audit(&line) {
            log::error!("audit write failed: {e}");
        }
    }

    /// Focus the pane's tmux/zellij window/pane (local or federated remote host).
    pub async fn focus_session(&self, id: &SessionId) -> Result<serde_json::Value, ApiError> {
        let (pane, host_id) = {
            let st = lock(&self.inner.state);
            let s = st
                .sessions
                .get(id)
                .ok_or_else(|| ApiError::not_found(format!("session {id}")))?;
            let pane = s
                .pane
                .clone()
                .ok_or_else(|| ApiError::not_found(format!("session {id} has no known pane")))?;
            (pane, HostId::new(s.effective_host_id()))
        };
        if host_id.as_str() != LOCAL_HOST_ID {
            if let Some(provider) = self.remote_node(&host_id) {
                let (_, local_pane) = starfane_tmux::split_host_prefix(pane.as_str());
                let remote_sid = id
                    .as_str()
                    .strip_prefix(&format!("{}:", host_id.as_str()))
                    .map(SessionId::new)
                    .unwrap_or_else(|| id.clone());
                return provider
                    .focus_pane(&remote_sid, &PaneId::new(local_pane))
                    .await;
            }
        }
        let is_zellij = LocalMuxPool::is_zellij_pane(&pane);
        let core = self.clone();
        let outcome = tokio::task::spawn_blocking(move || core.inner.mux.focus_pane(&pane))
            .await
            .map_err(|e| ApiError::internal(e.to_string()))?
            .map_err(|e| ApiError::new(ErrorCode::Unavailable, e.to_string()))?;
        let mut payload = serde_json::to_value(&outcome)
            .map_err(|e| ApiError::internal(format!("serialize focus outcome: {e}")))?;
        if outcome.switched_client.is_none() {
            if let Some(obj) = payload.as_object_mut() {
                let attach = if is_zellij {
                    format!("zellij attach {}", outcome.session_name)
                } else {
                    format!("tmux attach -t {}", outcome.session_name)
                };
                obj.insert("attach_command".into(), serde_json::Value::String(attach));
            }
        }
        Ok(payload)
    }

    /// Send an explicit human-clicked allowlisted interactive key (e.g. `Enter`, `Up`, `Down`,
    /// `Escape`, `1`..`9`, `Backspace`, `Space`, `Tab`, `y`, `n`, `C-c`) to a live local or
    /// federated remote session pane.
    pub async fn send_session_key(
        &self,
        session_id: &SessionId,
        key: &str,
    ) -> Result<serde_json::Value, ApiError> {
        self.send_session_keys(session_id, &[key.to_string()], None, false)
            .await
    }

    /// Send an ordered sequence of allowlisted interactive keys (e.g. `["Down", "Down", "Space"]`)
    /// and/or bracketed-paste Write-in text (optionally followed by `Enter`) to a live local or
    /// federated remote session pane under one per-`(Core, Host, Pane)` lock.
    ///
    /// Evicts `tail_cache` on local panes and triggers a rapid post-key discovery/dirty-pane
    /// refresh (~120ms settle) so in-place checkbox toggles and resolved prompts reflect at once.
    pub async fn send_session_keys(
        &self,
        session_id: &SessionId,
        keys: &[String],
        text: Option<&str>,
        submit_text: bool,
    ) -> Result<serde_json::Value, ApiError> {
        const MAX_INTERACTIVE_KEY_BATCH: usize = 16;
        const MAX_WRITEIN_TEXT_CHARS: usize = 2000;

        if keys.len() > MAX_INTERACTIVE_KEY_BATCH {
            return Err(ApiError::bad_request(format!(
                "too many interactive keys in batch ({}); max is {MAX_INTERACTIVE_KEY_BATCH}",
                keys.len()
            )));
        }
        for k in keys {
            starfane_tmux::validate_interactive_key(k)
                .map_err(|e| ApiError::bad_request(e.to_string()))?;
        }
        let clean_text_buf = text.map(|raw| raw.replace('\r', ""));
        let clean_text = clean_text_buf.as_deref().filter(|t| !t.is_empty());
        if keys.is_empty() && clean_text.is_none() {
            return Err(ApiError::bad_request(
                "interactive key request requires at least one key or non-empty text",
            ));
        }
        if let Some(t) = clean_text {
            starfane_tmux::validate_interactive_text(t)
                .map_err(|e| ApiError::bad_request(e.to_string()))?;
            let chars = t.chars().count();
            if chars > MAX_WRITEIN_TEXT_CHARS {
                return Err(ApiError::bad_request(format!(
                    "interactive Write-in text is {chars} chars; max is {MAX_WRITEIN_TEXT_CHARS}"
                )));
            }
        }

        let (pane, host_id, sess_agent, sess_state) = {
            let st = lock(&self.inner.state);
            let s = st
                .sessions
                .get(session_id)
                .ok_or_else(|| ApiError::not_found(format!("session {session_id}")))?;
            if s.is_subagent {
                return Err(ApiError::bad_request(
                    "cannot send interactive key to subagent or session without terminal pane",
                ));
            }
            let Some(pane) = s.pane.clone() else {
                return Err(ApiError::bad_request(
                    "cannot send interactive key to subagent or session without terminal pane",
                ));
            };
            (pane, HostId::new(s.effective_host_id()), s.agent, s.state)
        };
        let effective_keys = translate_interactive_keys_for_session(
            sess_agent,
            sess_state,
            keys,
            clean_text.is_some(),
        );

        let core_key = Arc::as_ptr(&self.inner) as usize;
        let lock_pane = if host_id.as_str() == LOCAL_HOST_ID {
            pane.clone()
        } else {
            qualify_pane_idempotent(&host_id, &pane)
        };
        let pane_lock = delivery::acquire_pane_inject_lock(core_key, &lock_pane);
        let pane_guard = pane_lock.lock().await;

        let refresh_local_pane = if host_id.as_str() != LOCAL_HOST_ID {
            let provider = self
                .remote_node(&host_id)
                .ok_or_else(|| ApiError::not_found(format!("unknown remote host {host_id}")))?;
            let (_, local_pane_str) = starfane_tmux::split_host_prefix(pane.as_str());
            let local_pane = PaneId::new(local_pane_str);
            let remote_sid = session_id
                .as_str()
                .strip_prefix(&format!("{}:", host_id.as_str()))
                .map(SessionId::new)
                .unwrap_or_else(|| session_id.clone());
            provider
                .send_keys_and_text(
                    &remote_sid,
                    &local_pane,
                    &effective_keys,
                    clean_text,
                    submit_text,
                )
                .await?;
            Some(local_pane)
        } else {
            let core = self.clone();
            let pane_for_mux = pane.clone();
            let keys_owned = effective_keys.clone();
            let text_owned = clean_text.map(str::to_string);
            tokio::task::spawn_blocking(move || -> Result<(), starfane_tmux::TmuxError> {
                for (idx, k) in keys_owned.iter().enumerate() {
                    core.inner.mux.send_key(&pane_for_mux, k)?;
                    if idx + 1 < keys_owned.len() {
                        std::thread::sleep(Duration::from_millis(35));
                    }
                }
                if let Some(ref t) = text_owned {
                    if !keys_owned.is_empty() {
                        std::thread::sleep(Duration::from_millis(90));
                    }
                    core.inner.mux.paste_interactive_text(&pane_for_mux, t)?;
                    if submit_text {
                        std::thread::sleep(Duration::from_millis(120));
                        core.inner.mux.submit_enter(&pane_for_mux)?;
                    }
                }
                Ok(())
            })
            .await
            .map_err(|e| ApiError::internal(e.to_string()))?
            .map_err(|e| match e {
                starfane_tmux::TmuxError::InvalidRequest(m) => ApiError::bad_request(m),
                other => ApiError::new(ErrorCode::Unavailable, format!("send key: {other}")),
            })?;
            // Invalidate local tail & capture cache unconditionally because in-place checkbox toggles
            // (`Space` flipping `[ ]` <-> `[x]`) often leave `(history_size, cursor_x, cursor_y)` unchanged.
            lock(&self.inner.discovery_cache).invalidate_tail_cache(&pane);
            self.invalidate_pane_capture(&pane);
            None
        };
        drop(pane_guard);

        self.audit(
            "web",
            serde_json::json!({
                "action": "send_session_key",
                "session_id": session_id,
                "pane": pane,
                "host_id": host_id,
                "key": effective_keys.first(),
                "keys": effective_keys,
                "requested_keys": keys,
                "text_len": clean_text.map(|t| t.chars().count()).unwrap_or(0),
                "submit_text": clean_text.is_some() && submit_text,
            }),
        );

        let is_interrupt = effective_keys
            .iter()
            .any(|k| matches!(k.as_str(), "Escape" | "C-c"));
        let core_refresh = self.clone();
        let refresh_host = host_id;
        let refresh_sid = session_id.clone();
        let refresh_pane = pane.clone();
        tokio::spawn(async move {
            let run_pass = |invalidate_local: bool| {
                let core_refresh = core_refresh.clone();
                let refresh_host = refresh_host.clone();
                let refresh_pane = refresh_pane.clone();
                let refresh_local_pane = refresh_local_pane.clone();
                async move {
                    if refresh_host.as_str() == LOCAL_HOST_ID {
                        if invalidate_local {
                            lock(&core_refresh.inner.discovery_cache)
                                .invalidate_tail_cache(&refresh_pane);
                        }
                        core_refresh.sync_discovered_panes().await;
                    } else {
                        if let Some(lp) = refresh_local_pane {
                            core_refresh
                                .sync_remote_host_dirty_panes(&refresh_host, &[lp])
                                .await;
                        }
                        if let Some(wake) = core_refresh.remote_wake_for(&refresh_host) {
                            wake.notify_one();
                        }
                    }
                }
            };

            tokio::time::sleep(Duration::from_millis(120)).await;
            run_pass(false).await;

            if is_interrupt {
                for wait_ms in [650u64, 900u64] {
                    tokio::time::sleep(Duration::from_millis(wait_ms)).await;
                    let still_working = lock(&core_refresh.inner.state)
                        .sessions
                        .get(&refresh_sid)
                        .is_some_and(|s| s.state == SessionState::Working);
                    if !still_working {
                        break;
                    }
                    run_pass(true).await;
                }
            }
        });

        Ok(serde_json::json!({
            "session_id": session_id,
            "key": keys.first(),
            "keys": keys,
            "text_sent": clean_text.is_some(),
            "sent": true,
        }))
    }

    fn host_auto_suspend_mins(
        &self,
        host_id: &str,
        kind: HostKind,
        reported: Option<u64>,
    ) -> Option<u64> {
        match kind {
            HostKind::Local | HostKind::Ssh => {
                let m = self.effective_auto_suspend_idle_mins(host_id);
                (m > 0).then_some(m)
            }
            HostKind::Peer => reported.filter(|&m| m > 0),
        }
    }

    /// Return all known hosts (local + federated remote hosts) with live session counts.
    pub fn hosts(&self) -> Vec<HostRecord> {
        let st = lock(&self.inner.state);
        self.hosts_from_state(&st)
    }

    fn hosts_from_state(&self, st: &State) -> Vec<HostRecord> {
        let mut counts: HashMap<String, usize> = HashMap::new();
        for s in st.sessions.values() {
            if !s.is_subagent && s.state != SessionState::Ended {
                *counts.entry(s.effective_host_id().to_string()).or_insert(0) += 1;
            }
        }
        let mut out: Vec<HostRecord> = st
            .hosts
            .values()
            .cloned()
            .map(|mut h| {
                h.session_count = counts.get(h.id.as_str()).copied().unwrap_or(0);
                h
            })
            .collect();
        // Ensure any host seen only on persisted/seeded sessions is also represented.
        let seen: HashSet<String> = out.iter().map(|h| h.id.0.clone()).collect();
        for (hid, count) in counts {
            if !seen.contains(&hid) {
                let display = st
                    .host_display_names
                    .get(&HostId::new(&hid))
                    .cloned()
                    .unwrap_or_else(|| hid.clone());
                let has_ssh_target = self.host_has_ssh_target(&hid);
                let auto_suspend_idle_mins =
                    self.host_auto_suspend_mins(&hid, HostKind::Peer, None);
                out.push(HostRecord {
                    id: HostId::new(hid),
                    display_name: display,
                    kind: HostKind::Peer,
                    status: HostStatus::Online,
                    active_endpoint: None,
                    last_seen_ms: None,
                    error: None,
                    session_count: count,
                    rtt_ms: None,
                    sync_ms: None,
                    next_retry_ms: None,
                    retry_paused: false,
                    has_ssh_target,
                    auto_suspend_idle_mins,
                    available_agents: Vec::new(),
                });
            }
        }
        out.sort_by(|a, b| {
            let a_local = a.id.as_str() == LOCAL_HOST_ID;
            let b_local = b.id.as_str() == LOCAL_HOST_ID;
            b_local.cmp(&a_local).then_with(|| a.id.cmp(&b.id))
        });
        out
    }

    /// Return a cloned session record by id (in-memory only).
    pub(crate) fn session(&self, sid: &SessionId) -> Option<SessionRecord> {
        lock(&self.inner.state).sessions.get(sid).cloned()
    }

    #[cfg(test)]
    pub(crate) fn update_session_record_for_test(&self, s: SessionRecord) {
        lock(&self.inner.state)
            .sessions
            .insert(s.session_id.clone(), s);
    }

    /// Return structured hosts, known project roots, `[agents]` routing policies, and in-memory
    /// Mutagen sync mappings for `DaemonCommand::ListHosts`. Never exposes `NodeConfig.token`
    /// and never spawns `mutagen` CLI subprocesses.
    pub fn list_hosts(&self, include_policies: bool, include_syncs: bool) -> ListHostsResponse {
        let hosts = self.hosts();
        let (known_by_host, syncs) = {
            let st = lock(&self.inner.state);
            let mut projects: HashMap<String, Vec<String>> = HashMap::new();
            let mut seen: HashMap<String, HashSet<String>> = HashMap::new();
            for s in st.sessions.values() {
                if s.is_subagent {
                    continue;
                }
                let hid = s.effective_host_id().to_string();
                let host_seen = seen.entry(hid.clone()).or_default();
                let host_list = projects.entry(hid).or_default();
                for p in [s.git_root.as_deref(), s.cwd.as_deref()]
                    .into_iter()
                    .flatten()
                {
                    let clean = strip_host_colon_prefix(p, s.effective_host_id()).trim();
                    if !clean.is_empty() && host_seen.insert(clean.to_string()) {
                        host_list.push(clean.to_string());
                    }
                }
            }
            for list in projects.values_mut() {
                list.sort();
            }
            let syncs = if include_syncs {
                st.syncs
                    .values()
                    .map(|r| HostSyncSummary {
                        id: r.id.clone(),
                        session_id: r.session_id.clone(),
                        host_id: r.host_id.clone(),
                        local_path: r.local_path.clone(),
                        remote_path: r.remote_path.clone(),
                        paused_by_suspend: r.paused_by_suspend,
                        status: None,
                    })
                    .collect()
            } else {
                Vec::new()
            };
            (projects, syncs)
        };

        let skills_by_host = self.cached_host_skills_summaries();
        let host_items = hosts
            .into_iter()
            .map(|host| {
                let known_projects = known_by_host
                    .get(host.id.as_str())
                    .cloned()
                    .unwrap_or_default();
                let skills_summary = skills_by_host.get(host.id.as_str()).cloned();
                HostListItem {
                    host,
                    known_projects,
                    skills_summary,
                }
            })
            .collect();

        let mut agent_policies = BTreeMap::new();
        if include_policies {
            for kind in AgentKind::ALL {
                if let Some(policy) = self.inner.cfg.agents.policy_for(kind) {
                    agent_policies.insert(
                        kind.as_str().to_string(),
                        AgentHostPolicyInfo {
                            default_host: policy.default_host.clone(),
                            allowed_hosts: policy.allowed_hosts.clone(),
                        },
                    );
                }
            }
        }

        ListHostsResponse {
            hosts: host_items,
            agent_policies,
            syncs,
        }
    }

    /// Read-only overlay & remote-desktop bridge probe (`GET /api/network/probe`).
    pub async fn network_probe(
        &self,
        force_refresh: bool,
    ) -> Result<net_probe::NetworkProbeReport, ApiError> {
        net_probe::probe_network_cached(&self.inner.cfg.web, force_refresh).await
    }

    /// Rename a host's mutable human-friendly display name (immutable `HostId` stays stable).
    pub fn rename_host(
        &self,
        host_id: &HostId,
        display_name: &str,
    ) -> Result<HostRecord, ApiError> {
        let clean = display_name.trim();
        if clean.is_empty() || clean.chars().count() > 64 || clean.chars().any(char::is_control) {
            return Err(ApiError::bad_request(
                "display_name must be 1..=64 printable characters",
            ));
        }
        let (record, updated_sessions) = {
            let mut st = lock(&self.inner.state);
            let known = st.hosts.contains_key(host_id)
                || st
                    .sessions
                    .values()
                    .any(|s| s.effective_host_id() == host_id.as_str());
            if !known {
                return Err(ApiError::not_found(format!("unknown host {host_id}")));
            }
            st.host_display_names
                .insert(host_id.clone(), clean.to_string());
            if let Some(h) = st.hosts.get_mut(host_id) {
                h.display_name = clean.to_string();
            }
            let mut updated_sessions = Vec::new();
            for s in st.sessions.values_mut() {
                if s.effective_host_id() == host_id.as_str() {
                    s.host_display_name = Some(clean.to_string());
                    updated_sessions.push(s.clone());
                }
            }
            let count = st
                .sessions
                .values()
                .filter(|s| {
                    !s.is_subagent
                        && s.state != SessionState::Ended
                        && s.effective_host_id() == host_id.as_str()
                })
                .count();
            let mut rec = st.hosts.get(host_id).cloned().unwrap_or_else(|| {
                let kind = if host_id.as_str() == LOCAL_HOST_ID {
                    HostKind::Local
                } else {
                    HostKind::Peer
                };
                HostRecord {
                    id: host_id.clone(),
                    display_name: clean.to_string(),
                    kind,
                    status: HostStatus::Online,
                    active_endpoint: None,
                    last_seen_ms: Some(id::now_ms()),
                    error: None,
                    session_count: count,
                    rtt_ms: None,
                    sync_ms: None,
                    next_retry_ms: None,
                    retry_paused: false,
                    has_ssh_target: self.host_has_ssh_target(host_id.as_str()),
                    auto_suspend_idle_mins: self.host_auto_suspend_mins(
                        host_id.as_str(),
                        kind,
                        None,
                    ),
                    available_agents: Vec::new(),
                }
            });
            rec.session_count = count;
            (rec, updated_sessions)
        };
        self.mark_dirty();
        self.publish_host(record.clone());
        for s in updated_sessions {
            self.publish_session(s);
        }
        Ok(record)
    }

    /// True when `host_id` refers to a configured remote (`ssh` or `peer`) node provider.
    pub fn has_remote_host(&self, host_id: &str) -> bool {
        let trimmed = host_id.trim();
        !trimmed.is_empty()
            && trimmed != LOCAL_HOST_ID
            && self.has_remote_provider(&HostId::new(trimmed))
    }

    /// Spawn one independent supervisor task per configured remote host so a hung or lossy WAN
    /// host has zero impact on local discovery or sibling remote hosts.
    pub fn spawn_remote_host_supervisors(&self) {
        self.inner
            .supervisors_started
            .store(true, Ordering::Release);
        let items: Vec<(HostId, Arc<Notify>)> = Self::read_rw(&self.inner.remote_wake)
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        for (hid, wake) in items {
            self.spawn_single_remote_supervisor(hid, wake);
        }
    }

    pub(crate) fn spawn_single_remote_supervisor(&self, hid: HostId, wake: Arc<Notify>) {
        let (cancel_tx, cancel_rx) = watch::channel(false);
        {
            let mut cancels = Self::write_rw(&self.inner.remote_cancel);
            if let Some(prev) = cancels.insert(hid.clone(), cancel_tx) {
                let _ = prev.send(true);
            }
        }
        let core = self.clone();
        tokio::spawn(async move {
            core.run_remote_host_supervisor(hid, wake, cancel_rx).await;
        });
    }

    pub(crate) fn cancel_remote_supervisor(&self, hid: &HostId) {
        let prev = Self::write_rw(&self.inner.remote_cancel).remove(hid);
        if let Some(tx) = prev {
            let _ = tx.send(true);
        }
    }

    async fn run_remote_host_supervisor(
        self,
        host_id: HostId,
        wake: Arc<Notify>,
        mut cancel: watch::Receiver<bool>,
    ) {
        let mut shut = self.subscribe_shutdown();
        if self.is_shutting_down() || *cancel.borrow() {
            return;
        }
        // Initial full sync unless auto-retry is already paused.
        if !self
            .remote_node(&host_id)
            .is_some_and(|p| p.is_retry_paused())
        {
            self.sync_remote_host(&host_id).await;
            if self.is_shutting_down() || *cancel.borrow() {
                return;
            }
        }

        let (push_tx, mut push_rx) = mpsc::unbounded_channel::<HostPushSignal>();
        let mut watcher_handle: Option<tokio::task::JoinHandle<()>> = None;

        loop {
            if self.is_shutting_down() || *cancel.borrow() {
                if let Some(h) = watcher_handle.take() {
                    h.abort();
                }
                return;
            }
            let paused = self
                .remote_node(&host_id)
                .is_some_and(|p| p.is_retry_paused());
            if paused {
                if let Some(h) = watcher_handle.take() {
                    h.abort();
                }
                while push_rx.try_recv().is_ok() {}
                tokio::select! {
                    _ = wait_shutdown(&mut shut) => return,
                    _ = wait_shutdown(&mut cancel) => return,
                    _ = wake.notified() => continue,
                }
            }
            if watcher_handle.is_none() {
                watcher_handle = self
                    .remote_node(&host_id)
                    .and_then(|p| p.spawn_push_watcher(push_tx.clone()));
            }
            let has_push_watcher = watcher_handle.is_some();

            let sleep_dur = self.compute_remote_host_sleep_with_push(&host_id, has_push_watcher);
            let sleep_fut = tokio::time::sleep(sleep_dur);
            tokio::pin!(sleep_fut);

            loop {
                tokio::select! {
                    _ = wait_shutdown(&mut shut) => {
                        if let Some(h) = watcher_handle.take() {
                            h.abort();
                        }
                        return;
                    }
                    _ = wait_shutdown(&mut cancel) => {
                        if let Some(h) = watcher_handle.take() {
                            h.abort();
                        }
                        return;
                    }
                    Some(sig) = push_rx.recv() => {
                        if self
                            .remote_node(&host_id)
                            .is_some_and(|p| p.is_retry_paused())
                        {
                            break;
                        }
                        if self.handle_remote_push_signal(&host_id, sig, &mut push_rx, &push_tx).await {
                            break;
                        }
                    }
                    _ = wake.notified() => {
                        if self
                            .remote_node(&host_id)
                            .is_some_and(|p| p.is_retry_paused())
                        {
                            break;
                        }
                        let should_sync_now = {
                            let now = id::now_ms();
                            let recently_synced = lock(&self.inner.state)
                                .hosts
                                .get(&host_id)
                                .and_then(|h| h.last_seen_ms)
                                .is_some_and(|t| now.saturating_sub(t) < 500);
                            let in_backoff = self
                                .remote_node(&host_id)
                                .and_then(|p| p.next_retry_ms())
                                .is_some_and(|u| now < u);
                            !recently_synced && !in_backoff
                        };
                        if should_sync_now {
                            self.sync_remote_host(&host_id).await;
                            break;
                        }
                    }
                    _ = &mut sleep_fut => {
                        if self
                            .remote_node(&host_id)
                            .is_some_and(|p| p.is_retry_paused())
                        {
                            break;
                        }
                        self.sync_remote_host(&host_id).await;
                        break;
                    }
                }
            }
        }
    }

    /// Process a push signal from a host's `tmux -C` or Peer `/api/events` watcher.
    /// Returns `true` when a full sync was performed and the supervisor's reconciliation timer
    /// should reset.
    async fn handle_remote_push_signal(
        &self,
        host_id: &HostId,
        first: HostPushSignal,
        push_rx: &mut mpsc::UnboundedReceiver<HostPushSignal>,
        push_tx: &mpsc::UnboundedSender<HostPushSignal>,
    ) -> bool {
        match first {
            HostPushSignal::DirtyPanes(mut panes) => {
                // Drain any already-queued signals so bursts coalesce into 1 targeted sync.
                let mut need_full = false;
                while let Ok(next) = push_rx.try_recv() {
                    match next {
                        HostPushSignal::DirtyPanes(more) => panes.extend(more),
                        HostPushSignal::FullSync | HostPushSignal::Reconnect => {
                            need_full = true;
                        }
                        HostPushSignal::PeerSnapshot(snap) => {
                            if let Some(provider) = self.remote_node(host_id) {
                                let _ = self
                                    .apply_remote_snapshot(
                                        host_id,
                                        provider.as_ref(),
                                        *snap,
                                        false,
                                        false,
                                    )
                                    .await;
                            }
                        }
                        HostPushSignal::PeerEvent(ev) => {
                            self.apply_remote_peer_event(host_id, ev).await;
                        }
                    }
                }
                if need_full {
                    self.sync_remote_host(host_id).await;
                    return true;
                }
                panes.sort();
                panes.dedup();
                if !panes.is_empty() {
                    let transitioned = self
                        .sync_remote_host_dirty_panes_with_transitions(host_id, &panes)
                        .await;
                    if !transitioned.is_empty() {
                        // Catch late transcript JSONL flushes ~900ms after a pane settles out of
                        // Working/Starting with zero loop risk (the follow-up won't re-transition).
                        let delayed_tx = push_tx.clone();
                        tokio::spawn(async move {
                            tokio::select! {
                                _ = tokio::time::sleep(Duration::from_millis(900)) => {
                                    let _ = delayed_tx.send(HostPushSignal::DirtyPanes(transitioned));
                                }
                                _ = delayed_tx.closed() => {}
                            }
                        });
                    }
                }
                false
            }
            HostPushSignal::PeerEvent(ev) => {
                self.apply_remote_peer_event(host_id, ev).await;
                false
            }
            HostPushSignal::PeerSnapshot(snap) => {
                if let Some(provider) = self.remote_node(host_id) {
                    let _ = self
                        .apply_remote_snapshot(host_id, provider.as_ref(), *snap, false, false)
                        .await;
                }
                true
            }
            HostPushSignal::FullSync | HostPushSignal::Reconnect => {
                self.sync_remote_host(host_id).await;
                true
            }
        }
    }

    fn compute_remote_host_sleep_with_push(
        &self,
        host_id: &HostId,
        has_push_watcher: bool,
    ) -> Duration {
        if has_push_watcher {
            if let Some(provider) = self.remote_node(host_id) {
                if provider.kind() == HostKind::Peer
                    && provider.circuit_status() == HostStatus::Online
                {
                    return REMOTE_PEER_SSE_RECONCILE_INTERVAL;
                }
            }
        }
        self.compute_remote_host_sleep(host_id)
    }

    /// Compute the adaptive sleep interval for a remote host's independent supervisor task:
    /// - `Degraded` / `Offline`: sleep until `next_retry_ms` (plus small slack so backoff has elapsed)
    /// - `Online` with active `Working`/`Starting`/`Needs*` sessions: `3s` (or `5s` when RTT >= 250ms)
    /// - `Online` with all sessions `Idle` >60s (or none): `8s`
    /// - `Online` with recently idle sessions: `5s`
    pub(crate) fn compute_remote_host_sleep(&self, host_id: &HostId) -> Duration {
        let Some(provider) = self.remote_node(host_id) else {
            return REMOTE_SYNC_IDLE_INTERVAL;
        };
        let status = provider.circuit_status();
        let now = id::now_ms();
        if status != HostStatus::Online {
            if let Some(retry_at) = provider.next_retry_ms() {
                let wait_ms = retry_at
                    .saturating_sub(now)
                    .saturating_add(REMOTE_BACKOFF_SLACK_MS)
                    .clamp(200, REMOTE_RETRY_MAX_SLEEP_MS);
                return Duration::from_millis(wait_ms);
            }
            return REMOTE_SYNC_BUSY_SLOW_INTERVAL;
        }

        let st = lock(&self.inner.state);
        let mut any_live = false;
        let mut any_busy = false;
        let mut all_long_idle = true;
        for s in st.sessions.values() {
            if s.is_subagent
                || s.state == SessionState::Ended
                || s.effective_host_id() != host_id.as_str()
            {
                continue;
            }
            any_live = true;
            if matches!(
                s.state,
                SessionState::Working
                    | SessionState::Starting
                    | SessionState::NeedsPermission
                    | SessionState::NeedsInput
            ) {
                any_busy = true;
                break;
            }
            let last_activity = s.last_event_ms.max(s.state_since_ms);
            if now.saturating_sub(last_activity) <= REMOTE_IDLE_LONG_MS {
                all_long_idle = false;
            }
        }
        if any_busy {
            if provider.rtt_ms().is_some_and(|r| r >= 250) {
                REMOTE_SYNC_BUSY_SLOW_INTERVAL
            } else {
                REMOTE_SYNC_BUSY_FAST_INTERVAL
            }
        } else if !any_live || all_long_idle {
            REMOTE_SYNC_IDLE_INTERVAL
        } else {
            REMOTE_SYNC_RECENT_IDLE_INTERVAL
        }
    }

    /// Sync a single configured remote host (`SshMuxNodeProvider` or `PeerDaemonNodeProvider`),
    /// passing per-host `claimed_external_ids` (all active AND `Ended` sessions on that host)
    /// and routing any resulting heuristic events through `Core`'s event & notification pipeline.
    pub async fn sync_remote_host(&self, host_id: &HostId) {
        let Some(provider) = self.remote_node(host_id) else {
            return;
        };
        if provider.is_retry_paused() {
            return;
        }
        let (display, claimed) = {
            let st = lock(&self.inner.state);
            let display = st
                .host_display_names
                .get(host_id)
                .cloned()
                .unwrap_or_else(|| provider.default_display_name().to_string());
            let claimed = collect_claimed_external_ids_for_host(&st, host_id);
            (display, claimed)
        };
        match provider.sync_with_claimed(&display, &claimed).await {
            Ok(snap) => {
                let _ = self
                    .apply_remote_snapshot(host_id, provider.as_ref(), snap, false, false)
                    .await;
            }
            Err(err) => {
                self.apply_remote_sync_error(host_id, display, provider.as_ref(), err, false);
            }
        }
    }

    /// Execute a targeted fast sync for specific dirty panes signaled by `tmux -C` push watch,
    /// applying returned partial updates and broadcasting all `output_deltas` without reaping
    /// non-dirty sibling sessions.
    pub async fn sync_remote_host_dirty_panes(&self, host_id: &HostId, dirty_panes: &[PaneId]) {
        let _ = self
            .sync_remote_host_dirty_panes_with_transitions(host_id, dirty_panes)
            .await;
    }

    async fn sync_remote_host_dirty_panes_with_transitions(
        &self,
        host_id: &HostId,
        dirty_panes: &[PaneId],
    ) -> Vec<PaneId> {
        if dirty_panes.is_empty() {
            return Vec::new();
        }
        let Some(provider) = self.remote_node(host_id) else {
            return Vec::new();
        };
        let (display, claimed) = {
            let st = lock(&self.inner.state);
            let display = st
                .host_display_names
                .get(host_id)
                .cloned()
                .unwrap_or_else(|| provider.default_display_name().to_string());
            let claimed = collect_claimed_external_ids_for_host(&st, host_id);
            (display, claimed)
        };
        match provider
            .sync_dirty_panes(&display, dirty_panes, &claimed)
            .await
        {
            Ok(snap) => {
                self.apply_remote_snapshot(host_id, provider.as_ref(), snap, false, true)
                    .await
            }
            Err(err) => {
                self.apply_remote_sync_error(host_id, display, provider.as_ref(), err, false);
                Vec::new()
            }
        }
    }

    /// Sync all configured remote hosts concurrently (one-shot barrier used by tests/CLI).
    /// Offline or timed-out hosts degrade gracefully (`Degraded` -> `Offline`) without marking sessions `Ended`.
    pub async fn sync_remote_nodes(&self) {
        if self.remote_nodes_empty() {
            return;
        }
        let host_ids = self.remote_host_ids();
        let mut handles = Vec::with_capacity(host_ids.len());
        for hid in host_ids {
            let core = self.clone();
            handles.push(tokio::spawn(async move {
                core.sync_remote_host(&hid).await;
            }));
        }
        for h in handles {
            let _ = h.await;
        }
    }

    /// Qualify and apply a real-time SSE event pushed by a remote peer `starfaned` daemon.
    pub(crate) async fn apply_remote_peer_event(&self, hid: &HostId, ev: DaemonEvent) {
        match ev {
            DaemonEvent::Session { mut session, .. } => {
                // Import only sessions local to that peer (or already qualified to `hid`).
                if !session.is_local_host() && session.effective_host_id() != hid.as_str() {
                    return;
                }
                let (changed_session, pruned_unread, updated_host) = {
                    let mut st = lock(&self.inner.state);
                    let display = st
                        .host_display_names
                        .get(hid)
                        .cloned()
                        .or_else(|| {
                            self.remote_node(hid)
                                .map(|p| p.default_display_name().to_string())
                        })
                        .unwrap_or_else(|| hid.0.clone());
                    session.session_id = qualify_session_idempotent(hid, &session.session_id);
                    session.pane = session
                        .pane
                        .as_ref()
                        .map(|p| qualify_pane_idempotent(hid, p));
                    session.parent_session_id = session
                        .parent_session_id
                        .as_ref()
                        .map(|p| qualify_session_idempotent(hid, p));
                    session.host_id = Some(hid.clone());
                    session.host_display_name = Some(display);

                    let changed_session = if st.sessions.get(&session.session_id) != Some(&session)
                    {
                        st.sessions
                            .insert(session.session_id.clone(), session.clone());
                        Some(session)
                    } else {
                        None
                    };
                    let pruned_unread = prune_feishu_unread_for_state(&mut st);
                    let now_ms = id::now_ms();
                    let count = st
                        .sessions
                        .values()
                        .filter(|s| {
                            !s.is_subagent
                                && s.state != SessionState::Ended
                                && s.effective_host_id() == hid.as_str()
                        })
                        .count();
                    let provider_opt = self.remote_node(hid);
                    let updated_host = if let Some(host) = st.hosts.get_mut(hid) {
                        let prev = host.clone();
                        host.status = HostStatus::Online;
                        host.error = None;
                        host.next_retry_ms = None;
                        host.retry_paused = false;
                        host.last_seen_ms = Some(now_ms);
                        host.session_count = count;
                        if let Some(rtt) = provider_opt.as_ref().and_then(|p| p.rtt_ms()) {
                            host.rtt_ms = Some(rtt);
                        }
                        if let Some(sm) = provider_opt.as_ref().and_then(|p| p.sync_ms()) {
                            host.sync_ms = Some(sm);
                        }
                        let diff = prev.status != host.status
                            || prev.error != host.error
                            || prev.session_count != host.session_count
                            || prev.rtt_ms != host.rtt_ms
                            || prev.sync_ms != host.sync_ms
                            || prev.next_retry_ms != host.next_retry_ms
                            || prev.retry_paused != host.retry_paused;
                        diff.then(|| host.clone())
                    } else {
                        None
                    };
                    (changed_session, pruned_unread, updated_host)
                };
                if let Some(s) = changed_session {
                    self.mark_dirty();
                    self.publish_session(s);
                    self.refresh_attention();
                } else if pruned_unread {
                    self.mark_dirty();
                    self.refresh_attention();
                }
                if let Some(h) = updated_host {
                    self.publish_host(h);
                }
            }
            DaemonEvent::Output {
                session_id,
                start_seq,
                total_messages,
                appended_messages,
                live_tail,
                metrics,
                dirty,
                ..
            } => {
                if is_foreign_federated_session_id(hid, &session_id) {
                    return;
                }
                let qualified_sid = qualify_session_idempotent(hid, &session_id);
                if let Some(ref m) = metrics {
                    let mut st = lock(&self.inner.state);
                    if let Some(rec) = st.sessions.get_mut(&qualified_sid) {
                        if !metrics::metrics_meaningfully_equal(&rec.metrics, &Some(m.clone())) {
                            rec.metrics = Some(m.clone());
                        }
                    }
                }
                self.publish_output(
                    qualified_sid,
                    start_seq,
                    total_messages,
                    appended_messages,
                    live_tail,
                    metrics,
                    dirty,
                );
            }
            DaemonEvent::Event { mut event, .. } => {
                if is_foreign_federated_session_id(hid, &event.session_id) {
                    return;
                }
                event.session_id = qualify_session_idempotent(hid, &event.session_id);
                event.pane = event.pane.as_ref().map(|p| qualify_pane_idempotent(hid, p));
                self.publish(|seq| DaemonEvent::Event {
                    seq,
                    event: event.clone(),
                });
                let sess_opt = lock(&self.inner.state)
                    .sessions
                    .get(&event.session_id)
                    .cloned();
                if let Some(sess) = sess_opt {
                    let is_sub = sess.is_subagent || event.subagent_id.is_some();
                    self.on_session_event(&sess, &event, None, is_sub).await;
                }
                self.refresh_attention();
            }
            DaemonEvent::Attention { .. } => {
                self.refresh_attention();
            }
            DaemonEvent::Delivery {
                mut report,
                mut target,
                ..
            } => {
                report.pane = report
                    .pane
                    .as_ref()
                    .map(|p| qualify_pane_idempotent(hid, p));
                match &mut target {
                    DispatchTarget::Session { id } => {
                        *id = qualify_session_idempotent(hid, id);
                    }
                    DispatchTarget::Pane { id } => {
                        *id = qualify_pane_idempotent(hid, id);
                    }
                    DispatchTarget::Stage { .. } => {}
                }
                self.publish(|seq| DaemonEvent::Delivery {
                    seq,
                    report,
                    target,
                });
            }
            DaemonEvent::Host { .. }
            | DaemonEvent::Pipeline { .. }
            | DaemonEvent::Artifact { .. }
            | DaemonEvent::Review { .. }
            | DaemonEvent::Notifiers { .. }
            | DaemonEvent::Migration { .. }
            | DaemonEvent::Memories { .. }
            | DaemonEvent::DiskAlerts { .. } => {}
        }
    }

    fn broadcast_remote_output_event(&self, hid: &HostId, ev: DaemonEvent) {
        if let DaemonEvent::Output {
            session_id,
            start_seq,
            total_messages,
            appended_messages,
            live_tail,
            metrics,
            dirty,
            ..
        } = ev
        {
            if is_foreign_federated_session_id(hid, &session_id) {
                return;
            }
            let qualified_sid = qualify_session_idempotent(hid, &session_id);
            self.publish_output(
                qualified_sid,
                start_seq,
                total_messages,
                appended_messages,
                live_tail,
                metrics,
                dirty,
            );
        }
    }

    async fn apply_remote_snapshot(
        &self,
        hid: &HostId,
        provider: &dyn NodeProvider,
        mut snap: NodeSnapshot,
        force_publish_host: bool,
        is_partial: bool,
    ) -> Vec<PaneId> {
        let kind = provider.kind();
        let now_ms = id::now_ms();
        let mut updated_sessions = Vec::new();
        let mut transitioned_local_panes = Vec::new();
        let mut changed = false;
        let updated_host;
        let maybe_auto_restore;
        let mut remote_usage_records: Vec<SessionRecord> = Vec::new();
        let mut ssh_idle_resets: Vec<SessionId> = Vec::new();
        let peer_handoff_statuses = std::mem::take(&mut snap.handoff_statuses);
        {
            let mut st = lock(&self.inner.state);
            let display = st
                .host_display_names
                .get(hid)
                .cloned()
                .unwrap_or_else(|| snap.host.display_name.clone());
            snap.host.display_name = display.clone();

            let sync_started_ms = snap
                .host
                .last_seen_ms
                .unwrap_or(now_ms)
                .saturating_sub(snap.host.sync_ms.unwrap_or(0));

            let suspended_by_pane: HashMap<PaneId, SessionId> = st
                .sessions
                .values()
                .filter(|s| {
                    !s.is_subagent
                        && s.effective_host_id() == hid.as_str()
                        && s.state == SessionState::Suspended
                })
                .filter_map(|s| s.pane.clone().map(|p| (p, s.session_id.clone())))
                .collect();

            let mut live_ids: HashSet<SessionId> = HashSet::with_capacity(snap.sessions.len());
            for mut s in snap.sessions {
                s.host_display_name = Some(display.clone());
                if kind == HostKind::Ssh {
                    if let Some(susp_sid) = s
                        .pane
                        .as_ref()
                        .and_then(|p| suspended_by_pane.get(p))
                        .cloned()
                    {
                        if s.agent.is_shell() {
                            live_ids.insert(susp_sid);
                            continue;
                        }
                        if s.state != SessionState::Suspended {
                            let prev_susp = st.sessions.get(&susp_sid).cloned();
                            if let Some(ps) = prev_susp {
                                // Drop stale in-flight SSH snapshots started before suspend_session completed.
                                if ps
                                    .suspended_at_ms
                                    .is_some_and(|susp| sync_started_ms <= susp)
                                {
                                    live_ids.insert(susp_sid);
                                    continue;
                                }
                                if ps.agent == s.agent {
                                    if s.transcript_path.is_none() {
                                        s.transcript_path = ps.transcript_path.clone();
                                    }
                                    if s.metrics.is_none() {
                                        s.metrics = ps.metrics.clone();
                                    }
                                    if s.resume_id.is_none() {
                                        s.resume_id = ps.resume_id.clone();
                                    }
                                    if s.rollover_from.is_none()
                                        && ps.rollover_from.as_ref() != Some(&s.session_id)
                                    {
                                        s.rollover_from = ps.rollover_from.clone();
                                    }
                                    if s.rollover_to.is_none()
                                        && ps.rollover_to.as_ref() != Some(&s.session_id)
                                    {
                                        s.rollover_to = ps.rollover_to.clone();
                                    }
                                    s.suspended_at_ms = None;
                                    if s.session_id != susp_sid {
                                        for sync_rec in st.syncs.values_mut() {
                                            if sync_rec.session_id == susp_sid {
                                                sync_rec.session_id = s.session_id.clone();
                                            }
                                        }
                                        let was_auto =
                                            st.is_auto_spawned(Some(&susp_sid), s.pane.as_ref());
                                        if was_auto {
                                            st.auto_spawned_sessions.remove(&susp_sid);
                                            st.mark_auto_spawned(&s.session_id, s.pane.as_ref());
                                        }
                                        st.migrate_session_checkpoints(&susp_sid, &s.session_id);
                                        st.migrate_session_handoffs(&susp_sid, &s.session_id);
                                        st.migrate_session_rollover_links(&susp_sid, &s.session_id);
                                        if let Some(mut old) = st.sessions.remove(&susp_sid) {
                                            old.state = SessionState::Ended;
                                            old.state_since_ms = now_ms;
                                            old.last_event_ms = now_ms;
                                            updated_sessions.push(old);
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                if !s.is_subagent
                    && s.pane
                        .as_ref()
                        .is_some_and(|p| st.auto_spawned_panes.contains(p))
                {
                    st.mark_auto_spawned(&s.session_id, s.pane.as_ref());
                }
                live_ids.insert(s.session_id.clone());
                if s.resume_id.is_none() && !s.is_subagent && !s.agent.is_shell() {
                    s.resume_id = metrics::canonical_external_session_id(&s);
                }
                if let Some(prev) = st.sessions.get(&s.session_id) {
                    if prev.resume_id.is_some() && s.resume_id.is_none() {
                        s.resume_id = prev.resume_id.clone();
                    }
                    if prev.rollover_from.is_some() && s.rollover_from.is_none() {
                        s.rollover_from = prev.rollover_from.clone();
                    }
                    if prev.rollover_to.is_some() && s.rollover_to.is_none() {
                        s.rollover_to = prev.rollover_to.clone();
                    }
                    if s.agent == AgentKind::Dsh
                        && s.transcript_path.is_none()
                        && prev.agent == AgentKind::Dsh
                        && prev.transcript_path.is_some()
                        && prev.cwd == s.cwd
                        && prev.pane == s.pane
                    {
                        s.transcript_path = prev.transcript_path.clone();
                    }
                    if s.service_tier.is_none()
                        && s.agent == AgentKind::Codex
                        && prev.service_tier.is_some()
                    {
                        s.service_tier = prev.service_tier.clone();
                    }
                    if s.agy_orchestrator.is_none()
                        && s.agent == AgentKind::Agy
                        && prev.agy_orchestrator.is_some()
                        && (s
                            .model
                            .as_deref()
                            .is_some_and(starfane_adapters::is_fixed_effort_agy_model)
                            || s.state == SessionState::Suspended
                            || st.model_switch_pins.contains_key(&s.session_id))
                    {
                        s.agy_orchestrator = prev.agy_orchestrator.clone();
                    }
                    if s.state == SessionState::Suspended {
                        if prev.model.is_some() {
                            s.model = prev.model.clone();
                        }
                        if prev.effort.is_some() {
                            s.effort = prev.effort.clone();
                        }
                        if prev.service_tier.is_some() {
                            s.service_tier = prev.service_tier.clone();
                        }
                        if prev.agy_orchestrator.is_some() {
                            s.agy_orchestrator = prev.agy_orchestrator.clone();
                        }
                        if s.transcript_path.is_none() && prev.transcript_path.is_some() {
                            s.transcript_path = prev.transcript_path.clone();
                        }
                        if s.metrics.is_none() && prev.metrics.is_some() {
                            s.metrics = prev.metrics.clone();
                        }
                        if prev.suspended_at_ms.is_some() {
                            s.suspended_at_ms = prev.suspended_at_ms;
                        }
                    } else if let Some(pin) = st.model_switch_pins.get(&s.session_id) {
                        if now_ms.saturating_sub(pin.switched_at_ms) < 5_000
                            || (pin.inplace_slash && s.model == pin.prev_model)
                        {
                            s.model = prev.model.clone();
                            s.effort = prev.effort.clone();
                            s.service_tier = prev.service_tier.clone();
                            s.agy_orchestrator = prev.agy_orchestrator.clone();
                        }
                    }
                    if matches!(prev.state, SessionState::Working | SessionState::Starting)
                        && matches!(
                            s.state,
                            SessionState::Idle
                                | SessionState::NeedsPermission
                                | SessionState::NeedsInput
                                | SessionState::Error
                        )
                    {
                        if let Some(ref p) = s.pane {
                            let (_, raw_pane) = starfane_tmux::split_host_prefix(p.as_str());
                            let local_pane = PaneId::new(raw_pane);
                            if !transitioned_local_panes.contains(&local_pane) {
                                transitioned_local_panes.push(local_pane);
                            }
                        }
                    }
                }
                // Zero-install SSH discovery may stamp fresh poll timestamps on subagents or
                // re-parsed metrics; preserve stable timestamps when meaningful fields did not
                // change so we never trigger endless fsync/SSE floods or reset idle timers.
                if kind == HostKind::Ssh {
                    if let Some(prev) = st.sessions.get(&s.session_id) {
                        if s.state == SessionState::Idle
                            && s.last_error.is_none()
                            && !s.is_subagent
                            && prev.state == SessionState::Error
                        {
                            ssh_idle_resets.push(s.session_id.clone());
                        }
                        if prev.state == s.state
                            && prev.last_error == s.last_error
                            && s.recovery.is_none()
                        {
                            s.recovery = prev.recovery.clone();
                        }
                        let same_metrics =
                            metrics::metrics_meaningfully_equal(&prev.metrics, &s.metrics);
                        if same_metrics {
                            s.metrics = prev.metrics.clone();
                        }
                        if prev.state == s.state {
                            s.state_since_ms = prev.state_since_ms;
                            let same_meta = prev.agent == s.agent
                                && prev.pane == s.pane
                                && prev.cwd == s.cwd
                                && prev.git_root == s.git_root
                                && prev.model == s.model
                                && prev.effort == s.effort
                                && prev.service_tier == s.service_tier
                                && prev.agy_orchestrator == s.agy_orchestrator
                                && prev.tmux_target == s.tmux_target
                                && prev.tmux_label == s.tmux_label
                                && prev.host_display_name == s.host_display_name
                                && prev.mux_kind == s.mux_kind
                                && prev.transcript_path == s.transcript_path
                                && prev.last_error == s.last_error
                                && prev.recovery == s.recovery
                                && prev.subagent_count == s.subagent_count
                                && prev.active_subagents == s.active_subagents
                                && prev.resume_id == s.resume_id
                                && prev.suspended_at_ms == s.suspended_at_ms
                                && same_metrics;
                            if same_meta {
                                s.last_event_ms = prev.last_event_ms;
                            }
                        }
                    }
                }
                let prev_opt = st.sessions.get(&s.session_id);
                let has_usage_signal = s.transcript_path.is_some()
                    || s.metrics.as_ref().is_some_and(|m| {
                        m.total_input_tokens.is_some() || m.total_output_tokens.is_some()
                    });
                if prev_opt != Some(&s) {
                    if has_usage_signal {
                        remote_usage_records.push(s.clone());
                    }
                    st.sessions.insert(s.session_id.clone(), s.clone());
                    updated_sessions.push(s);
                    changed = true;
                } else if !is_partial && has_usage_signal {
                    remote_usage_records.push(s.clone());
                }
            }

            // Transition previously live remote sessions that disappeared from a HEALTHY host.
            // Skipped for partial dirty-pane push snapshots so non-dirty sibling sessions remain live.
            // Preserve `SessionState::Suspended` SSH sessions while their remote pane stays alive,
            // EXCEPT paneless discovered Desktop archives whose `resume_id` / `transcript_path`
            // has now been claimed by a live pane-backed session on the same host.
            if !is_partial {
                let mut pane_claimed_resume_ids: HashSet<String> = HashSet::new();
                let mut pane_claimed_transcripts: HashSet<String> = HashSet::new();
                for ls in st.sessions.values() {
                    if ls.effective_host_id() == hid.as_str()
                        && ls.state != SessionState::Ended
                        && ls.pane.is_some()
                        && live_ids.contains(&ls.session_id)
                    {
                        if let Some(ref rid) = ls.resume_id {
                            pane_claimed_resume_ids.insert(rid.clone());
                        }
                        if let Some(ref tp) = ls.transcript_path {
                            pane_claimed_transcripts.insert(tp.clone());
                        }
                    }
                }
                let gone: Vec<SessionId> = st
                    .sessions
                    .iter()
                    .filter(|(sid, s)| {
                        if s.effective_host_id() != hid.as_str()
                            || s.state == SessionState::Ended
                            || live_ids.contains(*sid)
                        {
                            return false;
                        }
                        let claimed_by_live_pane = s.pane.is_none()
                            && s.discovered_only
                            && s.rollover_to.is_none()
                            && (s
                                .resume_id
                                .as_deref()
                                .is_some_and(|r| pane_claimed_resume_ids.contains(r))
                                || s.transcript_path
                                    .as_deref()
                                    .is_some_and(|t| pane_claimed_transcripts.contains(t)));
                        if kind == HostKind::Ssh
                            && s.state == SessionState::Suspended
                            && !claimed_by_live_pane
                            && (s
                                .pane
                                .as_ref()
                                .is_some_and(|p| snap.live_pane_ids.contains(p))
                                || (s.pane.is_none()
                                    && (s.rollover_to.is_some()
                                        || s.resume_id.is_some()
                                        || s.transcript_path.is_some())))
                        {
                            return false;
                        }
                        true
                    })
                    .map(|(sid, _)| sid.clone())
                    .collect();
                for sid in gone {
                    let keep_for_claim = st.sessions.get(&sid).is_some_and(|s| {
                        !s.is_subagent && (!s.discovered_only || s.transcript_path.is_some())
                    });
                    if keep_for_claim {
                        if let Some(old) = st.sessions.get_mut(&sid) {
                            old.state = SessionState::Ended;
                            old.state_since_ms = now_ms;
                            old.last_event_ms = now_ms;
                            old.last_error = None;
                            old.active_subagents = 0;
                            updated_sessions.push(old.clone());
                            changed = true;
                        }
                    } else if let Some(mut old) = st.sessions.remove(&sid) {
                        old.state = SessionState::Ended;
                        old.state_since_ms = now_ms;
                        old.last_event_ms = now_ms;
                        old.last_error = None;
                        old.active_subagents = 0;
                        updated_sessions.push(old);
                        changed = true;
                    }
                }
            }

            if prune_feishu_unread_for_state(&mut st) {
                changed = true;
            }

            let live_mux_session_count = st
                .sessions
                .values()
                .filter(|s| {
                    !s.is_subagent
                        && s.state != SessionState::Ended
                        && s.pane.is_some()
                        && s.effective_host_id() == hid.as_str()
                })
                .count();
            snap.host.session_count = st
                .sessions
                .values()
                .filter(|s| {
                    !s.is_subagent
                        && s.state != SessionState::Ended
                        && s.effective_host_id() == hid.as_str()
                })
                .count();
            let prev_host = st.hosts.get(hid);
            if snap.host.rtt_ms.is_none() {
                snap.host.rtt_ms = provider
                    .rtt_ms()
                    .or_else(|| prev_host.and_then(|p| p.rtt_ms));
            }
            if snap.host.sync_ms.is_none() {
                snap.host.sync_ms = provider
                    .sync_ms()
                    .or_else(|| prev_host.and_then(|p| p.sync_ms));
            }
            snap.host.retry_paused = provider.is_retry_paused();
            snap.host.has_ssh_target =
                self.host_has_ssh_target(hid.as_str()) || snap.host.has_ssh_target;
            snap.host.auto_suspend_idle_mins =
                self.host_auto_suspend_mins(hid.as_str(), kind, snap.host.auto_suspend_idle_mins);
            let host_diff = force_publish_host
                || prev_host.is_none_or(|p| {
                    p.status != snap.host.status
                        || p.error != snap.host.error
                        || p.active_endpoint != snap.host.active_endpoint
                        || p.display_name != snap.host.display_name
                        || p.session_count != snap.host.session_count
                        || p.rtt_ms != snap.host.rtt_ms
                        || p.sync_ms != snap.host.sync_ms
                        || p.next_retry_ms != snap.host.next_retry_ms
                        || p.retry_paused != snap.host.retry_paused
                        || p.has_ssh_target != snap.host.has_ssh_target
                        || p.auto_suspend_idle_mins != snap.host.auto_suspend_idle_mins
                        || p.available_agents != snap.host.available_agents
                });
            updated_host = host_diff.then(|| snap.host.clone());
            maybe_auto_restore = !is_partial
                && kind == HostKind::Ssh
                && snap.host.status == HostStatus::Online
                && live_mux_session_count == 0
                && snap.live_pane_ids.is_empty()
                && provider.auto_restore_on_reboot();
            st.hosts.insert(hid.clone(), snap.host);
        }

        if changed {
            self.mark_dirty();
            for s in updated_sessions {
                self.publish_session(s);
            }
            self.refresh_attention();
        }
        if !peer_handoff_statuses.is_empty() {
            let _ = self.reconcile_peer_handoff_statuses(hid, &peer_handoff_statuses);
        }
        if let Some(host) = updated_host {
            self.publish_host(host);
        }
        for rs in remote_usage_records {
            self.record_remote_session_usage(&rs).await;
        }

        for delta in snap.output_deltas {
            self.broadcast_remote_output_event(hid, delta);
        }

        if !snap.events.is_empty() {
            for ev in snap.events {
                self.publish(|seq| DaemonEvent::Event {
                    seq,
                    event: ev.clone(),
                });
                let sess_opt = lock(&self.inner.state)
                    .sessions
                    .get(&ev.session_id)
                    .cloned();
                if let Some(sess) = sess_opt {
                    let is_sub = sess.is_subagent || ev.subagent_id.is_some();
                    let mut handled_transient = false;
                    if !is_sub && ev.kind == EventKind::Error {
                        if let Some(detected) = ev
                            .detail
                            .error
                            .as_deref()
                            .and_then(|err| starfane_tmux::classify_error_text(ev.agent, err))
                        {
                            handled_transient = true;
                            self.observe_transient_error(
                                &sess.session_id,
                                detected,
                                ev.ts_ms,
                                true,
                            )
                            .await;
                        }
                    }
                    if !handled_transient {
                        self.on_session_event(&sess, &ev, None, is_sub).await;
                    }
                    if !is_sub && ev.kind == EventKind::TurnComplete {
                        self.on_session_turn_complete_recovery(&sess.session_id);
                    }
                }
            }
            self.refresh_attention();
        }
        for sid in ssh_idle_resets {
            self.on_session_turn_complete_recovery(&sid);
        }
        if maybe_auto_restore {
            Box::pin(self.maybe_auto_restore_remote_host(hid)).await;
        }
        transitioned_local_panes
    }

    fn apply_remote_sync_error(
        &self,
        hid: &HostId,
        display: String,
        provider: &dyn NodeProvider,
        err: String,
        force_publish_host: bool,
    ) {
        // Graceful degradation: update circuit status (`Degraded` -> `Offline`) & backoff,
        // NEVER mark existing remote sessions `Ended`!
        log::debug!("remote host {hid} sync degraded: {err}");
        let cb_status = provider.circuit_status();
        let status = if cb_status == HostStatus::Online {
            HostStatus::Degraded
        } else {
            cb_status
        };
        let next_retry_ms = provider.next_retry_ms();
        let retry_paused = provider.is_retry_paused();
        let rtt_ms = provider.rtt_ms();
        let sync_ms = provider.sync_ms();
        let kind = provider.kind();

        let publish_rec = {
            let mut st = lock(&self.inner.state);
            let prev = st.hosts.get(hid).cloned();
            let display_name = st.host_display_names.get(hid).cloned().unwrap_or(display);
            let count = st
                .sessions
                .values()
                .filter(|s| {
                    !s.is_subagent
                        && s.state != SessionState::Ended
                        && s.effective_host_id() == hid.as_str()
                })
                .count();
            let degraded = HostRecord {
                id: hid.clone(),
                display_name,
                kind,
                status,
                active_endpoint: prev.as_ref().and_then(|p| p.active_endpoint.clone()),
                last_seen_ms: prev.as_ref().and_then(|p| p.last_seen_ms),
                error: Some(err),
                session_count: count,
                rtt_ms: rtt_ms.or_else(|| prev.as_ref().and_then(|p| p.rtt_ms)),
                sync_ms: sync_ms.or_else(|| prev.as_ref().and_then(|p| p.sync_ms)),
                next_retry_ms,
                retry_paused,
                has_ssh_target: prev
                    .as_ref()
                    .map(|p| p.has_ssh_target)
                    .unwrap_or_else(|| self.host_has_ssh_target(hid.as_str())),
                auto_suspend_idle_mins: self.host_auto_suspend_mins(
                    hid.as_str(),
                    kind,
                    prev.as_ref().and_then(|p| p.auto_suspend_idle_mins),
                ),
                available_agents: prev
                    .as_ref()
                    .map(|p| p.available_agents.clone())
                    .unwrap_or_default(),
            };
            let diff = force_publish_host
                || prev.as_ref().is_none_or(|p| {
                    p.status != degraded.status
                        || p.error != degraded.error
                        || p.session_count != degraded.session_count
                        || p.rtt_ms != degraded.rtt_ms
                        || p.sync_ms != degraded.sync_ms
                        || p.next_retry_ms != degraded.next_retry_ms
                        || p.retry_paused != degraded.retry_paused
                        || p.display_name != degraded.display_name
                });
            st.hosts.insert(hid.clone(), degraded.clone());
            diff.then_some(degraded)
        };
        if let Some(host) = publish_rec {
            self.publish_host(host);
        }
    }

    /// Reset a remote host's circuit breaker and execute an immediate probe (`POST /api/hosts/{id}/probe`).
    pub async fn probe_host(&self, host_id: &str) -> Result<HostProbeOutcome, ApiError> {
        let trimmed = host_id.trim();
        if trimmed.is_empty() || trimmed == LOCAL_HOST_ID {
            return Err(ApiError::not_found(format!(
                "unknown remote host {trimmed:?}"
            )));
        }
        let hid = HostId::new(trimmed);
        let provider = self
            .remote_node(&hid)
            .ok_or_else(|| ApiError::not_found(format!("unknown remote host {trimmed}")))?;

        let mut outcome = provider.probe_now().await?;
        if let Some(snap) = outcome.snapshot.take() {
            self.apply_remote_snapshot(&hid, provider.as_ref(), snap, true, false)
                .await;
        } else {
            let display = {
                let st = lock(&self.inner.state);
                st.host_display_names
                    .get(&hid)
                    .cloned()
                    .unwrap_or_else(|| provider.default_display_name().to_string())
            };
            let err = outcome
                .error
                .clone()
                .unwrap_or_else(|| format!("host {hid} probe failed"));
            self.apply_remote_sync_error(&hid, display, provider.as_ref(), err, true);
        }

        if let Some(wake) = self.remote_wake_for(&hid) {
            wake.notify_one();
        }
        Ok(outcome)
    }

    /// Pause automatic background reconnect retries for a remote host (`POST /api/hosts/{id}/pause`).
    pub async fn pause_host_retry(&self, host_id: &str) -> Result<HostRecord, ApiError> {
        let trimmed = host_id.trim();
        if trimmed.is_empty() || trimmed == LOCAL_HOST_ID {
            return Err(ApiError::not_found(format!(
                "unknown remote host {trimmed:?}"
            )));
        }
        let hid = HostId::new(trimmed);
        let provider = self
            .remote_node(&hid)
            .ok_or_else(|| ApiError::not_found(format!("unknown remote host {trimmed}")))?;

        provider.set_retry_paused(true);

        let rec = {
            let mut st = lock(&self.inner.state);
            let display = st
                .host_display_names
                .get(&hid)
                .cloned()
                .unwrap_or_else(|| provider.default_display_name().to_string());
            let count = st
                .sessions
                .values()
                .filter(|s| {
                    !s.is_subagent
                        && s.state != SessionState::Ended
                        && s.effective_host_id() == hid.as_str()
                })
                .count();
            let prev = st.hosts.get(&hid).cloned();
            let cb_status = provider.circuit_status();
            let status =
                prev.as_ref()
                    .map(|p| p.status)
                    .unwrap_or(if cb_status == HostStatus::Online {
                        HostStatus::Offline
                    } else {
                        cb_status
                    });
            let rec = HostRecord {
                id: hid.clone(),
                display_name: display,
                kind: provider.kind(),
                status,
                active_endpoint: prev.as_ref().and_then(|p| p.active_endpoint.clone()),
                last_seen_ms: prev.as_ref().and_then(|p| p.last_seen_ms),
                error: prev.as_ref().and_then(|p| p.error.clone()),
                session_count: count,
                rtt_ms: provider.rtt_ms(),
                sync_ms: provider.sync_ms(),
                next_retry_ms: None,
                retry_paused: true,
                has_ssh_target: prev
                    .as_ref()
                    .map(|p| p.has_ssh_target)
                    .unwrap_or_else(|| self.host_has_ssh_target(hid.as_str())),
                auto_suspend_idle_mins: self.host_auto_suspend_mins(
                    hid.as_str(),
                    provider.kind(),
                    prev.as_ref().and_then(|p| p.auto_suspend_idle_mins),
                ),
                available_agents: prev
                    .as_ref()
                    .map(|p| p.available_agents.clone())
                    .unwrap_or_default(),
            };
            st.hosts.insert(hid.clone(), rec.clone());
            rec
        };
        self.publish_host(rec.clone());
        if let Some(wake) = self.remote_wake_for(&hid) {
            wake.notify_one();
        }
        Ok(rec)
    }

    /// Best-effort non-blocking upload pre-staging onto a configured remote host.
    /// Logs warnings explicitly via `log::warn!`; never panics or swallows silently.
    pub async fn stage_upload_for_host(&self, host_id: &str, name: String, local_path: PathBuf) {
        let trimmed = host_id.trim();
        if trimmed.is_empty() || trimmed == LOCAL_HOST_ID {
            return;
        }
        let hid = HostId::new(trimmed);
        let Some(provider) = self.remote_node(&hid) else {
            log::warn!("stage_upload_for_host: unknown remote host {trimmed:?}");
            return;
        };
        let files = vec![(name.clone(), local_path.clone())];
        if let Err(e) = provider.stage_input_files(&files).await {
            log::warn!(
                "background upload pre-stage to host {hid} failed for {name} ({}): {}",
                local_path.display(),
                e.message
            );
        }
    }

    /// Build typed `/api/state` payload under ONE `Mutex<State>` acquisition and project
    /// `SessionMetrics` unless `include_recent_turns` is requested.
    async fn build_state_api_data(&self, include_recent_turns: bool) -> StateApiData<'_> {
        let has_user_font = crate::web::has_user_term_font().await;
        let now_ms = id::now_ms();
        let mutes = self.mute_snapshot();
        let feishu_muted_until_ms =
            mutes.effective_mute_until(crate::notify::DEFAULT_FEISHU_NOTIFIER_ID, now_ms);
        let notifiers = self.inner.notify_router.list_statuses(&mutes, now_ms);
        let any_muted = mutes.any_muted(now_ms);
        let today_usage = self.today_usage();
        let quota_snapshots = self.quota_snapshots_map();
        let memory_count = self.memory_active_count();
        let memory_sync = self.memory_sync_status();

        let (
            sessions,
            pipelines,
            attention,
            handoff_statuses,
            hosts,
            auto_spawned_ids,
            discovery_policy,
            event_seq,
        ) = {
            let st = lock(&self.inner.state);
            let sessions: Vec<SessionRecord> = st
                .sessions
                .values()
                .filter(|s| !(s.is_subagent && s.state == SessionState::Ended))
                .map(|s| {
                    if include_recent_turns {
                        s.clone()
                    } else {
                        let mut out = s.clone();
                        if let Some(ref m) = out.metrics {
                            out.metrics = Some(m.summary_projection());
                        }
                        out
                    }
                })
                .collect();
            let pipelines: Vec<PipelineSpec> = st.pipelines.values().cloned().collect();
            let attention = compute_attention(&st);
            let handoff_statuses = Self::collect_handoff_statuses_from_state(&st);
            let hosts = self.hosts_from_state(&st);
            let mut auto_ids: Vec<String> = st
                .sessions
                .values()
                .filter(|s| {
                    !s.is_subagent
                        && s.state != SessionState::Ended
                        && st.is_session_auto_spawned(s)
                })
                .map(|s| s.session_id.as_str().to_string())
                .collect();
            auto_ids.sort();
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
            let policy = DiscoveryPolicyView {
                global_auto_suspend_idle_mins: self.inner.cfg.discovery.auto_suspend_idle_mins,
                auto_spawned_idle_suspend_mins: ov_mins
                    .unwrap_or(self.inner.cfg.discovery.auto_spawned_idle_suspend_mins),
                auto_spawned_max_awake_idle_per_host: ov_cap.unwrap_or(
                    self.inner
                        .cfg
                        .discovery
                        .auto_spawned_max_awake_idle_per_host,
                ),
                auto_spawned_suspended_archive_hours: ov_archive_hours.unwrap_or(
                    self.inner
                        .cfg
                        .discovery
                        .auto_spawned_suspended_archive_hours,
                ),
            };
            (
                sessions,
                pipelines,
                attention,
                handoff_statuses,
                hosts,
                auto_ids,
                policy,
                self.inner.seq.load(Ordering::SeqCst),
            )
        };

        let term_font = self.inner.cfg.web.terminal_font.trim();
        let (disk_alerts, agy_db_sizes) = self.disk_alerts_snapshot();
        StateApiData {
            v: PROTO_VERSION,
            version: VERSION,
            started_ms: self.inner.started_ms,
            sessions,
            pipelines,
            attention,
            event_seq,
            handoff_statuses,
            feishu_muted_until_ms,
            global_mute_until_ms: mutes.global_mute_until_ms,
            channel_mutes: mutes.channel_mutes,
            any_muted,
            notifiers,
            hosts,
            agent_policies: &self.inner.cfg.agents,
            custom_agents: self.inner.cfg.resolved_custom_agents(),
            terminal_font: (!term_font.is_empty()).then_some(term_font),
            has_user_term_font: has_user_font,
            lang: self.inner.cfg.web.effective_lang(),
            today_usage,
            quota_snapshots,
            memory_count,
            memory_sync,
            ui_hash: crate::web::embedded_ui_hash(),
            uptime_ms: now_ms.saturating_sub(self.started_ms()),
            auto_spawned_ids,
            discovery_policy,
            disk_alerts,
            agy_db_sizes,
        }
    }

    /// Direct JSON byte serialization of `{"ok":true,"data":...}` for `GET /api/state`
    /// without building an intermediate `serde_json::Value` tree.
    pub async fn state_json_response_bytes(
        &self,
        include_recent_turns: bool,
    ) -> Result<Vec<u8>, ApiError> {
        #[derive(serde::Serialize)]
        struct OkEnvelope<T> {
            ok: bool,
            data: T,
        }
        let data = self.build_state_api_data(include_recent_turns).await;
        serde_json::to_vec(&OkEnvelope { ok: true, data })
            .map_err(|e| ApiError::internal(format!("serialize state: {e}")))
    }

    /// State snapshot as JSON (summary projection; kept for internal `DaemonCommand::GetState`).
    pub async fn state_json(&self) -> serde_json::Value {
        let data = self.build_state_api_data(false).await;
        serde_json::to_value(&data).unwrap_or_else(|_| serde_json::json!({}))
    }

    /// Return full `SessionMetrics` (including up to 20 `recent_turns`) for the session detail
    /// drawer, transparently proxying Peer hosts if summary state omitted `recent_turns`.
    pub async fn session_metrics_detail(
        &self,
        sid: &SessionId,
    ) -> Result<Option<SessionMetrics>, ApiError> {
        let session = lock(&self.inner.state)
            .sessions
            .get(sid)
            .cloned()
            .ok_or_else(|| ApiError::not_found(format!("unknown session {sid}")))?;
        if let Some(ref m) = session.metrics {
            if !m.recent_turns.is_empty() || m.recent_turn_count == 0 {
                return Ok(Some(m.clone()));
            }
        } else {
            return Ok(None);
        }

        if !session.is_local_host() {
            let hid = HostId::new(session.effective_host_id());
            if let Some(provider) = self.remote_node(&hid) {
                if provider.kind() == HostKind::Peer {
                    let raw_sid = state::unqualified_session_id(hid.as_str(), sid);
                    match provider.session_metrics(&raw_sid).await {
                        Ok(Some(hydrated)) => {
                            let mut st = lock(&self.inner.state);
                            if let Some(rec) = st.sessions.get_mut(sid) {
                                rec.metrics = Some(hydrated.clone());
                            }
                            return Ok(Some(hydrated));
                        }
                        Ok(None) => {}
                        Err(e) => {
                            log::debug!(
                                "peer metrics detail fetch failed for {} on {}: {}",
                                sid,
                                hid,
                                e.message
                            );
                        }
                    }
                }
            }
        }

        Ok(session.metrics)
    }

    fn discovery_policy_json_locked(&self, st: &State) -> serde_json::Value {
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
        serde_json::json!({
            "global_auto_suspend_idle_mins": self.inner.cfg.discovery.auto_suspend_idle_mins,
            "auto_spawned_idle_suspend_mins": ov_mins.unwrap_or(self.inner.cfg.discovery.auto_spawned_idle_suspend_mins),
            "auto_spawned_max_awake_idle_per_host": ov_cap.unwrap_or(self.inner.cfg.discovery.auto_spawned_max_awake_idle_per_host),
            "auto_spawned_suspended_archive_hours": ov_archive_hours.unwrap_or(self.inner.cfg.discovery.auto_spawned_suspended_archive_hours),
        })
    }

    pub async fn update_discovery_policy(
        &self,
        idle_suspend_mins: Option<u64>,
        max_awake_idle_per_host: Option<usize>,
        suspended_archive_hours: Option<u64>,
    ) -> Result<serde_json::Value, ApiError> {
        let out = {
            let mut st = lock(&self.inner.state);
            let mut ov = st.auto_spawn_policy_override.clone().unwrap_or_default();
            if let Some(m) = idle_suspend_mins {
                ov.idle_suspend_mins = Some(m.min(24 * 60));
            }
            if let Some(c) = max_awake_idle_per_host {
                ov.max_awake_idle_per_host = Some(c.min(100));
            }
            if let Some(h) = suspended_archive_hours {
                ov.suspended_archive_hours = Some(h.min(30 * 24));
            }
            st.auto_spawn_policy_override = Some(ov);
            self.discovery_policy_json_locked(&st)
        };
        self.mark_dirty();
        self.flush_snapshot_async().await;
        self.sweep_idle_auto_suspend().await;
        Ok(out)
    }

    pub async fn batch_sessions(
        &self,
        action: &str,
        session_ids: &[SessionId],
    ) -> Result<serde_json::Value, ApiError> {
        if session_ids.len() > 200 {
            return Err(ApiError::bad_request(
                "batch action supports at most 200 sessions at once",
            ));
        }
        let mode = match action.trim() {
            "suspend_idle" => "suspend_idle",
            "close_suspended" => "close_suspended",
            other => {
                return Err(ApiError::bad_request(format!(
                    "unknown batch action {other:?}; expected suspend_idle or close_suspended"
                )));
            }
        };
        let mut ok_ids: Vec<String> = Vec::new();
        let mut skipped_ids: Vec<String> = Vec::new();
        let mut failed: Vec<serde_json::Value> = Vec::new();
        let mut seen: HashSet<SessionId> = HashSet::new();

        for sid in session_ids {
            if !seen.insert(sid.clone()) {
                continue;
            }
            let eligible = {
                let st = lock(&self.inner.state);
                st.sessions.get(sid).map(|s| {
                    if s.is_subagent || s.pane.is_none() || s.state == SessionState::Ended {
                        return false;
                    }
                    match mode {
                        "suspend_idle" => {
                            !s.agent.is_shell()
                                && s.state == SessionState::Idle
                                && self.resolve_session_resume_id(s).is_some()
                        }
                        "close_suspended" => {
                            s.state == SessionState::Suspended && s.rollover_to.is_none()
                        }
                        _ => false,
                    }
                })
            };
            match eligible {
                None | Some(false) => {
                    skipped_ids.push(sid.as_str().to_string());
                    continue;
                }
                Some(true) => {}
            }
            let res = match mode {
                "suspend_idle" => self.suspend_session(sid, false).await,
                "close_suspended" => self.close_session_window(sid).await,
                _ => unreachable!(),
            };
            match res {
                Ok(_) => ok_ids.push(sid.as_str().to_string()),
                Err(e) => failed.push(serde_json::json!({
                    "session_id": sid.as_str(),
                    "error": e.message,
                })),
            }
        }
        Ok(serde_json::json!({
            "action": mode,
            "ok_ids": ok_ids,
            "skipped_ids": skipped_ids,
            "failed": failed,
        }))
    }

    pub fn snapshot(&self) -> StateSnapshot {
        let st = lock(&self.inner.state);
        let (disk_alerts, agy_db_sizes) = self.disk_alerts_snapshot();
        StateSnapshot {
            v: PROTO_VERSION,
            version: VERSION.to_string(),
            started_ms: self.inner.started_ms,
            sessions: st.sessions.values().cloned().collect(),
            pipelines: st.pipelines.values().cloned().collect(),
            attention: compute_attention(&st),
            event_seq: self.inner.seq.load(Ordering::SeqCst),
            handoff_statuses: Self::collect_handoff_statuses_from_state(&st),
            disk_alerts,
            agy_db_sizes,
        }
    }

    pub fn subscribe_shutdown(&self) -> watch::Receiver<bool> {
        self.inner.shutdown_tx.subscribe()
    }

    /// Snapshot live Mutagen sync overview merged with persisted Starfane sync metadata.
    pub async fn sync_overview(&self) -> crate::sync::SyncOverview {
        let managed: Vec<crate::sync::ManagedSyncRecord> =
            lock(&self.inner.state).syncs.values().cloned().collect();
        self.inner
            .sync_client
            .overview(&managed, id::now_ms())
            .await
    }

    /// Create and persist a bidirectional Mutagen sync session bound to a remote Starfane session.
    pub async fn create_sync_for_session(
        &self,
        session_id: &SessionId,
        local_path: &str,
        remote_path: Option<&str>,
        extra_ignores: Vec<String>,
    ) -> Result<crate::sync::SyncRuntimeSnapshot, ApiError> {
        let local_trimmed = local_path.trim();
        if local_trimmed.is_empty() {
            return Err(ApiError::bad_request("local_path cannot be empty"));
        }
        let (host_id, eff_remote) = {
            let st = lock(&self.inner.state);
            let s = st
                .sessions
                .get(session_id)
                .ok_or_else(|| ApiError::not_found(format!("session {session_id}")))?;
            if s.is_subagent {
                return Err(ApiError::bad_request(
                    "cannot create mutagen sync for a subagent session",
                ));
            }
            if s.state == SessionState::Ended {
                return Err(ApiError::bad_request(
                    "cannot create mutagen sync for an ended session",
                ));
            }
            if st.syncs.values().any(|r| r.session_id == *session_id) {
                return Err(ApiError::new(
                    ErrorCode::Conflict,
                    format!("session {session_id} already has an active sync; detach it first"),
                ));
            }
            let host_id = HostId::new(s.effective_host_id());
            if host_id.as_str() == LOCAL_HOST_ID {
                return Err(ApiError::bad_request(
                    "mutagen sync requires a remote session (local sessions cannot sync to themselves)",
                ));
            }
            let eff_remote = remote_path
                .map(str::trim)
                .filter(|p| !p.is_empty())
                .map(str::to_string)
                .or_else(|| {
                    s.cwd
                        .as_deref()
                        .map(str::trim)
                        .filter(|p| !p.is_empty())
                        .map(str::to_string)
                })
                .ok_or_else(|| {
                    ApiError::bad_request("session has no working directory for remote_path")
                })?;
            (host_id, eff_remote)
        };

        let ssh_target = self
            .node_config_for(host_id.as_str())
            .map(|n| n.ssh_target.trim().to_string())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                ApiError::bad_request(format!(
                    "host {host_id} has no ssh_target configured; set nodes[].ssh_target for Mutagen sync"
                ))
            })?;

        let req = crate::sync::CreateSyncRequest {
            session_id: session_id.clone(),
            host_id,
            ssh_target,
            local_path: local_trimmed.to_string(),
            remote_path: eff_remote,
            extra_ignores,
            workspace_host: None,
            workspace_group: None,
        };
        let rec = self
            .inner
            .sync_client
            .create_sync(&req)
            .await
            .map_err(map_sync_exec_err)?;

        lock(&self.inner.state)
            .syncs
            .insert(rec.id.clone(), rec.clone());
        self.mark_dirty();
        self.flush_snapshot_async().await;

        Ok(self.snapshot_for_sync_record(&rec).await)
    }

    /// Pause a managed Mutagen sync session.
    pub async fn pause_sync(
        &self,
        sync_id: &str,
    ) -> Result<crate::sync::SyncRuntimeSnapshot, ApiError> {
        let rec = self.find_managed_sync(sync_id)?;
        self.inner
            .sync_client
            .pause_sync(&rec.id)
            .await
            .map_err(map_sync_exec_err)?;
        Ok(self.snapshot_for_sync_record(&rec).await)
    }

    /// Resume a managed Mutagen sync session and clear any `paused_by_suspend` flag.
    pub async fn resume_sync(
        &self,
        sync_id: &str,
    ) -> Result<crate::sync::SyncRuntimeSnapshot, ApiError> {
        let mut rec = self.find_managed_sync(sync_id)?;
        self.inner
            .sync_client
            .resume_sync(&rec.id)
            .await
            .map_err(map_sync_exec_err)?;
        let cleared = {
            let mut st = lock(&self.inner.state);
            if let Some(entry) = st.syncs.get_mut(&rec.id) {
                if entry.paused_by_suspend {
                    entry.paused_by_suspend = false;
                    rec.paused_by_suspend = false;
                    true
                } else {
                    false
                }
            } else {
                false
            }
        };
        if cleared {
            self.mark_dirty();
            self.flush_snapshot_async().await;
        }
        Ok(self.snapshot_for_sync_record(&rec).await)
    }

    /// Flush pending changes on a managed Mutagen sync session.
    pub async fn flush_sync(
        &self,
        sync_id: &str,
    ) -> Result<crate::sync::SyncRuntimeSnapshot, ApiError> {
        let rec = self.find_managed_sync(sync_id)?;
        self.inner
            .sync_client
            .flush_sync(&rec.id)
            .await
            .map_err(map_sync_exec_err)?;
        Ok(self.snapshot_for_sync_record(&rec).await)
    }

    /// Delete a managed Mutagen sync record and terminate the underlying Mutagen session unless
    /// another managed record shares its endpoint.
    pub async fn delete_sync(&self, sync_id: &str) -> Result<serde_json::Value, ApiError> {
        let key = sync_id.trim();
        if key.is_empty() {
            return Err(ApiError::bad_request("sync id cannot be empty"));
        }
        let (all, rec) = {
            let mut st = lock(&self.inner.state);
            let all: Vec<crate::sync::ManagedSyncRecord> = st.syncs.values().cloned().collect();
            let rec = st
                .syncs
                .remove(key)
                .ok_or_else(|| ApiError::not_found(format!("sync {key}")))?;
            (all, rec)
        };
        self.mark_dirty();
        self.flush_snapshot_async().await;

        let terminated_mutagen = if !crate::sync::is_shared_sync_endpoint(&all, &rec) {
            match self.inner.sync_client.terminate_sync(&rec.id).await {
                Ok(()) => true,
                Err(err) => {
                    let lower = err.to_ascii_lowercase();
                    if lower.contains("mutagen binary not found")
                        || lower.contains("not found")
                        || lower.contains("unable to locate")
                        || lower.contains("does not exist")
                        || lower.contains("no matching")
                    {
                        log::debug!(
                            "delete_sync: ignoring missing mutagen session {}: {err}",
                            rec.id
                        );
                    } else {
                        log::warn!(
                            "delete_sync: failed to terminate mutagen sync {}: {err}",
                            rec.id
                        );
                    }
                    false
                }
            }
        } else {
            false
        };

        Ok(serde_json::json!({
            "deleted": true,
            "id": rec.id,
            "terminated_mutagen": terminated_mutagen,
        }))
    }

    fn find_managed_sync(&self, sync_id: &str) -> Result<crate::sync::ManagedSyncRecord, ApiError> {
        let key = sync_id.trim();
        if key.is_empty() {
            return Err(ApiError::bad_request("sync id cannot be empty"));
        }
        lock(&self.inner.state)
            .syncs
            .get(key)
            .cloned()
            .ok_or_else(|| ApiError::not_found(format!("sync {key}")))
    }

    async fn snapshot_for_sync_record(
        &self,
        rec: &crate::sync::ManagedSyncRecord,
    ) -> crate::sync::SyncRuntimeSnapshot {
        let overview = self.sync_overview().await;
        overview
            .syncs
            .into_iter()
            .find(|s| s.id == rec.id)
            .unwrap_or_else(|| {
                crate::sync::merge_snapshots(std::slice::from_ref(rec), &[], id::now_ms())
                    .into_iter()
                    .next()
                    .expect("single managed record produces one snapshot")
            })
    }

    /// Resolve/ensure the remote mirror directory, start Mutagen bidirectional sync, and perform
    /// a bounded initial flush BEFORE launching the remote agent CLI.
    pub async fn prepare_workspace_sync_before_spawn(
        &self,
        host_id: Option<&HostId>,
        sync_local_dir: &str,
        remote_dir_hint: Option<&str>,
        workspace_host: Option<&str>,
        workspace_group: Option<&str>,
    ) -> Result<PreparedWorkspaceSync, ApiError> {
        let hid = host_id
            .filter(|h| h.as_str() != LOCAL_HOST_ID)
            .cloned()
            .ok_or_else(|| {
                ApiError::bad_request(
                    "workspace Mutagen sync requires selecting a remote compute host",
                )
            })?;
        let local_trimmed = sync_local_dir.trim();
        if local_trimmed.is_empty() {
            return Err(ApiError::bad_request("sync_local_dir cannot be empty"));
        }
        if local_trimmed.starts_with('-')
            || local_trimmed.chars().any(|c| c == '\0' || c.is_control())
        {
            return Err(ApiError::bad_request(format!(
                "invalid local workspace path {local_trimmed:?}"
            )));
        }
        let canon_local_pb = std::fs::canonicalize(local_trimmed).map_err(|e| {
            ApiError::bad_request(format!(
                "local workspace directory {local_trimmed:?} does not exist or is unreadable: {e}"
            ))
        })?;
        if !canon_local_pb.is_dir() {
            return Err(ApiError::bad_request(format!(
                "local workspace path {local_trimmed:?} must be a directory"
            )));
        }
        let canon_local = canon_local_pb.to_string_lossy().into_owned();

        let ssh_target = self
            .node_config_for(hid.as_str())
            .map(|n| n.ssh_target.trim().to_string())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                ApiError::bad_request(format!(
                    "host {hid} has no ssh_target configured; set nodes[].ssh_target for Mutagen sync"
                ))
            })?;

        if self.inner.sync_client.probe_version().await.is_none() {
            return Err(ApiError::bad_request(
                "Mutagen is not installed or unavailable on Hub; install with `brew install mutagen-io/mutagen/mutagen`",
            ));
        }

        let explicit_remote = remote_dir_hint
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let dir_script = if let Some(ref raw) = explicit_remote {
            if raw.starts_with('-') || raw.chars().any(|c| c == '\0' || c.is_control()) {
                return Err(ApiError::bad_request(format!(
                    "invalid remote target directory {raw:?}"
                )));
            }
            if Path::new(raw)
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
            {
                return Err(ApiError::bad_request(
                    "remote target directory cannot contain '..' segments",
                ));
            }
            let raw_q = git_diff::shell_single_quote(raw);
            format!(
                r#"RAW_DIR={raw_q}
if [ "$RAW_DIR" = "~" ]; then
  TARGET="$HOME"
else
  case "$RAW_DIR" in
    "~/"*) TARGET="$HOME/${{RAW_DIR#~/}}" ;;
    *) TARGET="$RAW_DIR" ;;
  esac
fi
if [ -e "$TARGET" ] && [ ! -d "$TARGET" ]; then
  printf '__SF_DIR_ERR__:not a directory: %s\n' "$TARGET"
  exit 0
fi
mkdir -p "$TARGET" 2>/dev/null || {{ printf '__SF_DIR_ERR__:mkdir failed: %s\n' "$TARGET"; exit 0; }}
CANON=$(cd "$TARGET" 2>/dev/null && pwd -P) || {{ printf '__SF_DIR_ERR__:cannot resolve dir: %s\n' "$TARGET"; exit 0; }}
printf '__SF_DIR_OK__:%s\n' "$CANON"
"#
            )
        } else {
            let folder = crate::sync::derive_remote_mirror_folder_name(&canon_local)
                .map_err(ApiError::bad_request)?;
            let folder_q = git_diff::shell_single_quote(&folder);
            format!(
                r#"TARGET="$HOME/.starfane/synced/"{folder_q}
if [ -e "$TARGET" ] && [ ! -d "$TARGET" ]; then
  printf '__SF_DIR_ERR__:not a directory: %s\n' "$TARGET"
  exit 0
fi
mkdir -p "$TARGET" 2>/dev/null || {{ printf '__SF_DIR_ERR__:mkdir failed: %s\n' "$TARGET"; exit 0; }}
CANON=$(cd "$TARGET" 2>/dev/null && pwd -P) || {{ printf '__SF_DIR_ERR__:cannot resolve dir: %s\n' "$TARGET"; exit 0; }}
printf '__SF_DIR_OK__:%s\n' "$CANON"
"#
            )
        };

        let resolved_remote_dir = self
            .ensure_remote_workspace_dir(&hid, &ssh_target, &dir_script)
            .await?;

        let pre_seed = SessionId::new(format!("{}:pre-{}", hid.as_str(), id::now_ms()));
        let req = crate::sync::CreateSyncRequest {
            session_id: pre_seed,
            host_id: hid,
            ssh_target,
            local_path: canon_local,
            remote_path: resolved_remote_dir.clone(),
            extra_ignores: Vec::new(),
            workspace_host: workspace_host
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            workspace_group: workspace_group
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
        };
        let record = self
            .inner
            .sync_client
            .create_sync(&req)
            .await
            .map_err(map_sync_exec_err)?;

        let sync_warning = self
            .inner
            .sync_client
            .flush_sync_bounded(&record.id, Duration::from_secs(8))
            .await
            .err();

        Ok(PreparedWorkspaceSync {
            record,
            resolved_remote_dir,
            sync_warning,
        })
    }

    /// Symmetrical Mutagen sync when spawning an agent locally (`host_id == "local"`) against
    /// a workspace residing on a remote SSH host (`workspace_host`).
    /// Validates `sync_remote_dir` exists on the remote host, creates `~/.starfane/synced/<folder>`
    /// locally, binds Mutagen sync, and runs a bounded pre-spawn flush.
    pub async fn prepare_remote_workspace_sync_for_local_spawn(
        &self,
        workspace_host: Option<&str>,
        sync_remote_dir: &str,
        local_mirror_hint: Option<&str>,
        workspace_group: Option<&str>,
    ) -> Result<PreparedWorkspaceSync, ApiError> {
        let ws_host_trimmed = workspace_host
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != LOCAL_HOST_ID)
            .ok_or_else(|| {
                ApiError::bad_request(
                    "sync_remote_dir requires selecting a remote workspace_host with ssh_target",
                )
            })?;
        let hid = HostId::new(ws_host_trimmed);
        let remote_trimmed = sync_remote_dir.trim();
        if remote_trimmed.is_empty() {
            return Err(ApiError::bad_request("sync_remote_dir cannot be empty"));
        }
        if remote_trimmed.starts_with('-')
            || remote_trimmed.chars().any(|c| c == '\0' || c.is_control())
        {
            return Err(ApiError::bad_request(format!(
                "invalid remote workspace path {remote_trimmed:?}"
            )));
        }
        if Path::new(remote_trimmed)
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            return Err(ApiError::bad_request(
                "remote workspace path cannot contain '..' segments",
            ));
        }

        let ssh_target = self
            .node_config_for(hid.as_str())
            .map(|n| n.ssh_target.trim().to_string())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                ApiError::bad_request(format!(
                    "host {hid} has no ssh_target configured; set nodes[].ssh_target for Mutagen sync"
                ))
            })?;

        if self.inner.sync_client.probe_version().await.is_none() {
            return Err(ApiError::bad_request(
                "Mutagen is not installed or unavailable on Hub; install with `brew install mutagen-io/mutagen/mutagen`",
            ));
        }

        let raw_q = git_diff::shell_single_quote(remote_trimmed);
        let check_script = format!(
            r#"RAW_DIR={raw_q}
if [ "$RAW_DIR" = "~" ]; then
  TARGET="$HOME"
else
  case "$RAW_DIR" in
    "~/"*) TARGET="$HOME/${{RAW_DIR#~/}}" ;;
    *) TARGET="$RAW_DIR" ;;
  esac
fi
if [ ! -d "$TARGET" ]; then
  printf '__SF_DIR_ERR__:remote workspace directory does not exist: %s\n' "$TARGET"
  exit 0
fi
CANON=$(cd "$TARGET" 2>/dev/null && pwd -P) || {{ printf '__SF_DIR_ERR__:cannot resolve remote dir: %s\n' "$TARGET"; exit 0; }}
printf '__SF_DIR_OK__:%s\n' "$CANON"
"#
        );
        let resolved_remote_dir = self
            .ensure_remote_workspace_dir(&hid, &ssh_target, &check_script)
            .await?;

        let home_dir = self.effective_home_dir().ok_or_else(|| {
            ApiError::internal("cannot determine local HOME for ~/.starfane/synced")
        })?;
        let explicit_local = local_mirror_hint
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let local_target_pb = if let Some(raw) = explicit_local {
            if raw.starts_with('-') || raw.chars().any(|c| c == '\0' || c.is_control()) {
                return Err(ApiError::bad_request(format!(
                    "invalid local mirror path {raw:?}"
                )));
            }
            if Path::new(&raw)
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
            {
                return Err(ApiError::bad_request(
                    "local mirror path cannot contain '..' segments",
                ));
            }
            if raw == "~" {
                home_dir
            } else if let Some(rest) = raw.strip_prefix("~/") {
                home_dir.join(rest)
            } else {
                PathBuf::from(raw)
            }
        } else {
            let folder = crate::sync::derive_remote_mirror_folder_name(&resolved_remote_dir)
                .map_err(ApiError::bad_request)?;
            home_dir.join(".starfane").join("synced").join(folder)
        };
        if local_target_pb.exists() && !local_target_pb.is_dir() {
            return Err(ApiError::bad_request(format!(
                "local mirror path {:?} exists and is not a directory",
                local_target_pb.display()
            )));
        }
        std::fs::create_dir_all(&local_target_pb).map_err(|e| {
            ApiError::internal(format!(
                "failed to create local mirror dir {}: {e}",
                local_target_pb.display()
            ))
        })?;
        let canon_local = std::fs::canonicalize(&local_target_pb)
            .unwrap_or(local_target_pb)
            .to_string_lossy()
            .into_owned();

        let pre_seed = SessionId::new(format!("local:pre-{}", id::now_ms()));
        let req = crate::sync::CreateSyncRequest {
            session_id: pre_seed,
            host_id: hid,
            ssh_target,
            local_path: canon_local.clone(),
            remote_path: resolved_remote_dir,
            extra_ignores: Vec::new(),
            workspace_host: Some(ws_host_trimmed.to_string()),
            workspace_group: workspace_group
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
        };
        let record = self
            .inner
            .sync_client
            .create_sync(&req)
            .await
            .map_err(map_sync_exec_err)?;

        let sync_warning = self
            .inner
            .sync_client
            .flush_sync_bounded(&record.id, Duration::from_secs(8))
            .await
            .err();

        Ok(PreparedWorkspaceSync {
            record,
            resolved_remote_dir: canon_local,
            sync_warning,
        })
    }

    async fn ensure_remote_workspace_dir(
        &self,
        host_id: &HostId,
        ssh_target: &str,
        script: &str,
    ) -> Result<String, ApiError> {
        let provider = self
            .remote_node(host_id)
            .ok_or_else(|| ApiError::not_found(format!("unknown remote host {host_id}")))?;
        let out_opt = provider
            .run_shell_cmd(script, Duration::from_secs(15), false)
            .await?;
        let out = if let Some(o) = out_opt {
            o.into_utf8_lossy()
        } else {
            // Peer node fallback when SSH conduit isn't primary: invoke `ssh` over configured `ssh_target`.
            let child = tokio::process::Command::new("ssh")
                .arg("-o")
                .arg("BatchMode=yes")
                .arg("-o")
                .arg("ConnectTimeout=5")
                .arg(ssh_target)
                .arg("sh")
                .arg("-s")
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .kill_on_drop(true)
                .spawn()
                .map_err(|e| {
                    ApiError::new(
                        ErrorCode::Unavailable,
                        format!("spawn ssh to ensure remote dir on {host_id}: {e}"),
                    )
                })?;
            use tokio::io::AsyncWriteExt;
            let mut child = child;
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(script.as_bytes()).await;
            }
            let output = tokio::time::timeout(Duration::from_secs(15), child.wait_with_output())
                .await
                .map_err(|_| {
                    ApiError::new(
                        ErrorCode::Unavailable,
                        format!("timed out preparing remote workspace dir on {host_id}"),
                    )
                })?
                .map_err(|e| {
                    ApiError::new(
                        ErrorCode::Unavailable,
                        format!("ssh wait failed preparing remote dir on {host_id}: {e}"),
                    )
                })?;
            starfane_tmux::ExecOutput {
                success: output.status.success(),
                code: output.status.code(),
                stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
                stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            }
        };

        for line in out.stdout.lines() {
            if let Some(msg) = line.trim().strip_prefix("__SF_DIR_ERR__:") {
                return Err(ApiError::bad_request(format!(
                    "failed to prepare remote mirror dir on {host_id}: {}",
                    msg.trim()
                )));
            }
            if let Some(dir) = line.trim().strip_prefix("__SF_DIR_OK__:") {
                let trimmed = dir.trim();
                if !trimmed.is_empty() {
                    return Ok(trimmed.to_string());
                }
            }
        }
        Err(ApiError::new(
            ErrorCode::Unavailable,
            format!(
                "remote host {host_id} did not return mirror dir (exit {:?}): {}",
                out.code,
                out.stderr.trim()
            ),
        ))
    }

    /// Bind a pre-created workspace Mutagen sync record to the newly spawned `SessionId` and persist it.
    pub async fn finalize_prepared_workspace_sync(
        &self,
        mut record: crate::sync::ManagedSyncRecord,
        session_id: &SessionId,
    ) -> crate::sync::SyncRuntimeSnapshot {
        record.session_id = session_id.clone();
        lock(&self.inner.state)
            .syncs
            .insert(record.id.clone(), record.clone());
        self.mark_dirty();
        self.flush_snapshot_async().await;
        self.snapshot_for_sync_record(&record).await
    }

    /// Best-effort rollback terminating a pre-created workspace Mutagen sync when spawn fails.
    pub async fn abort_prepared_workspace_sync(&self, record: &crate::sync::ManagedSyncRecord) {
        let already_managed = {
            let st = lock(&self.inner.state);
            st.syncs.values().any(|other| other.id == record.id)
        };
        if already_managed {
            return;
        }
        if let Err(err) = self.inner.sync_client.terminate_sync(&record.id).await {
            log::warn!(
                "abort_prepared_workspace_sync: terminate {} failed: {err}",
                record.id
            );
        }
    }

    pub fn is_shutting_down(&self) -> bool {
        *self.inner.shutdown_tx.borrow()
    }

    pub fn request_shutdown(&self) {
        let _ = self.inner.shutdown_tx.send(true);
        self.inner.shutdown.notify_waiters();
        self.inner.shutdown.notify_one();
    }

    // ------------------------------------------------------------------
    // Internals shared by submodules
    // ------------------------------------------------------------------

    pub fn prune_stale_ended_sessions(&self, now_ms: u64) -> usize {
        let pruned = {
            let mut st = lock(&self.inner.state);
            let pruned = st.prune_stale_sessions(now_ms);
            if pruned == 0 {
                return 0;
            }
            let _ = prune_feishu_unread_for_state(&mut st);
            pruned
        };
        self.mark_dirty();
        pruned
    }

    pub(crate) fn mark_dirty(&self) {
        self.inner.dirty.store(true, Ordering::SeqCst);
    }

    /// Assign a seq, buffer for replay and broadcast.
    pub(crate) fn publish(&self, make: impl FnOnce(u64) -> DaemonEvent) {
        let seq = self.inner.seq.fetch_add(1, Ordering::SeqCst) + 1;
        let ev = Arc::new(BroadcastEvent::new(make(seq)));
        {
            let mut buf = lock(&self.inner.replay);
            if buf.len() >= SSE_REPLAY_CAPACITY {
                buf.pop_front();
            }
            buf.push_back(Arc::clone(&ev));
        }
        // Err only means "no subscribers right now", which is a normal state.
        let _no_subscribers_is_fine = self.inner.events.send(ev);
    }

    pub(crate) fn publish_session(&self, mut s: SessionRecord) {
        if let Some(ref m) = s.metrics {
            s.metrics = Some(m.summary_projection());
        }
        self.publish(|seq| DaemonEvent::Session { seq, session: s });
    }

    pub(crate) fn publish_host(&self, host: HostRecord) {
        self.publish(|seq| DaemonEvent::Host { seq, host });
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn publish_output(
        &self,
        session_id: SessionId,
        start_seq: Option<usize>,
        total_messages: Option<usize>,
        appended_messages: Vec<serde_json::Value>,
        live_tail: Option<String>,
        metrics: Option<SessionMetrics>,
        dirty: bool,
    ) {
        self.publish(|seq| {
            make_output_event(
                seq,
                session_id,
                start_seq,
                total_messages,
                appended_messages,
                live_tail,
                metrics,
                dirty,
            )
        });
    }

    pub(crate) fn publish_pipeline(&self, p: PipelineSpec) {
        self.persist_pipeline(&p);
        self.publish(|seq| DaemonEvent::Pipeline { seq, pipeline: p });
    }

    pub(crate) fn store_migration_job(&self, rec: &crate::migrate::MigrateJobRecord) {
        let mut guard = lock(&self.inner.migrations);
        guard.insert(rec.job_id.clone(), rec.clone());
        while guard.len() > MIGRATION_HISTORY_LIMIT {
            let victim = guard
                .iter()
                .filter(|(id, r)| {
                    id.as_str() != rec.job_id.as_str()
                        && matches!(
                            r.status,
                            crate::migrate::MigrateJobStatus::Done
                                | crate::migrate::MigrateJobStatus::Failed
                        )
                })
                .min_by_key(|(id, r)| (r.updated_ms, r.created_ms, (*id).clone()))
                .map(|(id, _)| id.clone())
                .or_else(|| {
                    guard
                        .iter()
                        .filter(|(id, _)| id.as_str() != rec.job_id.as_str())
                        .min_by_key(|(id, r)| (r.created_ms, r.updated_ms, (*id).clone()))
                        .map(|(id, _)| id.clone())
                });
            match victim {
                Some(id) => {
                    guard.remove(&id);
                }
                None => break,
            }
        }
    }

    pub fn publish_migration(&self, job: crate::migrate::MigrateJobRecord) {
        if let Ok(job_val) = serde_json::to_value(&job) {
            self.publish(|seq| DaemonEvent::Migration { seq, job: job_val });
        }
    }

    pub async fn migrate_preflight(
        &self,
        session_id: &SessionId,
        req: crate::migrate::MigratePreflightReq,
    ) -> Result<crate::migrate::MigratePreflightReport, ApiError> {
        crate::migrate::run_preflight(self, session_id, &req).await
    }

    pub async fn start_session_migration(
        &self,
        session_id: &SessionId,
        req: crate::migrate::MigrateSessionReq,
    ) -> Result<crate::migrate::MigrateJobRecord, ApiError> {
        validate_migrate_session_req(&req)?;
        let target_host = HostId::new(req.target_host.as_str().trim());
        if target_host.is_empty() {
            return Err(ApiError::bad_request("target_host cannot be empty"));
        }
        if target_host.as_str() != LOCAL_HOST_ID {
            let circuit_offline = self
                .remote_node(&target_host)
                .is_some_and(|p| p.circuit_status() == HostStatus::Offline);
            let record_offline = {
                let st = lock(&self.inner.state);
                st.hosts.get(&target_host).is_some_and(|h| {
                    h.status == HostStatus::Offline
                        && (h.last_seen_ms.is_some() || h.error.is_some() || h.retry_paused)
                })
            };
            if circuit_offline || record_offline {
                return Err(ApiError::new(
                    ErrorCode::Unavailable,
                    format!("target host {target_host} is offline"),
                ));
            }
        }

        let preflight_req = crate::migrate::MigratePreflightReq {
            target_host: target_host.clone(),
            target_dir: req.target_dir.clone(),
            mode: req.mode,
            code_sync: req.code_sync,
        };
        let report = crate::migrate::run_preflight(self, session_id, &preflight_req).await?;
        if !report.agent_allowed_on_target {
            return Err(ApiError::bad_request(format!(
                "spawning {} on host {:?} is disabled by [agents.{}].allowed_hosts",
                report.agent,
                report.target_host.as_str(),
                report.agent
            )));
        }

        let mode = req.mode.unwrap_or(report.default_mode);
        let code_sync = req.code_sync.unwrap_or(report.default_code_sync);
        if mode == crate::migrate::MigrateMode::Native && !report.can_native {
            return Err(ApiError::bad_request(
                report
                    .native_block_reason
                    .clone()
                    .unwrap_or_else(|| "native migration is unavailable for this target".into()),
            ));
        }
        if code_sync == crate::migrate::CodeSyncMode::Rsync && !report.can_rsync {
            return Err(ApiError::bad_request(
                report
                    .rsync_block_reason
                    .clone()
                    .unwrap_or_else(|| "rsync code sync is unavailable for this target".into()),
            ));
        }

        let now = id::now_ms();
        let initial = crate::migrate::MigrateJobRecord {
            job_id: id::new_id("M"),
            source_session_id: report.session_id.clone(),
            source_host: report.source_host.clone(),
            target_host: report.target_host.clone(),
            target_dir: report.target_dir.clone(),
            agent: report.agent,
            mode,
            code_sync,
            status: crate::migrate::MigrateJobStatus::Queued,
            current_stage: crate::migrate::MigrateStage::Preflight,
            steps: Vec::new(),
            target_session_id: None,
            target_pane_id: None,
            target_tmux_target: None,
            resume_id: report.resume_id.clone(),
            warnings: report.warnings.clone(),
            error: None,
            created_ms: now,
            updated_ms: now,
        };
        self.store_migration_job(&initial);
        self.publish_migration(initial.clone());

        let effective_req = crate::migrate::MigrateSessionReq {
            target_host,
            target_dir: Some(report.target_dir.clone()),
            mode: Some(mode),
            code_sync: Some(code_sync),
            ..req
        };
        let core_bg = self.clone();
        let initial_bg = initial.clone();
        tokio::spawn(async move {
            let core_cb = core_bg.clone();
            crate::migrate::run_migration_job(core_bg, initial_bg, effective_req, move |updated| {
                core_cb.store_migration_job(&updated);
                core_cb.publish_migration(updated);
            })
            .await;
        });

        Ok(initial)
    }

    pub fn get_migration_job(
        &self,
        job_id: &str,
    ) -> Result<crate::migrate::MigrateJobRecord, ApiError> {
        lock(&self.inner.migrations)
            .get(job_id.trim())
            .cloned()
            .ok_or_else(|| ApiError::not_found(format!("migration job {job_id}")))
    }

    pub fn list_migration_jobs(&self) -> Vec<crate::migrate::MigrateJobRecord> {
        let mut jobs: Vec<crate::migrate::MigrateJobRecord> =
            lock(&self.inner.migrations).values().cloned().collect();
        jobs.sort_by(|a, b| {
            b.created_ms
                .cmp(&a.created_ms)
                .then_with(|| b.updated_ms.cmp(&a.updated_ms))
                .then_with(|| b.job_id.cmp(&a.job_id))
        });
        jobs
    }

    /// Recompute attention; broadcast when it changed.
    pub(crate) fn refresh_attention(&self) {
        let items = compute_attention(&lock(&self.inner.state));
        let changed = {
            let mut last = lock(&self.inner.last_attention);
            if *last != items {
                *last = items.clone();
                true
            } else {
                false
            }
        };
        if changed {
            self.publish(|seq| DaemonEvent::Attention { seq, items });
        }
    }

    /// Route & deliver an outbound notification through `NotifyRouter` (opt-in pluggable channels
    /// and legacy Card 2.0 `feishu-default`), enforcing Split Ownership, global/per-channel mutes,
    /// and `.starfane/team.toml` routes.
    pub(crate) fn notify(&self, notice: Notice) {
        let now_ms = id::now_ms();
        let mutes = self.mute_snapshot();
        if mutes.is_global_muted(now_ms) {
            return;
        }
        let (node, is_local_host, cwd, git_root, agent, tmux_session) = {
            let st = lock(&self.inner.state);
            match notice
                .session_id
                .as_ref()
                .and_then(|sid| st.sessions.get(sid))
            {
                Some(s) if s.is_subagent => {
                    log::debug!(
                        "notify: suppressing outbound notice {:?} for subagent session {}",
                        notice.kind,
                        s.session_id
                    );
                    return;
                }
                Some(s) => (
                    s.effective_host_id().to_string(),
                    s.is_local_host(),
                    s.cwd.clone(),
                    s.git_root.clone(),
                    Some(s.agent),
                    session_tmux_session_name(s),
                ),
                None => (LOCAL_HOST_ID.to_string(), true, None, None, None, None),
            }
        };
        let node_ownership = if is_local_host {
            crate::config::NotifyOwnership::NodeLocal
        } else {
            self.remote_node(&HostId::new(&node))
                .map(|p| p.notify_ownership())
                .unwrap_or(crate::config::NotifyOwnership::NodeLocal)
        };
        let team_routes = if is_local_host {
            git_root
                .as_deref()
                .or(cwd.as_deref())
                .and_then(|root| TeamConfig::load(Path::new(root)).ok())
                .map(|t| t.notify_routes)
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let ctx = NotifyRouteContext::from_notice(
            &notice,
            node,
            is_local_host,
            node_ownership,
            cwd,
            git_root,
            agent,
        );

        // 1. Fan out to opt-in pluggable notifiers (skipping any individually muted channels).
        if self.inner.notify_router.has_pluggable_notifiers() {
            let core = self.clone();
            let notice_clone = notice.clone();
            let ctx_clone = ctx.clone();
            let tr_clone = team_routes.clone();
            let mutes_clone = mutes.clone();
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    let _ = core
                        .inner
                        .notify_router
                        .dispatch_pluggable_with_mutes(
                            &notice_clone,
                            &ctx_clone,
                            &tr_clone,
                            &mutes_clone,
                            now_ms,
                        )
                        .await;
                });
            }
        }

        // 1b. Fan out to bidirectional IM adapters (Slack Socket Mode / Discord Gateway v10).
        let interactive_im_ids = self.inner.notify_router.interactive_im_ids();
        if !interactive_im_ids.is_empty() {
            let im_targets: Vec<String> = self
                .inner
                .notify_router
                .resolve_targets(&ctx, &team_routes)
                .into_iter()
                .filter(|id| interactive_im_ids.contains(id) && !mutes.is_channel_muted(id, now_ms))
                .collect();
            if !im_targets.is_empty() {
                let _ = self.inner.im_notice_tx.send(crate::im::ImOutboundNotice {
                    targets: im_targets,
                    notice: notice.clone(),
                    tmux_session,
                    force_deliver: false,
                });
            }
        }

        // 2. Deliver primary interactive Feishu Card 2.0 when unmuted, enabled, and matched by router.
        if mutes.is_channel_muted(crate::notify::DEFAULT_FEISHU_NOTIFIER_ID, now_ms)
            || !self
                .inner
                .notify_router
                .should_deliver_primary_feishu(&ctx, &team_routes)
        {
            return;
        }
        let decision = {
            let mut st = lock(&self.inner.state);
            check_feishu_rate_limit(&mut st, now_ms)
        };
        let to_send = match decision {
            FeishuRateDecision::Allow => notice,
            FeishuRateDecision::EmitThrottleSummary => {
                log::warn!(
                    "feishu: burst limit ({MAX_FEISHU_NOTICES_PER_WINDOW} / {}s) hit at notice {}; collapsing stream",
                    FEISHU_RATE_WINDOW_MS / 1000,
                    notice.key
                );
                Notice {
                    key: format!("rate-limit-{}", now_ms / 1000),
                    kind: NoticeKind::TurnComplete,
                    title: "⚠️ 飞书通知限流保护已触发".into(),
                    body_md: format!(
                        "1 分钟内连续触发超过 {MAX_FEISHU_NOTICES_PER_WINDOW} 条通知，后续同窗口通知已自动折叠。请打开 Starfane Web 控制台查看完整会话状态。\n"
                    ),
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
            FeishuRateDecision::Drop => {
                log::warn!("feishu: rate-limited notice {}", notice.key);
                return;
            }
        };
        if self.inner.notice_tx.send(to_send).is_err() {
            log::warn!("feishu notice dropped: adapter not running");
        }
    }

    /// Append an `InboxItem`, clear stale idle-poke backoff, persist dirty flag, and publish updated `unread_inbox` over SSE.
    pub(crate) fn push_session_inbox(&self, session: &SessionId, item: InboxItem) {
        let updated = {
            let mut st = lock(&self.inner.state);
            st.push_inbox(session, item);
            st.sessions.get(session).cloned()
        };
        lock(&self.inner.idle_poke).reset(session);
        self.mark_dirty();
        if let Some(s) = updated {
            self.publish_session(s);
        }
    }

    pub(crate) fn register_ack(&self, session: &SessionId) -> oneshot::Receiver<()> {
        let (tx, rx) = oneshot::channel();
        lock(&self.inner.acks)
            .entry(session.clone())
            .or_default()
            .push(tx);
        rx
    }

    pub(crate) fn resolve_acks(&self, session: &SessionId) {
        if let Some(waiters) = lock(&self.inner.acks).remove(session) {
            for w in waiters {
                // Receiver may have timed out already; nothing to do then.
                let _receiver_gone_is_fine = w.send(());
            }
        }
    }

    fn persist_pipeline(&self, p: &PipelineSpec) {
        let path = paths::project_dir(Path::new(&p.project.root))
            .join("pipelines")
            .join(format!("{}.toml", p.id));
        match toml::to_string(p) {
            Ok(text) => {
                if let Err(e) = crate::store::atomic_write(&path, text.as_bytes()) {
                    log::warn!("write {}: {e}", path.display());
                }
            }
            Err(e) => log::error!("serialize pipeline {}: {e}", p.id),
        }
    }

    /// Clone persisted state in microseconds under `Mutex<State>`, then write + fsync on `spawn_blocking`.
    pub(crate) async fn flush_snapshot_async(&self) {
        if !self.inner.dirty.load(Ordering::SeqCst) {
            return;
        }
        if self
            .inner
            .snapshot_in_flight
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return;
        }
        self.inner.dirty.store(false, Ordering::SeqCst);
        let snap = lock(&self.inner.state).persistent_snapshot();
        let demote_now = id::now_ms();
        let store = self.inner.store.clone();
        let res = tokio::task::spawn_blocking(move || store.save_state_snapshot(&snap)).await;
        self.inner.snapshot_in_flight.store(false, Ordering::SeqCst);
        match res {
            Ok(Ok(())) => {
                lock(&self.inner.state).demote_cold_handoffs(demote_now);
            }
            Ok(Err(e)) => {
                log::error!("snapshot write failed: {e}");
                self.inner.dirty.store(true, Ordering::SeqCst);
            }
            Err(e) => {
                log::error!("snapshot task failed: {e}");
                self.inner.dirty.store(true, Ordering::SeqCst);
            }
        }
    }

    fn flush_snapshot_sync(&self) {
        if !self.inner.dirty.swap(false, Ordering::SeqCst) {
            return;
        }
        let snap = lock(&self.inner.state).persistent_snapshot();
        if let Err(e) = self.inner.store.save_state_snapshot(&snap) {
            log::error!("snapshot write failed: {e}");
            self.inner.dirty.store(true, Ordering::SeqCst);
        }
    }

    pub(crate) fn enqueue_event(&self, ev: NormalizedEvent) {
        if let Some(tx) = self.inner.event_batch_tx.get() {
            if tx.send(EventBatchMsg::Event(Box::new(ev.clone()))).is_ok() {
                return;
            }
        }
        if tokio::runtime::Handle::try_current().is_ok() {
            let tx = self.inner.event_batch_tx.get_or_init(|| {
                let (tx, mut rx) = mpsc::unbounded_channel::<EventBatchMsg>();
                let store = self.inner.store.clone();
                let mut shut = self.inner.shutdown_tx.subscribe();
                tokio::spawn(async move {
                    let mut buf: Vec<NormalizedEvent> = Vec::with_capacity(EVENT_BATCH_MAX_SIZE);
                    let mut flush_deadline: Option<tokio::time::Instant> = None;
                    let flush_buf = |store: Store, buf: &mut Vec<NormalizedEvent>| {
                        if buf.is_empty() {
                            return None;
                        }
                        let batch = std::mem::take(buf);
                        Some(tokio::task::spawn_blocking(move || {
                            if let Err(e) = store.append_events_batch(&batch) {
                                log::error!("event batch write failed: {e}");
                            }
                        }))
                    };
                    loop {
                        let deadline_fut = async {
                            match flush_deadline {
                                Some(d) => tokio::time::sleep_until(d).await,
                                None => std::future::pending::<()>().await,
                            }
                        };
                        tokio::select! {
                            biased;
                            _ = wait_shutdown(&mut shut) => {
                                while let Ok(msg) = rx.try_recv() {
                                    match msg {
                                        EventBatchMsg::Event(e) => buf.push(*e),
                                        EventBatchMsg::Flush(ack) => {
                                            if let Some(h) = flush_buf(store.clone(), &mut buf) {
                                                let _ = h.await;
                                            }
                                            let _ = ack.send(());
                                        }
                                    }
                                }
                                if let Some(h) = flush_buf(store.clone(), &mut buf) {
                                    let _ = h.await;
                                }
                                return;
                            }
                            msg = rx.recv() => {
                                match msg {
                                    Some(EventBatchMsg::Event(e)) => {
                                        buf.push(*e);
                                        if buf.len() >= EVENT_BATCH_MAX_SIZE {
                                            flush_deadline = None;
                                            if let Some(h) = flush_buf(store.clone(), &mut buf) {
                                                let _ = h.await;
                                            }
                                        } else {
                                            flush_deadline.get_or_insert_with(|| {
                                                tokio::time::Instant::now() + EVENT_BATCH_WINDOW
                                            });
                                        }
                                    }
                                    Some(EventBatchMsg::Flush(ack)) => {
                                        flush_deadline = None;
                                        while let Ok(m2) = rx.try_recv() {
                                            if let EventBatchMsg::Event(e) = m2 {
                                                buf.push(*e);
                                            }
                                        }
                                        if let Some(h) = flush_buf(store.clone(), &mut buf) {
                                            let _ = h.await;
                                        }
                                        let _ = ack.send(());
                                    }
                                    None => {
                                        if let Some(h) = flush_buf(store.clone(), &mut buf) {
                                            let _ = h.await;
                                        }
                                        return;
                                    }
                                }
                            }
                            _ = deadline_fut, if flush_deadline.is_some() => {
                                flush_deadline = None;
                                if let Some(h) = flush_buf(store.clone(), &mut buf) {
                                    let _ = h.await;
                                }
                            }
                        }
                    }
                });
                tx
            });
            if tx.send(EventBatchMsg::Event(Box::new(ev.clone()))).is_ok() {
                return;
            }
        }
        if let Err(e) = self.inner.store.append_event(&ev) {
            log::error!("event log write failed: {e}");
        }
    }

    pub async fn flush_pending_events(&self) {
        let Some(tx) = self.inner.event_batch_tx.get() else {
            return;
        };
        let (ack_tx, ack_rx) = oneshot::channel();
        if tx.send(EventBatchMsg::Flush(ack_tx)).is_ok() {
            let _ = tokio::time::timeout(Duration::from_secs(5), ack_rx).await;
        }
    }

    async fn drain_spool(&self) {
        let store = self.inner.store.clone();
        let res = tokio::task::spawn_blocking(move || store.drain_spool()).await;
        match res {
            Ok((reqs, errors)) => {
                for e in errors {
                    log::warn!("spool: {e}");
                }
                for r in reqs {
                    self.ingest(r).await;
                }
            }
            Err(e) => log::error!("spool drain task failed: {e}"),
        }
    }

    // ------------------------------------------------------------------
    // Command dispatch
    // ------------------------------------------------------------------

    pub async fn handle(&self, cmd: DaemonCommand) -> Result<serde_json::Value, ApiError> {
        use DaemonCommand as C;
        let r = match cmd {
            C::Ping => Ok(serde_json::json!({"pong": true, "version": VERSION})),
            C::GetState => Ok(self.state_json().await),
            C::ListSessions {
                project,
                host_id,
                include_subagents,
                include_ended,
            } => to_json(self.list_sessions(
                project.as_deref(),
                host_id.as_ref(),
                include_subagents,
                include_ended,
            )),
            C::ListHosts {
                include_policies,
                include_syncs,
            } => to_json(self.list_hosts(include_policies, include_syncs)),
            C::SessionFiles {
                session_id,
                query,
                grep,
                regex,
                path_prefix,
                limit,
            } => self
                .session_files(
                    &session_id,
                    query.as_deref(),
                    grep.as_deref(),
                    regex,
                    path_prefix.as_deref(),
                    limit,
                )
                .await
                .and_then(to_json),
            C::ReadSessionFile {
                session_id,
                path,
                line_start,
                line_end,
                max_bytes,
            } => self
                .read_session_file(&session_id, &path, line_start, line_end, max_bytes)
                .await
                .and_then(to_json),
            C::SessionGitDiff {
                session_id,
                file,
                context,
                stat_only,
            } => {
                let eff_ctx = context
                    .unwrap_or(git_diff::DEFAULT_DIFF_CONTEXT)
                    .min(git_diff::MAX_DIFF_CONTEXT);
                let query = git_diff::GitDiffQuery {
                    file: file.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()),
                    context: eff_ctx,
                    stat_only,
                    exclude_secrets: false,
                };
                self.session_git_diff(&session_id, query)
                    .await
                    .and_then(to_json)
            }
            C::AckSession { session_id } => self.ack_session(&session_id).and_then(to_json),
            C::ResolveIdentity {
                agent,
                cwd,
                pane,
                bind_token,
                session_hint,
                pid_chain,
            } => to_json(
                self.resolve_identity_with_pid_tree(
                    agent,
                    cwd,
                    pane,
                    bind_token,
                    session_hint,
                    pid_chain,
                )
                .await,
            ),
            C::ReadInbox {
                session_id,
                mark_delivered,
            } => self
                .read_inbox(&session_id, mark_delivered)
                .and_then(to_json),
            C::CreateHandoff { draft } => self.create_handoff(draft).await,
            C::AckHandoff {
                session_id,
                handoff_id,
                status,
                note,
            } => self.ack_handoff(&session_id, &handoff_id, status, note).await,
            C::SubmitArtifact {
                session_id,
                artifact,
            } => self.submit_artifact(&session_id, artifact).await,
            C::SubmitFalsifierVerdict {
                session_id,
                submission,
            } => self.submit_falsifier(&session_id, submission).await,
            C::ReportProgress {
                session_id,
                text,
                notify_human,
            } => self.report_progress(&session_id, &text, notify_human),
            C::ParseUtterance {
                text,
                playbook,
                project,
            } => self.parse_utterance(&text, playbook, project.as_deref()),
            C::CreatePipeline { req } => self.create_pipeline(req).await,
            C::ConfirmPipeline {
                pipeline_id,
                overrides,
            } => self.confirm_pipeline(&pipeline_id, overrides).await,
            C::PipelineAction {
                pipeline_id,
                action,
            } => self.pipeline_action(&pipeline_id, action).await,
            C::ListPipelines {
                project,
                include_done,
            } => to_json(self.list_pipelines(project.as_deref(), include_done)),
            C::GetPipeline { pipeline_id } => lock(&self.inner.state)
                .pipelines
                .get(&pipeline_id)
                .cloned()
                .ok_or_else(|| ApiError::not_found(format!("pipeline {pipeline_id}")))
                .and_then(to_json),
            C::GetArtifact { id } => lock(&self.inner.state)
                .artifacts
                .get(&id)
                .map(|a| a.payload.clone())
                .ok_or_else(|| ApiError::not_found(format!("artifact {id}")))
                .and_then(to_json),
            C::ListHandoffs {
                session_id,
                pipeline_id,
            } => to_json(self.list_handoffs(session_id.as_ref(), pipeline_id.as_ref())),
            C::GetReview { review_id } => lock(&self.inner.state)
                .reviews
                .get(&review_id)
                .map(|r| r.record.clone())
                .ok_or_else(|| ApiError::not_found(format!("review {review_id}")))
                .and_then(to_json),
            C::ListReviews { pipeline_id } => to_json(self.list_reviews(pipeline_id.as_ref())),
            C::ReviewFeedback {
                review_id,
                finding_id,
                label,
                note,
                by,
            } => self.review_feedback(&review_id, &finding_id, label, note, by),
            C::HumanVerdict {
                review_id,
                finding_id,
                verdict,
                note,
                by,
            } => {
                self.human_verdict(&review_id, &finding_id, verdict, note, by)
                    .await
            }
            C::GetPrecision { agent, model } => to_json(self.precision(agent, model.as_deref())),
            C::Dispatch {
                target,
                text,
                attachments,
                allow,
                interactive,
            } => self
                .dispatch(target, text, attachments, allow, interactive)
                .await
                .and_then(to_json),
            C::SpawnSession {
                agent,
                host_id,
                model,
                effort,
                service_tier,
                project_root,
                tmux_session,
                name,
                prompt,
                from_session: _,
            } => {
                self.spawn_direct_auto_session(
                    agent,
                    host_id,
                    project_root,
                    tmux_session,
                    model,
                    effort,
                    prompt,
                    name,
                    service_tier,
                )
                .await
            }
            C::FeishuTest { text } => self.feishu_test(&text).await,
            C::TmuxBackup {
                force,
                host_id,
                all_hosts,
            } => {
                if all_hosts {
                    to_json(self.backup_all_hosts_tmux(force).await)
                } else if host_id.is_some() {
                    self.backup_host_tmux(host_id.as_deref(), force)
                        .await
                        .and_then(to_json)
                } else {
                    self.backup_tmux(force).await.and_then(to_json)
                }
            }
            C::TmuxRestore {
                file,
                restore_agents,
                restore_mode,
                dry_run,
                host_id,
            } => {
                let parsed_mode = match restore_mode
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    Some(raw) => Some(
                        raw.parse::<starfane_tmux::RestoreMode>()
                            .map_err(ApiError::bad_request)?,
                    ),
                    None => None,
                };
                self.restore_host_tmux(
                    host_id.as_deref(),
                    file,
                    restore_agents,
                    parsed_mode,
                    dry_run,
                )
                .await
                .and_then(to_json)
            }
            C::ListTmuxBackups { host_id, all_hosts } => {
                if all_hosts {
                    to_json(self.host_backup_statuses().await)
                } else {
                    self.list_host_backups(host_id.as_deref())
                        .await
                        .and_then(to_json)
                }
            }
            C::MigratePreflight {
                session_id,
                target_host,
                target_dir,
                mode,
                code_sync,
            } => {
                match (
                    parse_migrate_mode(mode.as_deref()),
                    parse_code_sync_mode(code_sync.as_deref()),
                ) {
                    (Ok(mode), Ok(code_sync)) => self
                        .migrate_preflight(
                            &session_id,
                            crate::migrate::MigratePreflightReq {
                                target_host,
                                target_dir,
                                mode,
                                code_sync,
                            },
                        )
                        .await
                        .and_then(to_json),
                    (Err(e), _) | (_, Err(e)) => Err(e),
                }
            }
            C::MigrateSession {
                session_id,
                target_host,
                target_dir,
                mode,
                code_sync,
                suspend_source,
                tmux_session,
                window_name,
                extra_excludes,
                model,
                effort,
            } => {
                match (
                    parse_migrate_mode(mode.as_deref()),
                    parse_code_sync_mode(code_sync.as_deref()),
                ) {
                    (Ok(mode), Ok(code_sync)) => self
                        .start_session_migration(
                            &session_id,
                            crate::migrate::MigrateSessionReq {
                                target_host,
                                target_dir,
                                mode,
                                code_sync,
                                suspend_source,
                                tmux_session,
                                window_name,
                                extra_excludes,
                                model,
                                effort,
                            },
                        )
                        .await
                        .and_then(to_json),
                    (Err(e), _) | (_, Err(e)) => Err(e),
                }
            }
            C::GetMigrationJob { job_id } => self.get_migration_job(&job_id).and_then(to_json),
            C::MemorySearch {
                query,
                scope,
                project,
                tag,
                include_archived,
                limit,
                from_session,
            } => {
                let mq = MemoryQuery {
                    query,
                    scope,
                    project,
                    tag,
                    source: None,
                    host: None,
                    include_archived,
                    include_global: true,
                    limit: limit.unwrap_or(20).clamp(1, 50),
                    offset: 0,
                };
                self.list_or_search_memories(mq, from_session.as_ref(), true)
                    .map(|(hits, stats)| serde_json::json!({ "hits": hits, "stats": stats }))
            }
            C::MemorySave {
                scope,
                project,
                title,
                content,
                tags,
                pinned,
                source_agent,
                from_session,
            } => self
                .save_memory(
                    MemoryCreateInput {
                        scope,
                        project,
                        title,
                        content,
                        tags,
                        pinned,
                        source: Some(MemorySource::Mcp),
                        source_agent,
                        source_host: None,
                        source_path: None,
                    },
                    from_session.as_ref(),
                    None,
                    true,
                )
                .map(|(memory, deduplicated)| {
                    serde_json::json!({ "memory": memory, "deduplicated": deduplicated })
                }),
            C::MemoryUpdate {
                id,
                scope,
                project,
                title,
                content,
                tags,
                pinned,
                archived,
                from_session: _,
            } => self
                .update_memory(
                    &id,
                    MemoryUpdateInput {
                        scope,
                        project,
                        title,
                        content,
                        tags,
                        pinned,
                        archived,
                        sync_locked: None,
                        source_host: None,
                    },
                )
                .map(|memory| serde_json::json!({ "memory": memory })),
            C::MemoryForget {
                id,
                hard_delete,
                from_session: _,
            } => self.forget_memory(&id, hard_delete),
            C::Shutdown => {
                self.request_shutdown();
                Ok(serde_json::json!({}))
            }
        };
        self.refresh_attention();
        r
    }

    async fn feishu_test(&self, text: &str) -> Result<serde_json::Value, ApiError> {
        let sender = match self.inner.feishu.read() {
            Ok(g) => g.clone(),
            Err(p) => p.into_inner().clone(),
        };
        let sender = sender.ok_or_else(|| {
            ApiError::new(
                ErrorCode::Unavailable,
                "feishu adapter is not running (set [feishu] enabled = true)",
            )
        })?;
        let id = sender.send_test(text).await?;
        Ok(serde_json::json!({"message_id": id}))
    }
}

fn parse_migrate_mode(raw: Option<&str>) -> Result<Option<crate::migrate::MigrateMode>, ApiError> {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        None => Ok(None),
        Some("native") => Ok(Some(crate::migrate::MigrateMode::Native)),
        Some("handoff") => Ok(Some(crate::migrate::MigrateMode::Handoff)),
        Some(other) => Err(ApiError::bad_request(format!(
            "invalid migration mode {other:?} (expected 'native' or 'handoff')"
        ))),
    }
}

fn parse_code_sync_mode(
    raw: Option<&str>,
) -> Result<Option<crate::migrate::CodeSyncMode>, ApiError> {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        None => Ok(None),
        Some("rsync") => Ok(Some(crate::migrate::CodeSyncMode::Rsync)),
        Some("none") => Ok(Some(crate::migrate::CodeSyncMode::None)),
        Some(other) => Err(ApiError::bad_request(format!(
            "invalid code_sync {other:?} (expected 'rsync' or 'none')"
        ))),
    }
}

fn validate_migrate_session_req(req: &crate::migrate::MigrateSessionReq) -> Result<(), ApiError> {
    if let Some(sess) = req
        .tmux_session
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if sess.contains([':', '.']) || sess.chars().any(char::is_control) {
            return Err(ApiError::bad_request(format!(
                "invalid tmux session name {sess:?}"
            )));
        }
    }
    if let Some(win) = req
        .window_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if win.chars().any(char::is_control) {
            return Err(ApiError::bad_request(
                "window_name contains control characters",
            ));
        }
    }
    for ex in &req.extra_excludes {
        let trimmed = ex.trim();
        if trimmed.is_empty() {
            return Err(ApiError::bad_request("exclude pattern cannot be empty"));
        }
        if ex.chars().any(char::is_control) {
            return Err(ApiError::bad_request(
                "exclude pattern cannot contain control characters",
            ));
        }
        if trimmed.starts_with('-') {
            return Err(ApiError::bad_request(format!(
                "exclude pattern cannot start with '-': {trimmed:?}"
            )));
        }
    }
    Ok(())
}

pub(crate) fn collect_claimed_external_ids_for_host(
    st: &State,
    host_id: &HostId,
) -> HashSet<String> {
    let prefix = format!("{}:", host_id.as_str());
    let mut claimed = HashSet::new();
    for s in st.sessions.values() {
        if s.is_subagent || s.effective_host_id() != host_id.as_str() {
            continue;
        }
        if let Some(tp) = s.transcript_path.as_deref() {
            if let Some(eid) =
                metrics::extract_session_id_from_transcript_path(s.agent, Path::new(tp))
            {
                claimed.insert(eid);
            }
        }
        let local_sid = s
            .session_id
            .as_str()
            .strip_prefix(&prefix)
            .unwrap_or(s.session_id.as_str());
        if !s.discovered_only && !local_sid.starts_with("tmux-") && !local_sid.is_empty() {
            claimed.insert(local_sid.to_string());
        }
    }
    claimed
}

fn qualify_session_idempotent(hid: &HostId, sid: &SessionId) -> SessionId {
    let prefix = format!("{}:", hid.as_str());
    if sid.as_str().starts_with(&prefix) {
        sid.clone()
    } else {
        starfane_tmux::qualify_host_session(hid, sid)
    }
}

fn qualify_pane_idempotent(hid: &HostId, pane: &PaneId) -> PaneId {
    let prefix = format!("{}:", hid.as_str());
    if pane.as_str().starts_with(&prefix) {
        pane.clone()
    } else {
        starfane_tmux::qualify_host_pane(hid, pane)
    }
}

fn is_foreign_federated_session_id(hid: &HostId, sid: &SessionId) -> bool {
    let raw = sid.as_str();
    let own_prefix = format!("{}:", hid.as_str());
    if raw.starts_with(&own_prefix) {
        return false;
    }
    if starfane_tmux::parse_zellij_pane_id(raw).is_some() {
        return false;
    }
    if let Some((prefix, _)) = raw.split_once(':') {
        return !prefix.is_empty() && prefix != "zj" && prefix != "bind";
    }
    false
}

pub(crate) fn to_json<T: serde::Serialize>(v: T) -> Result<serde_json::Value, ApiError> {
    serde_json::to_value(v).map_err(|e| ApiError::internal(format!("serialize: {e}")))
}

/// Build a [`DaemonEvent::Output`] frame enforcing the 32 KiB inline payload budget for
/// `appended_messages`: if serialized messages exceed [`MAX_INLINE_OUTPUT_BYTES`], omits
/// `appended_messages` and sets `dirty = true` so the browser triggers an immediate
/// incremental `GET /api/sessions/{id}/transcript`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn make_output_event(
    seq: u64,
    session_id: SessionId,
    start_seq: Option<usize>,
    total_messages: Option<usize>,
    appended_messages: Vec<serde_json::Value>,
    live_tail: Option<String>,
    metrics: Option<SessionMetrics>,
    dirty: bool,
) -> DaemonEvent {
    let mut final_dirty = dirty;
    let final_appended = if appended_messages.is_empty() {
        Vec::new()
    } else {
        match serde_json::to_vec(&appended_messages) {
            Ok(bytes) if bytes.len() <= MAX_INLINE_OUTPUT_BYTES => appended_messages,
            _ => {
                final_dirty = true;
                Vec::new()
            }
        }
    };
    let final_tail =
        live_tail.map(|t| starfane_tmux::trim_and_cap_tail(&t, 48, MAX_INLINE_LIVE_TAIL_BYTES));
    DaemonEvent::Output {
        seq,
        session_id,
        start_seq,
        total_messages,
        appended_messages: final_appended,
        live_tail: final_tail,
        metrics: metrics.map(|m| m.summary_projection()),
        dirty: final_dirty,
    }
}

/// Derive "needs you" items from state.
pub(crate) fn compute_attention(st: &State) -> Vec<AttentionItem> {
    let mut items = Vec::new();
    for p in st.pipelines.values() {
        match p.status {
            PipelineStatus::AwaitingBindingConfirm => items.push(AttentionItem {
                kind: attention::BINDING_CONFIRM.into(),
                title: format!("确认绑定：{}", p.goal),
                pipeline_id: Some(p.id.clone()),
                session_id: None,
                review_id: None,
                since_ms: p.updated_ms,
            }),
            PipelineStatus::Cancelled | PipelineStatus::Done | PipelineStatus::Failed => continue,
            _ => {}
        }
        for s in &p.stages {
            if s.status != StageStatus::AwaitingHuman {
                continue;
            }
            let (kind, title) = match s.id {
                StageKind::Plan => (attention::PLAN_APPROVAL, format!("批准计划：{}", p.goal)),
                StageKind::Deep | StageKind::Triage => (
                    attention::TRIAGE_READY,
                    format!("快筛结论待处理：{}", p.goal),
                ),
                _ => (
                    attention::BLOCKED,
                    format!("{} 需要人工处理：{}", s.id, p.goal),
                ),
            };
            items.push(AttentionItem {
                kind: kind.into(),
                title,
                pipeline_id: Some(p.id.clone()),
                session_id: s.session_id.clone(),
                review_id: None,
                since_ms: s.started_ms.unwrap_or(p.updated_ms),
            });
        }
    }
    for s in st.sessions.values() {
        if s.is_subagent {
            continue;
        }
        if state::is_non_tmux_background_session(s) && s.stage.is_none() {
            continue;
        }
        let label = match s.state {
            SessionState::NeedsPermission => "等待审批",
            SessionState::NeedsInput => "等待输入",
            SessionState::Error => "出错",
            _ => continue,
        };
        items.push(AttentionItem {
            kind: attention::BLOCKED.into(),
            title: format!(
                "{}@{} {}",
                s.agent,
                s.pane.as_ref().map(|p| p.as_str()).unwrap_or("?"),
                label
            ),
            pipeline_id: s.stage.as_ref().map(|r| r.pipeline_id.clone()),
            session_id: Some(s.session_id.clone()),
            review_id: None,
            since_ms: s.state_since_ms,
        });
    }
    for r in st.reviews.values() {
        let pending = r.record.findings.iter().any(|f| {
            f.disposition == Disposition::Delivered
                && matches!(
                    f.falsifier.as_ref().map(|s| s.verdict),
                    Some(FalsifierVerdict::NeedsHuman)
                )
                && f.feedback.is_none()
        });
        if pending {
            items.push(AttentionItem {
                kind: attention::NEEDS_HUMAN_FINDING.into(),
                title: format!(
                    "Review {} 有待人工判断的发现",
                    util::short_id(r.record.id.as_str())
                ),
                pipeline_id: r.pipeline_id.clone(),
                session_id: None,
                review_id: Some(r.record.id.clone()),
                since_ms: r.record.report.header.created_ms,
            });
        }
    }
    items.extend(st.unconfirmed.iter().cloned());
    for item in &st.feishu_unread_inbox {
        let Some(cur) = st.sessions.get(&item.session_id) else {
            continue;
        };
        if !matches!(cur.state, SessionState::Idle | SessionState::Error)
            || cur.state_since_ms != item.state_since_ms
        {
            continue;
        }
        if st
            .web_seen_turns
            .get(&item.session_id)
            .copied()
            .unwrap_or(0)
            >= item.state_since_ms
        {
            continue;
        }
        let is_feishu_escalated = !item.message_id.trim().is_empty();
        let kind = if is_feishu_escalated {
            attention::FEISHU_UNREAD
        } else {
            attention::TURN_UNREAD
        };
        let title = item
            .title
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| {
                let suffix = if is_feishu_escalated {
                    "飞书推送未读"
                } else {
                    "新回复待阅"
                };
                format!(
                    "{}@{} {suffix}",
                    cur.agent,
                    cur.pane.as_ref().map(|p| p.as_str()).unwrap_or("?")
                )
            });
        items.push(AttentionItem {
            kind: kind.into(),
            title,
            pipeline_id: None,
            session_id: Some(item.session_id.clone()),
            review_id: None,
            since_ms: item.sent_ms,
        });
    }
    items.sort_by(|a, b| a.since_ms.cmp(&b.since_ms).then(a.title.cmp(&b.title)));
    items
}

/// Remove any `feishu_unread_inbox` entries whose session is missing, not `Idle | Error`,
/// has a different `state_since_ms`, or has already been marked seen in `web_seen_turns`.
pub(crate) fn prune_feishu_unread_for_state(st: &mut State) -> bool {
    let before = st.feishu_unread_inbox.len();
    st.feishu_unread_inbox.retain(|item| {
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
    st.feishu_unread_inbox.len() != before
}

/// Remove any `feishu_unread_inbox` entries belonging to `session_id`.
pub(crate) fn remove_feishu_unread_for_session(st: &mut State, session_id: &SessionId) -> bool {
    let before = st.feishu_unread_inbox.len();
    st.feishu_unread_inbox
        .retain(|item| item.session_id != *session_id);
    st.feishu_unread_inbox.len() != before
}

// ----------------------------------------------------------------------
// Daemon lifecycle
// ----------------------------------------------------------------------

pub(crate) async fn run_with_config_path(
    cfg: DaemonConfig,
    config_path: Option<PathBuf>,
) -> Result<(), DaemonError> {
    std::fs::create_dir_all(&cfg.state_dir)?;
    if std::os::unix::net::UnixStream::connect(&cfg.socket).is_ok() {
        return Err(DaemonError::AlreadyRunning(
            cfg.socket.display().to_string(),
        ));
    }
    if cfg.socket.exists() {
        std::fs::remove_file(&cfg.socket)?;
    }
    let core = Core::new_with_config_path(&cfg, config_path)?;
    let listener = tokio::net::UnixListener::bind(&cfg.socket)?;
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&cfg.socket, std::fs::Permissions::from_mode(0o600))?;
    }
    let pid_path = cfg.state_dir.join("starfaned.pid");
    write_private(&pid_path, std::process::id().to_string().as_bytes())?;
    write_private(
        &cfg.state_dir.join("web.token"),
        core.web_token().as_bytes(),
    )?;
    log::info!(
        "starfaned {} listening on {} (web {}:{})",
        VERSION,
        cfg.socket.display(),
        core.config().web.bind,
        core.config().web.port
    );

    // Serve UDS and Web immediately using persisted `state.json` so daemon upgrades
    // restore browser connectivity in tens of milliseconds instead of blocking on tmux discovery.
    let mut uds_handle = tokio::spawn(crate::uds::serve(core.clone(), listener));
    let mut web_handle = tokio::spawn({
        let c = core.clone();
        async move {
            if let Err(e) = crate::web::serve(c).await {
                log::error!("web server stopped: {e}");
            }
        }
    });
    core.spawn_usage_backfill();
    tokio::spawn(crate::lark::run(core.clone()));
    tokio::spawn(crate::im::run(core.clone()));
    {
        // Startup auto-restore MUST run before initial scan or periodic backup so an empty tmux
        // server after reboot never overwrites `latest.json`.
        let c = core.clone();
        tokio::spawn(async move {
            let mut shut = c.subscribe_shutdown();
            if c.is_shutting_down() {
                return;
            }
            c.maybe_auto_restore_on_start().await;
            c.inner.startup_restore_done.store(true, Ordering::Release);
            if c.is_shutting_down() {
                return;
            }
            if c.config().tmux.backup.enabled {
                let bc = c.clone();
                let secs = c.config().tmux.backup.interval_secs.max(10);
                tokio::spawn(async move {
                    let mut bshut = bc.subscribe_shutdown();
                    let mut tick = tokio::time::interval(Duration::from_secs(secs));
                    loop {
                        tokio::select! {
                            _ = wait_shutdown(&mut bshut) => return,
                            _ = tick.tick() => {}
                        }
                        if bc.config().tmux.backup.include_remote_hosts {
                            let rep = bc.backup_all_hosts_tmux(false).await;
                            for h in &rep.hosts {
                                if let Some(ref err) = h.error {
                                    if h.online {
                                        log::warn!(
                                            "tmux backup for host {} failed: {err}",
                                            h.host_id
                                        );
                                    } else {
                                        log::debug!(
                                            "tmux backup for offline host {} skipped: {err}",
                                            h.host_id
                                        );
                                    }
                                } else if h.outcome.saved {
                                    log::info!(
                                        "tmux backup saved ({}): sessions={} windows={} panes={} resumable={}",
                                        h.host_id,
                                        h.outcome.session_count,
                                        h.outcome.window_count,
                                        h.outcome.pane_count,
                                        h.outcome.resumable_agent_count
                                    );
                                }
                            }
                        } else {
                            match bc.backup_tmux(false).await {
                                Ok(out) if out.saved => {
                                    log::info!(
                                        "tmux backup saved: sessions={} windows={} panes={} resumable={}",
                                        out.session_count,
                                        out.window_count,
                                        out.pane_count,
                                        out.resumable_agent_count
                                    );
                                }
                                Ok(_) => {}
                                Err(e) => log::warn!("tmux backup failed: {}", e.message),
                            }
                        }
                    }
                });
            }
            c.sync_discovered_panes().await;
            c.sweep_agy_disk_guard().await;
            let mut tick = tokio::time::interval(DISCOVER_INTERVAL);
            tick.tick().await; // skip immediate tick (already scanned above)
            loop {
                tokio::select! {
                    _ = wait_shutdown(&mut shut) => return,
                    _ = tick.tick() => {
                        c.sync_discovered_panes().await;
                        c.sweep_pending_idle_inbox().await;
                        c.sweep_idle_auto_suspend().await;
                        c.sweep_transient_error_recovery().await;
                        c.sweep_agy_disk_guard().await;
                    }
                }
            }
        });
    }
    core.spawn_remote_host_supervisors();
    {
        let mc = core.clone();
        tokio::spawn(async move {
            let _ = mc.model_catalog_for_host_with_status(None, false).await;
        });
    }
    {
        let sc = core.clone();
        tokio::spawn(async move {
            let mut shut = sc.subscribe_shutdown();
            let mut tick = tokio::time::interval(Duration::from_secs(60));
            tick.tick().await;
            loop {
                tokio::select! {
                    _ = wait_shutdown(&mut shut) => return,
                    _ = tick.tick() => {
                        sc.run_skills_auto_sync_tick().await;
                    }
                }
            }
        });
    }
    if core.config().memory.auto_sync {
        let c = core.clone();
        let interval_secs = core.config().memory.sync_interval_secs.max(10);
        let wake = core.memory_sync_wake();
        tokio::spawn(async move {
            let mut shut = c.subscribe_shutdown();
            let run_once = |core_ref: Core| async move {
                match tokio::task::spawn_blocking(move || core_ref.sync_local_native_memories())
                    .await
                {
                    Ok(Ok(res)) => {
                        if res.inserted > 0 || res.updated > 0 {
                            log::info!(
                                "local core memories auto-synced: inserted={} updated={} unchanged={} active={}",
                                res.inserted,
                                res.updated,
                                res.unchanged,
                                res.active_total
                            );
                        }
                    }
                    Ok(Err(e)) => log::warn!("local core memory auto-sync failed: {}", e.message),
                    Err(e) => log::warn!("local core memory auto-sync task panicked: {e}"),
                }
            };

            run_once(c.clone()).await;
            let mut tick = tokio::time::interval(Duration::from_secs(interval_secs));
            tick.tick().await;
            loop {
                tokio::select! {
                    _ = wait_shutdown(&mut shut) => return,
                    _ = tick.tick() => {
                        run_once(c.clone()).await;
                    }
                    _ = wake.notified() => {
                        tokio::select! {
                            _ = wait_shutdown(&mut shut) => return,
                            _ = tokio::time::sleep(Duration::from_millis(2500)) => {}
                        }
                        run_once(c.clone()).await;
                    }
                }
            }
        });
    }
    {
        let c = core.clone();
        tokio::spawn(async move {
            let mut shut = c.subscribe_shutdown();
            let mut tick = tokio::time::interval(SNAPSHOT_INTERVAL);
            loop {
                tokio::select! {
                    _ = wait_shutdown(&mut shut) => return,
                    _ = tick.tick() => {
                        c.flush_snapshot_async().await;
                        c.flush_usage_async().await;
                    }
                }
            }
        });
    }
    {
        let c = core.clone();
        tokio::spawn(async move {
            let mut shut = c.subscribe_shutdown();
            let mut tick = tokio::time::interval(SPOOL_INTERVAL);
            loop {
                tokio::select! {
                    _ = wait_shutdown(&mut shut) => return,
                    _ = tick.tick() => c.drain_spool().await,
                }
            }
        });
    }
    {
        let c = core.clone();
        tokio::spawn(async move {
            let mut shut = c.subscribe_shutdown();
            tokio::select! {
                _ = wait_shutdown(&mut shut) => return,
                _ = tokio::time::sleep(MAINTENANCE_INITIAL_DELAY) => {}
            }
            let mut maint_tick = tokio::time::interval(MAINTENANCE_INTERVAL);
            let mut prune_tick = tokio::time::interval(SESSION_PRUNE_INTERVAL);
            // Skip immediate first fire (startup already ran prune_stale_sessions).
            prune_tick.tick().await;
            loop {
                tokio::select! {
                    _ = wait_shutdown(&mut shut) => return,
                    _ = prune_tick.tick() => {
                        let pruned = c.prune_stale_ended_sessions(id::now_ms());
                        if pruned > 0 {
                            log::info!("runtime maintenance: pruned {} stale ended session(s)", pruned);
                        }
                    }
                    _ = maint_tick.tick() => {
                        c.flush_pending_events().await;
                        let store = c.inner.store.clone();
                        match tokio::task::spawn_blocking(move || store.run_maintenance(id::now_ms())).await {
                            Ok(Ok(rep)) => {
                                if rep.db.pruned_events > 0
                                    || rep.db.pruned_audit_logs > 0
                                    || rep.removed_input_files > 0
                                    || rep.removed_legacy_event_files > 0
                                    || rep.removed_stale_tmp_files > 0
                                {
                                    log::info!(
                                        "store maintenance: pruned events={}, audit={}, inputs={} ({}B), legacy_events={}, tmp={}",
                                        rep.db.pruned_events,
                                        rep.db.pruned_audit_logs,
                                        rep.removed_input_files,
                                        rep.freed_input_bytes,
                                        rep.removed_legacy_event_files,
                                        rep.removed_stale_tmp_files,
                                    );
                                }
                            }
                            Ok(Err(e)) => log::warn!("store maintenance failed: {e}"),
                            Err(e) => log::warn!("store maintenance task panicked: {e}"),
                        }
                    }
                }
            }
        });
    }

    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    // A daemon auto-started from a hook shares the agent's process group; ignore
    // SIGHUP so closing that terminal does not take the daemon down.
    let mut hup = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())?;
    tokio::spawn(async move {
        while hup.recv().await.is_some() {
            log::info!("SIGHUP ignored");
        }
    });
    tokio::select! {
        _ = core.inner.shutdown.notified() => log::info!("shutdown requested"),
        _ = tokio::signal::ctrl_c() => log::info!("SIGINT received"),
        _ = term.recv() => log::info!("SIGTERM received"),
    }
    // Signal graceful Web/SSE + UDS teardown immediately so SSE clients reconnect without stall
    // and TCP port releases rapidly.
    core.request_shutdown();
    core.flush_pending_events().await;
    core.mark_dirty();
    core.flush_snapshot_sync();
    core.flush_usage_sync();
    if tokio::time::timeout(Duration::from_millis(250), &mut web_handle)
        .await
        .is_err()
    {
        web_handle.abort();
    }
    if tokio::time::timeout(Duration::from_millis(100), &mut uds_handle)
        .await
        .is_err()
    {
        uds_handle.abort();
    }
    if core.config().tmux.backup.enabled && core.inner.startup_restore_done.load(Ordering::Acquire)
    {
        match tokio::time::timeout(Duration::from_millis(400), core.backup_tmux_for_shutdown())
            .await
        {
            Ok(Ok(_)) => {}
            Ok(Err(e)) => log::warn!("shutdown tmux backup failed: {}", e.message),
            Err(_) => log::warn!("shutdown tmux backup timed out after 400ms"),
        }
    }
    for p in [&cfg.socket, &pid_path] {
        if let Err(e) = std::fs::remove_file(p) {
            log::warn!("cleanup {}: {e}", p.display());
        }
    }
    Ok(())
}

#[cfg(test)]
pub(crate) fn build_core_with_mock_provider<P: NodeProvider + 'static>(
    root: &Path,
    cfg: StarfaneConfig,
    provider: Arc<P>,
) -> Core {
    let base = Core::new(&DaemonConfig {
        state_dir: root.join("state"),
        socket: root.join("state/starfaned.sock"),
        config: cfg.clone(),
        web_dir: None,
        foreground: true,
    })
    .unwrap();
    let hid = provider.host_id().clone();
    let wake = Arc::new(Notify::new());
    let mut remote_nodes: HashMap<HostId, Arc<dyn NodeProvider>> = HashMap::new();
    remote_nodes.insert(hid.clone(), provider);
    let mut remote_wake = HashMap::new();
    remote_wake.insert(hid.clone(), wake);
    let mut state = State::default();
    state.hosts.insert(
        hid.clone(),
        HostRecord {
            id: hid,
            display_name: "Mock Host".into(),
            kind: HostKind::Ssh,
            status: HostStatus::Offline,
            active_endpoint: None,
            last_seen_ms: None,
            error: None,
            session_count: 0,
            rtt_ms: None,
            sync_ms: None,
            next_retry_ms: None,
            retry_paused: false,
            has_ssh_target: true,
            auto_suspend_idle_mins: None,
            available_agents: Vec::new(),
        },
    );
    let (events, _) = broadcast::channel(EVENT_CHANNEL);
    let (notice_tx, notice_rx) = mpsc::unbounded_channel();
    let (im_notice_tx, _) = broadcast::channel(128);
    Core {
        inner: Arc::new(Inner {
            cfg: base.inner.cfg.clone(),
            config_path: base.inner.config_path.clone(),
            state_dir: base.inner.state_dir.clone(),
            web_dir: None,
            started_ms: base.inner.started_ms,
            web_token: base.inner.web_token.clone(),
            state: Mutex::new(state),
            events,
            replay: Mutex::new(VecDeque::with_capacity(SSE_REPLAY_CAPACITY)),
            seq: AtomicU64::new(0),
            sse_subscribers: Arc::new(AtomicUsize::new(0)),
            sse_wake: Arc::new(Notify::new()),
            notice_tx,
            notice_rx: Mutex::new(Some(notice_rx)),
            im_notice_tx,
            feishu: RwLock::new(None),
            feishu_diag: Arc::new(crate::feishu_diag::FeishuDiagnosticsTracker::new()),
            tmux: base.inner.tmux.clone(),
            mux: base.inner.mux.clone(),
            access_gate: base.inner.access_gate.clone(),
            notify_router: NotifyRouter::from_config(&cfg),
            shared_remote_mirror: Arc::clone(&base.inner.shared_remote_mirror),
            node_configs: RwLock::new(cfg.nodes.clone()),
            remote_nodes: RwLock::new(remote_nodes),
            remote_wake: RwLock::new(remote_wake),
            remote_cancel: RwLock::new(HashMap::new()),
            supervisors_started: AtomicBool::new(false),
            store: Store::new(root.join("state")),
            acks: Mutex::new(HashMap::new()),
            dirty: AtomicBool::new(false),
            snapshot_in_flight: AtomicBool::new(false),
            shutdown: Notify::new(),
            shutdown_tx: watch::channel(false).0,
            startup_restore_done: AtomicBool::new(false),
            last_attention: Mutex::new(Vec::new()),
            model_catalog: Mutex::new(None),
            model_catalog_lock: tokio::sync::Mutex::new(()),
            model_catalog_refreshing: AtomicBool::new(false),
            remote_model_catalogs: Mutex::new(HashMap::new()),
            slash_cache: Mutex::new(slash::SlashCache::default()),
            remote_slash_cache: Mutex::new(HashMap::new()),
            telemetry: Mutex::new(TelemetryCaches::default()),
            transcript_index: Arc::new(transcript::TranscriptIndexCache::default()),
            doc_registry: Arc::new(linked_docs::DocMatcherRegistry::default()),
            doc_resolvers: Vec::new(),
            doc_title_cache: Arc::new(linked_docs::DocTitleCache::default()),
            recovery: Mutex::new(recovery::RecoveryTracker::default()),
            idle_poke: Mutex::new(delivery::IdlePokeTracker::default()),
            discovery_cache: Mutex::new(discover::DiscoveryScanCache::default()),
            usage_ledger: Mutex::new(usage::UsageLedger::load(&base.inner.state_dir)),
            quota: Arc::new(quota::QuotaManager::new()),
            sync_client: crate::sync::MutagenClient::new(base.inner.cfg.effective_sync_config()),
            migrations: Mutex::new(HashMap::new()),
            remote_auto_restored: Mutex::new(HashSet::new()),
            memory_sync: Mutex::new(memory::MemorySyncRuntime::new(&base.inner.cfg.memory, 0)),
            skills_cache: Mutex::new(skills::SkillsCache::default()),
            pairing: pairing::PairingService::new(),
            ports_cache: Mutex::new(ports::PortsCache::default()),
            capture_cache: Mutex::new(CaptureCache::default()),
            disk_guard: Mutex::new(disk_guard::DiskGuardState::default()),
            agent_upgrades: Mutex::new(agent_upgrade::AgentUpgradeState::default()),
            event_batch_tx: OnceLock::new(),
        }),
    }
}

fn load_or_create_web_token(state_dir: &Path) -> String {
    let path = state_dir.join("web.token");
    if let Ok(raw) = std::fs::read_to_string(&path) {
        let trimmed = raw.trim();
        let valid = !trimmed.is_empty()
            && trimmed.len() >= 16
            && trimmed.len() <= 128
            && trimmed
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
        if valid {
            return trimmed.to_string();
        }
    }
    let tok = id::new_id("W").to_lowercase().replace('-', "");
    if let Err(e) = write_private(&path, tok.as_bytes()) {
        log::warn!("failed to persist web token to {}: {e}", path.display());
    }
    tok
}

#[cfg(test)]
mod push_tests {
    use super::*;
    use crate::config::NotifyOwnership;
    use crate::core::transcript::TranscriptResponse;
    use crate::nodes::{RemoteSpawnOutcome, RemoteSpawnReq};
    use crate::notice::BoxFuture;
    use starfane_tmux::{CaptureRequest, PanePreview};
    use std::sync::atomic::AtomicUsize;

    struct MockPushProvider {
        host_id: HostId,
        kind: HostKind,
        push_tx_slot: Mutex<Option<mpsc::UnboundedSender<HostPushSignal>>>,
        full_syncs: AtomicUsize,
        dirty_syncs: Mutex<Vec<Vec<PaneId>>>,
        sent_keys: Mutex<Vec<(SessionId, PaneId, Vec<String>)>>,
        capture_calls: AtomicUsize,
        capture_ok: AtomicBool,
        capture_delay_ms: AtomicU64,
    }

    impl MockPushProvider {
        fn new(id: &str, kind: HostKind) -> Self {
            Self {
                host_id: HostId::new(id),
                kind,
                push_tx_slot: Mutex::new(None),
                full_syncs: AtomicUsize::new(0),
                dirty_syncs: Mutex::new(Vec::new()),
                sent_keys: Mutex::new(Vec::new()),
                capture_calls: AtomicUsize::new(0),
                capture_ok: AtomicBool::new(false),
                capture_delay_ms: AtomicU64::new(0),
            }
        }

        fn mk_session(&self, raw_sid: &str, raw_pane: &str, state: SessionState) -> SessionRecord {
            SessionRecord {
                session_id: starfane_tmux::qualify_host_session(
                    &self.host_id,
                    &SessionId::new(raw_sid),
                ),
                agent: AgentKind::Claude,
                custom_agent: None,
                pane: Some(starfane_tmux::qualify_host_pane(
                    &self.host_id,
                    &PaneId::new(raw_pane),
                )),
                pane_resolution: PaneResolution::Env,
                cwd: Some("/srv/app".into()),
                git_root: Some("/srv/app".into()),
                model: Some("opus".into()),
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
                confidence: Confidence::Heuristic,
                tmux_target: Some("dev:0.0".into()),
                tmux_label: Some("dev-main".into()),
                discovered_only: true,
                transcript_path: None,
                metrics: None,
                host_id: Some(self.host_id.clone()),
                host_display_name: Some("Mock Host".into()),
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
    }

    impl NodeProvider for MockPushProvider {
        fn host_id(&self) -> &HostId {
            &self.host_id
        }
        fn kind(&self) -> HostKind {
            self.kind
        }
        fn default_display_name(&self) -> &str {
            "Mock Host"
        }
        fn notify_ownership(&self) -> NotifyOwnership {
            NotifyOwnership::Hub
        }
        fn sync_with_claimed<'a>(
            &'a self,
            display_name: &'a str,
            _claimed_external_ids: &'a HashSet<String>,
        ) -> BoxFuture<'a, Result<NodeSnapshot, String>> {
            let n = self.full_syncs.fetch_add(1, Ordering::SeqCst) + 1;
            let disp = display_name.to_string();
            Box::pin(async move {
                Ok(NodeSnapshot {
                    host: HostRecord {
                        id: self.host_id.clone(),
                        display_name: disp,
                        kind: self.kind,
                        status: HostStatus::Online,
                        active_endpoint: Some("ssh://mock".into()),
                        last_seen_ms: Some(id::now_ms()),
                        error: None,
                        session_count: 2,
                        rtt_ms: Some(11),
                        sync_ms: Some(42 + n as u64),
                        next_retry_ms: None,
                        retry_paused: false,
                        has_ssh_target: self.kind == HostKind::Ssh,
                        auto_suspend_idle_mins: None,
                        available_agents: Vec::new(),
                    },
                    sessions: vec![
                        self.mk_session("tmux-%1", "%1", SessionState::Idle),
                        self.mk_session("tmux-%2", "%2", SessionState::Idle),
                    ],
                    live_pane_ids: HashSet::new(),
                    events: Vec::new(),
                    output_deltas: Vec::new(),
                    handoff_statuses: BTreeMap::new(),
                })
            })
        }
        fn sync_dirty_panes<'a>(
            &'a self,
            display_name: &'a str,
            dirty_panes: &'a [PaneId],
            _claimed_external_ids: &'a HashSet<String>,
        ) -> BoxFuture<'a, Result<NodeSnapshot, String>> {
            self.dirty_syncs.lock().unwrap().push(dirty_panes.to_vec());
            let disp = display_name.to_string();
            Box::pin(async move {
                // Return ONLY the dirty session %1 plus an inline Output delta; sibling %2 is omitted!
                Ok(NodeSnapshot {
                    host: HostRecord {
                        id: self.host_id.clone(),
                        display_name: disp,
                        kind: self.kind,
                        status: HostStatus::Online,
                        active_endpoint: Some("ssh://mock".into()),
                        last_seen_ms: Some(id::now_ms()),
                        error: None,
                        session_count: 1,
                        rtt_ms: Some(10),
                        sync_ms: Some(18),
                        next_retry_ms: None,
                        retry_paused: false,
                        has_ssh_target: self.kind == HostKind::Ssh,
                        auto_suspend_idle_mins: None,
                        available_agents: Vec::new(),
                    },
                    sessions: vec![self.mk_session("tmux-%1", "%1", SessionState::Working)],
                    live_pane_ids: HashSet::new(),
                    events: Vec::new(),
                    output_deltas: vec![DaemonEvent::Output {
                        seq: 0,
                        session_id: SessionId::new("tmux-%1"),
                        start_seq: Some(3),
                        total_messages: Some(4),
                        appended_messages: vec![
                            serde_json::json!({"role":"assistant","text":"fast push"}),
                        ],
                        live_tail: Some("streaming...".into()),
                        metrics: None,
                        dirty: false,
                    }],
                    handoff_statuses: BTreeMap::new(),
                })
            })
        }
        fn spawn_push_watcher(
            &self,
            tx: mpsc::UnboundedSender<HostPushSignal>,
        ) -> Option<tokio::task::JoinHandle<()>> {
            *self.push_tx_slot.lock().unwrap() = Some(tx);
            Some(tokio::spawn(async {
                std::future::pending::<()>().await;
            }))
        }
        fn list_tmux_sessions(&self) -> BoxFuture<'_, Result<Vec<String>, ApiError>> {
            Box::pin(async { Ok(Vec::new()) })
        }
        fn spawn_session<'a>(
            &'a self,
            _display_name: &'a str,
            _req: &'a RemoteSpawnReq,
        ) -> BoxFuture<'a, Result<RemoteSpawnOutcome, ApiError>> {
            Box::pin(async { Err(ApiError::internal("unused")) })
        }
        fn stage_input_files<'a>(
            &'a self,
            files: &'a [(String, PathBuf)],
        ) -> BoxFuture<'a, Result<HashMap<PathBuf, String>, ApiError>> {
            let mut out = HashMap::with_capacity(files.len());
            for (name, lp) in files {
                out.insert(lp.clone(), format!("/remote/{}/{name}", self.host_id));
            }
            Box::pin(async move { Ok(out) })
        }
        fn probe_now(&self) -> BoxFuture<'_, Result<HostProbeOutcome, ApiError>> {
            Box::pin(async { Err(ApiError::internal("unused")) })
        }
        fn rtt_ms(&self) -> Option<u64> {
            Some(10)
        }
        fn sync_ms(&self) -> Option<u64> {
            Some(18)
        }
        fn next_retry_ms(&self) -> Option<u64> {
            None
        }
        fn circuit_status(&self) -> HostStatus {
            HostStatus::Online
        }
        fn capture_pane<'a>(
            &'a self,
            local_pane: &'a PaneId,
            req: &'a CaptureRequest,
        ) -> BoxFuture<'a, Result<PanePreview, ApiError>> {
            let calls = self.capture_calls.fetch_add(1, Ordering::SeqCst) + 1;
            let delay_ms = self.capture_delay_ms.load(Ordering::Acquire);
            let ok = self.capture_ok.load(Ordering::Acquire);
            let pane = local_pane.clone();
            let lines = req.lines;
            Box::pin(async move {
                if !ok {
                    return Err(ApiError::internal("unused"));
                }
                if delay_ms > 0 {
                    tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                }
                Ok(PanePreview {
                    pane_id: pane,
                    lines,
                    text: format!("capture-{calls}"),
                    in_mode: false,
                    dead: false,
                    total_lines: 1,
                    start_line: 0,
                    has_more: false,
                    next_before_line: None,
                    truncated: false,
                    pane_width: Some(80),
                    pane_height: Some(24),
                    can_resize: Some(false),
                })
            })
        }
        fn fetch_transcript<'a>(
            &'a self,
            _remote_session: &'a SessionId,
            _query: &'a TranscriptQuery,
        ) -> BoxFuture<'a, Result<TranscriptResponse, ApiError>> {
            Box::pin(async { Err(ApiError::internal("unused")) })
        }
        fn dispatch_interactive<'a>(
            &'a self,
            _remote_session: Option<&'a SessionId>,
            _local_pane: &'a PaneId,
            _text: &'a str,
            _settle_ms: u64,
        ) -> BoxFuture<'a, Result<DeliveryReport, ApiError>> {
            Box::pin(async { Err(ApiError::internal("unused")) })
        }
        fn focus_pane<'a>(
            &'a self,
            _remote_session: &'a SessionId,
            _local_pane: &'a PaneId,
        ) -> BoxFuture<'a, Result<serde_json::Value, ApiError>> {
            Box::pin(async { Err(ApiError::internal("unused")) })
        }
        fn send_keys_and_text<'a>(
            &'a self,
            remote_session: &'a SessionId,
            local_pane: &'a PaneId,
            keys: &'a [String],
            _text: Option<&'a str>,
            _submit_text: bool,
        ) -> BoxFuture<'a, Result<(), ApiError>> {
            self.sent_keys.lock().unwrap().push((
                remote_session.clone(),
                local_pane.clone(),
                keys.to_vec(),
            ));
            Box::pin(async { Ok(()) })
        }
        fn close_pane<'a>(
            &'a self,
            _remote_session: &'a SessionId,
            _local_pane: &'a PaneId,
        ) -> BoxFuture<'a, Result<serde_json::Value, ApiError>> {
            Box::pin(async { Err(ApiError::internal("unused")) })
        }
    }

    fn build_core_with_mock_provider(
        root: &Path,
        provider: Arc<MockPushProvider>,
    ) -> (Core, HostId, Arc<Notify>) {
        let mut cfg = StarfaneConfig::default();
        cfg.paths.tmux = "/usr/bin/false".into();
        cfg.zellij.enabled = false;
        let base = Core::new(&DaemonConfig {
            state_dir: root.join("state"),
            socket: root.join("state/starfaned.sock"),
            config: cfg.clone(),
            web_dir: None,
            foreground: true,
        })
        .unwrap();
        let hid = provider.host_id().clone();
        let wake = Arc::new(Notify::new());
        let mut remote_nodes: HashMap<HostId, Arc<dyn NodeProvider>> = HashMap::new();
        remote_nodes.insert(hid.clone(), provider);
        let mut remote_wake = HashMap::new();
        remote_wake.insert(hid.clone(), wake.clone());
        let mut state = State::default();
        state.hosts.insert(
            hid.clone(),
            HostRecord {
                id: hid.clone(),
                display_name: "Mock Host".into(),
                kind: HostKind::Ssh,
                status: HostStatus::Offline,
                active_endpoint: None,
                last_seen_ms: None,
                error: None,
                session_count: 0,
                rtt_ms: None,
                sync_ms: None,
                next_retry_ms: None,
                retry_paused: false,
                has_ssh_target: true,
                auto_suspend_idle_mins: None,
                available_agents: Vec::new(),
            },
        );
        let (events, _) = broadcast::channel(EVENT_CHANNEL);
        let (notice_tx, notice_rx) = mpsc::unbounded_channel();
        let (im_notice_tx, _) = broadcast::channel(128);
        let core = Core {
            inner: Arc::new(Inner {
                cfg: base.inner.cfg.clone(),
                config_path: base.inner.config_path.clone(),
                state_dir: base.inner.state_dir.clone(),
                web_dir: None,
                started_ms: base.inner.started_ms,
                web_token: base.inner.web_token.clone(),
                state: Mutex::new(state),
                events,
                replay: Mutex::new(VecDeque::with_capacity(SSE_REPLAY_CAPACITY)),
                seq: AtomicU64::new(0),
                sse_subscribers: Arc::new(AtomicUsize::new(0)),
                sse_wake: Arc::new(Notify::new()),
                notice_tx,
                notice_rx: Mutex::new(Some(notice_rx)),
                im_notice_tx,
                feishu: RwLock::new(None),
                feishu_diag: Arc::new(crate::feishu_diag::FeishuDiagnosticsTracker::new()),
                tmux: base.inner.tmux.clone(),
                mux: base.inner.mux.clone(),
                access_gate: base.inner.access_gate.clone(),
                notify_router: NotifyRouter::from_config(&cfg),
                shared_remote_mirror: Arc::clone(&base.inner.shared_remote_mirror),
                node_configs: RwLock::new(cfg.nodes.clone()),
                remote_nodes: RwLock::new(remote_nodes),
                remote_wake: RwLock::new(remote_wake),
                remote_cancel: RwLock::new(HashMap::new()),
                supervisors_started: AtomicBool::new(false),
                store: Store::new(root.join("state")),
                acks: Mutex::new(HashMap::new()),
                dirty: AtomicBool::new(false),
                snapshot_in_flight: AtomicBool::new(false),
                shutdown: Notify::new(),
                shutdown_tx: watch::channel(false).0,
                startup_restore_done: AtomicBool::new(false),
                last_attention: Mutex::new(Vec::new()),
                model_catalog: Mutex::new(None),
                model_catalog_lock: tokio::sync::Mutex::new(()),
                model_catalog_refreshing: AtomicBool::new(false),
                remote_model_catalogs: Mutex::new(HashMap::new()),
                slash_cache: Mutex::new(slash::SlashCache::default()),
                remote_slash_cache: Mutex::new(HashMap::new()),
                telemetry: Mutex::new(TelemetryCaches::default()),
                transcript_index: Arc::new(transcript::TranscriptIndexCache::default()),
                doc_registry: Arc::new(linked_docs::DocMatcherRegistry::default()),
                doc_resolvers: Vec::new(),
                doc_title_cache: Arc::new(linked_docs::DocTitleCache::default()),
                recovery: Mutex::new(recovery::RecoveryTracker::default()),
                idle_poke: Mutex::new(delivery::IdlePokeTracker::default()),
                discovery_cache: Mutex::new(discover::DiscoveryScanCache::default()),
                usage_ledger: Mutex::new(usage::UsageLedger::load(&base.inner.state_dir)),
                quota: Arc::new(quota::QuotaManager::new()),
                sync_client: crate::sync::MutagenClient::new(
                    base.inner.cfg.effective_sync_config(),
                ),
                migrations: Mutex::new(HashMap::new()),
                remote_auto_restored: Mutex::new(HashSet::new()),
                memory_sync: Mutex::new(memory::MemorySyncRuntime::new(&base.inner.cfg.memory, 0)),
                skills_cache: Mutex::new(skills::SkillsCache::default()),
                pairing: pairing::PairingService::new(),
                ports_cache: Mutex::new(ports::PortsCache::default()),
                capture_cache: Mutex::new(CaptureCache::default()),
                disk_guard: Mutex::new(disk_guard::DiskGuardState::default()),
                agent_upgrades: Mutex::new(agent_upgrade::AgentUpgradeState::default()),
                event_batch_tx: OnceLock::new(),
            }),
        };
        (core, hid, wake)
    }

    #[test]
    fn make_output_event_enforces_32kib_inline_budget() {
        let small = make_output_event(
            1,
            SessionId::new("s1"),
            Some(0),
            Some(1),
            vec![serde_json::json!({"role": "assistant", "text": "ok"})],
            Some("tail".into()),
            None,
            false,
        );
        match small {
            DaemonEvent::Output {
                appended_messages,
                dirty,
                ..
            } => {
                assert_eq!(appended_messages.len(), 1);
                assert!(!dirty);
            }
            other => panic!("unexpected {other:?}"),
        }

        let big = make_output_event(
            2,
            SessionId::new("s1"),
            Some(1),
            Some(2),
            vec![serde_json::json!({"role": "assistant", "text": "a".repeat(33 * 1024)})],
            None,
            None,
            false,
        );
        match big {
            DaemonEvent::Output {
                appended_messages,
                dirty,
                ..
            } => {
                assert!(appended_messages.is_empty());
                assert!(dirty);
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[tokio::test]
    async fn remote_push_supervisor_handles_dirty_panes_peer_events_and_full_sync() {
        let root = std::env::temp_dir().join(format!("starfane-push-sup-{}", id::new_id("T")));
        let provider = Arc::new(MockPushProvider::new("mac-xiling", HostKind::Ssh));
        let (core, hid, wake) = build_core_with_mock_provider(&root, provider.clone());
        let mut sse = core.subscribe();

        let sup_core = core.clone();
        let sup_hid = hid.clone();
        let sup = tokio::spawn(async move {
            let (_cancel_tx, cancel_rx) = watch::channel(false);
            sup_core
                .run_remote_host_supervisor(sup_hid, wake, cancel_rx)
                .await;
        });

        // Wait until initial sync finishes and push watcher registers its tx.
        let push_tx = loop {
            if let Some(tx) = provider.push_tx_slot.lock().unwrap().clone() {
                break tx;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        assert_eq!(provider.full_syncs.load(Ordering::SeqCst), 1);
        {
            let st = lock(&core.inner.state);
            assert!(st
                .sessions
                .contains_key(&SessionId::new("mac-xiling:tmux-%1")));
            assert!(st
                .sessions
                .contains_key(&SessionId::new("mac-xiling:tmux-%2")));
            assert_eq!(st.hosts[&hid].sync_ms, Some(43));
        }

        // 1. Send DirtyPanes([%1]) -> targeted sync_dirty_panes updates %1, keeps %2 alive, updates sync_ms=18, broadcasts Output!
        push_tx
            .send(HostPushSignal::DirtyPanes(vec![PaneId::new("%1")]))
            .unwrap();

        let mut saw_dirty_output = false;
        let mut saw_sync_ms_18 = false;
        let deadline = tokio::time::sleep(Duration::from_secs(2));
        tokio::pin!(deadline);
        while !saw_dirty_output || !saw_sync_ms_18 {
            tokio::select! {
                _ = &mut deadline => panic!("timed out waiting for DirtyPanes output/host SSE"),
                Ok(ev) = sse.recv() => {
                    match &ev.event {
                        DaemonEvent::Output { session_id, start_seq, total_messages, appended_messages, dirty, .. }
                            if session_id.as_str() == "mac-xiling:tmux-%1" =>
                        {
                            assert_eq!(*start_seq, Some(3));
                            assert_eq!(*total_messages, Some(4));
                            assert_eq!(appended_messages.len(), 1);
                            assert!(!dirty);
                            saw_dirty_output = true;
                        }
                        DaemonEvent::Host { host, .. } if host.id == hid && host.sync_ms == Some(18) => {
                            assert_eq!(host.session_count, 2, "partial dirty sync must NOT reap non-dirty sibling %2");
                            saw_sync_ms_18 = true;
                        }
                        _ => {}
                    }
                }
            }
        }
        assert_eq!(provider.dirty_syncs.lock().unwrap().len(), 1);
        assert!(lock(&core.inner.state)
            .sessions
            .get(&SessionId::new("mac-xiling:tmux-%2"))
            .is_some_and(|s| s.state != SessionState::Ended));

        // 2. Send PeerEvent(Output) for unqualified session -> qualified & forwarded to Hub SSE!
        push_tx
            .send(HostPushSignal::PeerEvent(DaemonEvent::Output {
                seq: 99,
                session_id: SessionId::new("tmux-%2"),
                start_seq: Some(10),
                total_messages: Some(11),
                appended_messages: vec![serde_json::json!({"role":"assistant","text":"peer push"})],
                live_tail: None,
                metrics: None,
                dirty: false,
            }))
            .unwrap();
        // Foreign-federated session must be ignored (no loop).
        push_tx
            .send(HostPushSignal::PeerEvent(DaemonEvent::Output {
                seq: 100,
                session_id: SessionId::new("other-host:tmux-%9"),
                start_seq: Some(0),
                total_messages: Some(1),
                appended_messages: Vec::new(),
                live_tail: None,
                metrics: None,
                dirty: true,
            }))
            .unwrap();

        let mut saw_peer_output = false;
        let deadline2 = tokio::time::sleep(Duration::from_secs(2));
        tokio::pin!(deadline2);
        while !saw_peer_output {
            tokio::select! {
                _ = &mut deadline2 => panic!("timed out waiting for PeerEvent output SSE"),
                Ok(ev) = sse.recv() => {
                    if let DaemonEvent::Output { session_id, appended_messages, .. } = &ev.event {
                        assert_ne!(session_id.as_str(), "other-host:tmux-%9");
                        if session_id.as_str() == "mac-xiling:tmux-%2" {
                            assert_eq!(appended_messages[0]["text"], "peer push");
                            saw_peer_output = true;
                        }
                    }
                }
            }
        }

        // 3. Send Reconnect -> triggers immediate full sync (full_syncs == 2).
        push_tx.send(HostPushSignal::Reconnect).unwrap();
        let deadline3 = tokio::time::Instant::now() + Duration::from_secs(2);
        while provider.full_syncs.load(Ordering::SeqCst) < 2 {
            assert!(
                tokio::time::Instant::now() < deadline3,
                "timed out waiting for Reconnect full sync"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        core.request_shutdown();
        let _ = tokio::time::timeout(Duration::from_secs(1), sup).await;
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn dirty_panes_transition_out_of_working_schedules_single_followup() {
        struct TransitionMockProvider {
            host_id: HostId,
            push_tx_slot: Mutex<Option<mpsc::UnboundedSender<HostPushSignal>>>,
            next_dirty_state: Mutex<SessionState>,
            dirty_syncs: Mutex<Vec<Vec<PaneId>>>,
        }

        impl TransitionMockProvider {
            fn mk_session(
                &self,
                raw_sid: &str,
                raw_pane: &str,
                state: SessionState,
            ) -> SessionRecord {
                SessionRecord {
                    session_id: starfane_tmux::qualify_host_session(
                        &self.host_id,
                        &SessionId::new(raw_sid),
                    ),
                    agent: AgentKind::Claude,
                    custom_agent: None,
                    pane: Some(starfane_tmux::qualify_host_pane(
                        &self.host_id,
                        &PaneId::new(raw_pane),
                    )),
                    pane_resolution: PaneResolution::Env,
                    cwd: Some("/srv/app".into()),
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
                    confidence: Confidence::Heuristic,
                    tmux_target: Some("dev:0.0".into()),
                    tmux_label: Some("dev-main".into()),
                    discovered_only: true,
                    transcript_path: None,
                    metrics: None,
                    host_id: Some(self.host_id.clone()),
                    host_display_name: Some("Mock Host".into()),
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
        }

        impl NodeProvider for TransitionMockProvider {
            fn host_id(&self) -> &HostId {
                &self.host_id
            }
            fn kind(&self) -> HostKind {
                HostKind::Ssh
            }
            fn default_display_name(&self) -> &str {
                "Mock Host"
            }
            fn notify_ownership(&self) -> NotifyOwnership {
                NotifyOwnership::Hub
            }
            fn sync_with_claimed<'a>(
                &'a self,
                display_name: &'a str,
                _claimed: &'a HashSet<String>,
            ) -> BoxFuture<'a, Result<NodeSnapshot, String>> {
                let disp = display_name.to_string();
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
                            session_count: 1,
                            rtt_ms: Some(5),
                            sync_ms: Some(5),
                            next_retry_ms: None,
                            retry_paused: false,
                            has_ssh_target: true,
                            auto_suspend_idle_mins: None,
                            available_agents: Vec::new(),
                        },
                        sessions: vec![self.mk_session("tmux-%1", "%1", SessionState::Working)],
                        live_pane_ids: HashSet::new(),
                        events: Vec::new(),
                        output_deltas: Vec::new(),
                        handoff_statuses: BTreeMap::new(),
                    })
                })
            }
            fn sync_dirty_panes<'a>(
                &'a self,
                display_name: &'a str,
                dirty_panes: &'a [PaneId],
                _claimed: &'a HashSet<String>,
            ) -> BoxFuture<'a, Result<NodeSnapshot, String>> {
                self.dirty_syncs.lock().unwrap().push(dirty_panes.to_vec());
                let call_idx = self.dirty_syncs.lock().unwrap().len();
                let st = *self.next_dirty_state.lock().unwrap();
                let disp = display_name.to_string();
                Box::pin(async move {
                    let deltas = if call_idx >= 2 {
                        vec![DaemonEvent::Output {
                            seq: 0,
                            session_id: SessionId::new("tmux-%1"),
                            start_seq: Some(1),
                            total_messages: Some(2),
                            appended_messages: vec![
                                serde_json::json!({"role":"assistant","text":"late flush"}),
                            ],
                            live_tail: None,
                            metrics: None,
                            dirty: false,
                        }]
                    } else {
                        Vec::new()
                    };
                    Ok(NodeSnapshot {
                        host: HostRecord {
                            id: self.host_id.clone(),
                            display_name: disp,
                            kind: HostKind::Ssh,
                            status: HostStatus::Online,
                            active_endpoint: Some("ssh://mock".into()),
                            last_seen_ms: Some(id::now_ms()),
                            error: None,
                            session_count: 1,
                            rtt_ms: Some(5),
                            sync_ms: Some(5),
                            next_retry_ms: None,
                            retry_paused: false,
                            has_ssh_target: true,
                            auto_suspend_idle_mins: None,
                            available_agents: Vec::new(),
                        },
                        sessions: vec![self.mk_session("tmux-%1", "%1", st)],
                        live_pane_ids: HashSet::new(),
                        events: Vec::new(),
                        output_deltas: deltas,
                        handoff_statuses: BTreeMap::new(),
                    })
                })
            }
            fn spawn_push_watcher(
                &self,
                tx: mpsc::UnboundedSender<HostPushSignal>,
            ) -> Option<tokio::task::JoinHandle<()>> {
                *self.push_tx_slot.lock().unwrap() = Some(tx);
                Some(tokio::spawn(async {
                    std::future::pending::<()>().await;
                }))
            }
            fn list_tmux_sessions(&self) -> BoxFuture<'_, Result<Vec<String>, ApiError>> {
                Box::pin(async { Ok(Vec::new()) })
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
                Some(5)
            }
            fn sync_ms(&self) -> Option<u64> {
                Some(5)
            }
            fn next_retry_ms(&self) -> Option<u64> {
                None
            }
            fn circuit_status(&self) -> HostStatus {
                HostStatus::Online
            }
            fn capture_pane<'a>(
                &'a self,
                _: &'a PaneId,
                _: &'a CaptureRequest,
            ) -> BoxFuture<'a, Result<PanePreview, ApiError>> {
                Box::pin(async { Err(ApiError::internal("unused")) })
            }
            fn fetch_transcript<'a>(
                &'a self,
                _: &'a SessionId,
                _: &'a TranscriptQuery,
            ) -> BoxFuture<'a, Result<TranscriptResponse, ApiError>> {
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
        }

        let root = std::env::temp_dir().join(format!("starfane-followup-{}", id::new_id("T")));
        let provider = Arc::new(TransitionMockProvider {
            host_id: HostId::new("ssh-follow"),
            push_tx_slot: Mutex::new(None),
            next_dirty_state: Mutex::new(SessionState::Idle),
            dirty_syncs: Mutex::new(Vec::new()),
        });

        let mut cfg = StarfaneConfig::default();
        cfg.paths.tmux = "/usr/bin/false".into();
        cfg.zellij.enabled = false;
        let base = Core::new(&DaemonConfig {
            state_dir: root.join("state"),
            socket: root.join("state/starfaned.sock"),
            config: cfg.clone(),
            web_dir: None,
            foreground: true,
        })
        .unwrap();
        let hid = provider.host_id().clone();
        let wake = Arc::new(Notify::new());
        let mut remote_nodes: HashMap<HostId, Arc<dyn NodeProvider>> = HashMap::new();
        remote_nodes.insert(hid.clone(), provider.clone());
        let mut remote_wake = HashMap::new();
        remote_wake.insert(hid.clone(), wake.clone());
        let (events, _) = broadcast::channel(EVENT_CHANNEL);
        let (notice_tx, notice_rx) = mpsc::unbounded_channel();
        let (im_notice_tx, _) = broadcast::channel(128);
        let core = Core {
            inner: Arc::new(Inner {
                cfg: base.inner.cfg.clone(),
                config_path: base.inner.config_path.clone(),
                state_dir: base.inner.state_dir.clone(),
                web_dir: None,
                started_ms: base.inner.started_ms,
                web_token: base.inner.web_token.clone(),
                state: Mutex::new(State::default()),
                events,
                replay: Mutex::new(VecDeque::with_capacity(SSE_REPLAY_CAPACITY)),
                seq: AtomicU64::new(0),
                sse_subscribers: Arc::new(AtomicUsize::new(0)),
                sse_wake: Arc::new(Notify::new()),
                notice_tx,
                notice_rx: Mutex::new(Some(notice_rx)),
                im_notice_tx,
                feishu: RwLock::new(None),
                feishu_diag: Arc::new(crate::feishu_diag::FeishuDiagnosticsTracker::new()),
                tmux: base.inner.tmux.clone(),
                mux: base.inner.mux.clone(),
                access_gate: base.inner.access_gate.clone(),
                notify_router: NotifyRouter::from_config(&cfg),
                shared_remote_mirror: Arc::clone(&base.inner.shared_remote_mirror),
                node_configs: RwLock::new(cfg.nodes.clone()),
                remote_nodes: RwLock::new(remote_nodes),
                remote_wake: RwLock::new(remote_wake),
                remote_cancel: RwLock::new(HashMap::new()),
                supervisors_started: AtomicBool::new(false),
                store: Store::new(root.join("state")),
                acks: Mutex::new(HashMap::new()),
                dirty: AtomicBool::new(false),
                snapshot_in_flight: AtomicBool::new(false),
                shutdown: Notify::new(),
                shutdown_tx: watch::channel(false).0,
                startup_restore_done: AtomicBool::new(false),
                last_attention: Mutex::new(Vec::new()),
                model_catalog: Mutex::new(None),
                model_catalog_lock: tokio::sync::Mutex::new(()),
                model_catalog_refreshing: AtomicBool::new(false),
                remote_model_catalogs: Mutex::new(HashMap::new()),
                slash_cache: Mutex::new(slash::SlashCache::default()),
                remote_slash_cache: Mutex::new(HashMap::new()),
                telemetry: Mutex::new(TelemetryCaches::default()),
                transcript_index: Arc::new(transcript::TranscriptIndexCache::default()),
                doc_registry: Arc::new(linked_docs::DocMatcherRegistry::default()),
                doc_resolvers: Vec::new(),
                doc_title_cache: Arc::new(linked_docs::DocTitleCache::default()),
                recovery: Mutex::new(recovery::RecoveryTracker::default()),
                idle_poke: Mutex::new(delivery::IdlePokeTracker::default()),
                discovery_cache: Mutex::new(discover::DiscoveryScanCache::default()),
                usage_ledger: Mutex::new(usage::UsageLedger::load(&base.inner.state_dir)),
                quota: Arc::new(quota::QuotaManager::new()),
                sync_client: crate::sync::MutagenClient::new(
                    base.inner.cfg.effective_sync_config(),
                ),
                migrations: Mutex::new(HashMap::new()),
                remote_auto_restored: Mutex::new(HashSet::new()),
                memory_sync: Mutex::new(memory::MemorySyncRuntime::new(&base.inner.cfg.memory, 0)),
                skills_cache: Mutex::new(skills::SkillsCache::default()),
                pairing: pairing::PairingService::new(),
                ports_cache: Mutex::new(ports::PortsCache::default()),
                capture_cache: Mutex::new(CaptureCache::default()),
                disk_guard: Mutex::new(disk_guard::DiskGuardState::default()),
                agent_upgrades: Mutex::new(agent_upgrade::AgentUpgradeState::default()),
                event_batch_tx: OnceLock::new(),
            }),
        };

        let mut sse = core.subscribe();
        let sup_core = core.clone();
        let sup_hid = hid.clone();
        let sup = tokio::spawn(async move {
            let (_cancel_tx, cancel_rx) = watch::channel(false);
            sup_core
                .run_remote_host_supervisor(sup_hid, wake, cancel_rx)
                .await;
        });

        let push_tx = loop {
            if let Some(tx) = provider.push_tx_slot.lock().unwrap().clone() {
                break tx;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };

        // Trigger DirtyPanes([%1]) which transitions Working -> Idle.
        push_tx
            .send(HostPushSignal::DirtyPanes(vec![PaneId::new("%1")]))
            .unwrap();

        let mut saw_late_flush = false;
        let deadline = tokio::time::sleep(Duration::from_secs(3));
        tokio::pin!(deadline);
        while !saw_late_flush {
            tokio::select! {
                _ = &mut deadline => panic!("timed out waiting for 900ms follow-up output"),
                Ok(ev) = sse.recv() => {
                    if let DaemonEvent::Output { session_id, appended_messages, .. } = &ev.event {
                        if session_id.as_str() == "ssh-follow:tmux-%1"
                            && appended_messages.first().and_then(|m| m["text"].as_str()) == Some("late flush")
                        {
                            saw_late_flush = true;
                        }
                    }
                }
            }
        }
        assert!(saw_late_flush);

        // Wait 1.1s to verify the follow-up does NOT re-trigger/loop!
        tokio::time::sleep(Duration::from_millis(1100)).await;
        assert_eq!(provider.dirty_syncs.lock().unwrap().len(), 2);

        core.request_shutdown();
        let _ = tokio::time::timeout(Duration::from_secs(1), sup).await;
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn pause_host_retry_parks_supervisor_and_probe_resumes() {
        use std::sync::atomic::AtomicUsize;

        struct PausableMockProvider {
            host_id: HostId,
            paused: AtomicBool,
            healthy: AtomicBool,
            sync_calls: AtomicUsize,
            watcher_spawns: AtomicUsize,
            last_error: Mutex<Option<String>>,
            failures: AtomicUsize,
            next_retry: Mutex<Option<u64>>,
        }

        impl NodeProvider for PausableMockProvider {
            fn host_id(&self) -> &HostId {
                &self.host_id
            }
            fn kind(&self) -> HostKind {
                HostKind::Ssh
            }
            fn default_display_name(&self) -> &str {
                "Pause Test Host"
            }
            fn notify_ownership(&self) -> crate::config::NotifyOwnership {
                crate::config::NotifyOwnership::Hub
            }
            fn sync_with_claimed<'a>(
                &'a self,
                display_name: &'a str,
                _claimed: &'a HashSet<String>,
            ) -> BoxFuture<'a, Result<NodeSnapshot, String>> {
                self.sync_calls.fetch_add(1, Ordering::SeqCst);
                let disp = display_name.to_string();
                Box::pin(async move {
                    if self.healthy.load(Ordering::Acquire) {
                        self.failures.store(0, Ordering::SeqCst);
                        *self.next_retry.lock().unwrap() = None;
                        *self.last_error.lock().unwrap() = None;
                        Ok(NodeSnapshot {
                            host: HostRecord {
                                id: self.host_id.clone(),
                                display_name: disp,
                                kind: HostKind::Ssh,
                                status: HostStatus::Online,
                                active_endpoint: Some("ssh://mock".into()),
                                last_seen_ms: Some(id::now_ms()),
                                error: None,
                                session_count: 0,
                                rtt_ms: Some(12),
                                sync_ms: Some(15),
                                next_retry_ms: None,
                                retry_paused: self.is_retry_paused(),
                                has_ssh_target: true,
                                auto_suspend_idle_mins: None,
                                available_agents: Vec::new(),
                            },
                            sessions: Vec::new(),
                            live_pane_ids: HashSet::new(),
                            events: Vec::new(),
                            output_deltas: Vec::new(),
                            handoff_statuses: BTreeMap::new(),
                        })
                    } else {
                        self.failures.fetch_add(1, Ordering::SeqCst);
                        let err = "ssh: connect timed out".to_string();
                        *self.last_error.lock().unwrap() = Some(err.clone());
                        if !self.is_retry_paused() {
                            *self.next_retry.lock().unwrap() = Some(id::now_ms() + 15_000);
                        }
                        Err(err)
                    }
                })
            }
            fn spawn_push_watcher(
                &self,
                _tx: mpsc::UnboundedSender<HostPushSignal>,
            ) -> Option<tokio::task::JoinHandle<()>> {
                self.watcher_spawns.fetch_add(1, Ordering::SeqCst);
                Some(tokio::spawn(async {
                    std::future::pending::<()>().await;
                }))
            }
            fn list_tmux_sessions(&self) -> BoxFuture<'_, Result<Vec<String>, ApiError>> {
                Box::pin(async { Ok(Vec::new()) })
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
                self.set_retry_paused(false);
                Box::pin(async move {
                    let empty = HashSet::new();
                    match self
                        .sync_with_claimed(self.default_display_name(), &empty)
                        .await
                    {
                        Ok(snap) => Ok(HostProbeOutcome {
                            host_id: self.host_id.clone(),
                            status: snap.host.status,
                            rtt_ms: snap.host.rtt_ms,
                            next_retry_ms: snap.host.next_retry_ms,
                            retry_paused: self.is_retry_paused(),
                            error: None,
                            snapshot: Some(snap),
                        }),
                        Err(err) => Ok(HostProbeOutcome {
                            host_id: self.host_id.clone(),
                            status: self.circuit_status(),
                            rtt_ms: None,
                            next_retry_ms: self.next_retry_ms(),
                            retry_paused: self.is_retry_paused(),
                            error: Some(err),
                            snapshot: None,
                        }),
                    }
                })
            }
            fn rtt_ms(&self) -> Option<u64> {
                None
            }
            fn next_retry_ms(&self) -> Option<u64> {
                *self.next_retry.lock().unwrap()
            }
            fn circuit_status(&self) -> HostStatus {
                match self.failures.load(Ordering::Acquire) {
                    0 => HostStatus::Online,
                    1..=2 => HostStatus::Degraded,
                    _ => HostStatus::Offline,
                }
            }
            fn is_retry_paused(&self) -> bool {
                self.paused.load(Ordering::Acquire)
            }
            fn set_retry_paused(&self, paused: bool) {
                self.paused.store(paused, Ordering::Release);
                if paused {
                    *self.next_retry.lock().unwrap() = None;
                }
            }
            fn capture_pane<'a>(
                &'a self,
                _: &'a PaneId,
                _: &'a CaptureRequest,
            ) -> BoxFuture<'a, Result<PanePreview, ApiError>> {
                Box::pin(async { Err(ApiError::internal("unused")) })
            }
            fn fetch_transcript<'a>(
                &'a self,
                _: &'a SessionId,
                _: &'a TranscriptQuery,
            ) -> BoxFuture<'a, Result<TranscriptResponse, ApiError>> {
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
        }

        let root = std::env::temp_dir().join(format!("starfane-pause-retry-{}", id::new_id("T")));
        let provider = Arc::new(PausableMockProvider {
            host_id: HostId::new("ssh-pause"),
            paused: AtomicBool::new(false),
            healthy: AtomicBool::new(false),
            sync_calls: AtomicUsize::new(0),
            watcher_spawns: AtomicUsize::new(0),
            last_error: Mutex::new(None),
            failures: AtomicUsize::new(0),
            next_retry: Mutex::new(None),
        });
        let mut cfg = StarfaneConfig::default();
        cfg.paths.tmux = "/usr/bin/false".into();
        cfg.zellij.enabled = false;
        let base = Core::new(&DaemonConfig {
            state_dir: root.join("state"),
            socket: root.join("state/starfaned.sock"),
            config: cfg.clone(),
            web_dir: None,
            foreground: true,
        })
        .unwrap();
        let hid = provider.host_id().clone();
        let wake = Arc::new(Notify::new());
        let mut remote_nodes: HashMap<HostId, Arc<dyn NodeProvider>> = HashMap::new();
        remote_nodes.insert(hid.clone(), provider.clone());
        let mut remote_wake = HashMap::new();
        remote_wake.insert(hid.clone(), wake.clone());
        let mut state = State::default();
        state.hosts.insert(
            hid.clone(),
            HostRecord {
                id: hid.clone(),
                display_name: "Pause Test Host".into(),
                kind: HostKind::Ssh,
                status: HostStatus::Offline,
                active_endpoint: None,
                last_seen_ms: None,
                error: None,
                session_count: 0,
                rtt_ms: None,
                sync_ms: None,
                next_retry_ms: None,
                retry_paused: false,
                has_ssh_target: true,
                auto_suspend_idle_mins: None,
                available_agents: Vec::new(),
            },
        );
        let (events, _) = broadcast::channel(EVENT_CHANNEL);
        let (notice_tx, notice_rx) = mpsc::unbounded_channel();
        let (im_notice_tx, _) = broadcast::channel(128);
        let core = Core {
            inner: Arc::new(Inner {
                cfg: base.inner.cfg.clone(),
                config_path: base.inner.config_path.clone(),
                state_dir: base.inner.state_dir.clone(),
                web_dir: None,
                started_ms: base.inner.started_ms,
                web_token: base.inner.web_token.clone(),
                state: Mutex::new(state),
                events,
                replay: Mutex::new(VecDeque::with_capacity(SSE_REPLAY_CAPACITY)),
                seq: AtomicU64::new(0),
                sse_subscribers: Arc::new(AtomicUsize::new(0)),
                sse_wake: Arc::new(Notify::new()),
                notice_tx,
                notice_rx: Mutex::new(Some(notice_rx)),
                im_notice_tx,
                feishu: RwLock::new(None),
                feishu_diag: Arc::new(crate::feishu_diag::FeishuDiagnosticsTracker::new()),
                tmux: base.inner.tmux.clone(),
                mux: base.inner.mux.clone(),
                access_gate: base.inner.access_gate.clone(),
                notify_router: NotifyRouter::from_config(&cfg),
                shared_remote_mirror: Arc::clone(&base.inner.shared_remote_mirror),
                node_configs: RwLock::new(cfg.nodes.clone()),
                remote_nodes: RwLock::new(remote_nodes),
                remote_wake: RwLock::new(remote_wake),
                remote_cancel: RwLock::new(HashMap::new()),
                supervisors_started: AtomicBool::new(false),
                store: Store::new(root.join("state")),
                acks: Mutex::new(HashMap::new()),
                dirty: AtomicBool::new(false),
                snapshot_in_flight: AtomicBool::new(false),
                shutdown: Notify::new(),
                shutdown_tx: watch::channel(false).0,
                startup_restore_done: AtomicBool::new(false),
                last_attention: Mutex::new(Vec::new()),
                model_catalog: Mutex::new(None),
                model_catalog_lock: tokio::sync::Mutex::new(()),
                model_catalog_refreshing: AtomicBool::new(false),
                remote_model_catalogs: Mutex::new(HashMap::new()),
                slash_cache: Mutex::new(slash::SlashCache::default()),
                remote_slash_cache: Mutex::new(HashMap::new()),
                telemetry: Mutex::new(TelemetryCaches::default()),
                transcript_index: Arc::new(transcript::TranscriptIndexCache::default()),
                doc_registry: Arc::new(linked_docs::DocMatcherRegistry::default()),
                doc_resolvers: Vec::new(),
                doc_title_cache: Arc::new(linked_docs::DocTitleCache::default()),
                recovery: Mutex::new(recovery::RecoveryTracker::default()),
                idle_poke: Mutex::new(delivery::IdlePokeTracker::default()),
                discovery_cache: Mutex::new(discover::DiscoveryScanCache::default()),
                usage_ledger: Mutex::new(usage::UsageLedger::load(&base.inner.state_dir)),
                quota: Arc::new(quota::QuotaManager::new()),
                sync_client: crate::sync::MutagenClient::new(
                    base.inner.cfg.effective_sync_config(),
                ),
                migrations: Mutex::new(HashMap::new()),
                remote_auto_restored: Mutex::new(HashSet::new()),
                memory_sync: Mutex::new(memory::MemorySyncRuntime::new(&base.inner.cfg.memory, 0)),
                skills_cache: Mutex::new(skills::SkillsCache::default()),
                pairing: pairing::PairingService::new(),
                ports_cache: Mutex::new(ports::PortsCache::default()),
                capture_cache: Mutex::new(CaptureCache::default()),
                disk_guard: Mutex::new(disk_guard::DiskGuardState::default()),
                agent_upgrades: Mutex::new(agent_upgrade::AgentUpgradeState::default()),
                event_batch_tx: OnceLock::new(),
            }),
        };

        let mut sse = core.subscribe();
        let sup_core = core.clone();
        let sup_hid = hid.clone();
        let sup = tokio::spawn(async move {
            let (_cancel_tx, cancel_rx) = watch::channel(false);
            sup_core
                .run_remote_host_supervisor(sup_hid, wake, cancel_rx)
                .await;
        });

        let deadline = tokio::time::sleep(Duration::from_secs(2));
        tokio::pin!(deadline);
        loop {
            if provider.sync_calls.load(Ordering::Acquire) >= 1
                && provider.watcher_spawns.load(Ordering::Acquire) >= 1
            {
                break;
            }
            tokio::select! {
                _ = &mut deadline => panic!("timed out waiting for initial supervisor sync"),
                _ = tokio::time::sleep(Duration::from_millis(10)) => {}
            }
        }

        let paused_rec = core.pause_host_retry(hid.as_str()).await.unwrap();
        assert!(paused_rec.retry_paused);
        assert_eq!(paused_rec.next_retry_ms, None);

        let mut saw_paused_sse = false;
        let sse_deadline = tokio::time::sleep(Duration::from_secs(2));
        tokio::pin!(sse_deadline);
        while !saw_paused_sse {
            tokio::select! {
                _ = &mut sse_deadline => panic!("timed out waiting for paused SSE host event"),
                Ok(ev) = sse.recv() => {
                    if let DaemonEvent::Host { host, .. } = &ev.event {
                        if host.id == hid && host.retry_paused && host.next_retry_ms.is_none() {
                            saw_paused_sse = true;
                        }
                    }
                }
            }
        }
        assert!(saw_paused_sse);

        let calls_after_pause = provider.sync_calls.load(Ordering::Acquire);
        core.sync_remote_host(&hid).await;
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert_eq!(
            provider.sync_calls.load(Ordering::Acquire),
            calls_after_pause
        );

        provider.healthy.store(true, Ordering::Release);
        let outcome = core.probe_host(hid.as_str()).await.unwrap();
        assert!(!outcome.retry_paused);
        assert_eq!(outcome.status, HostStatus::Online);
        let hosts = core.hosts();
        let h = hosts.iter().find(|h| h.id == hid).unwrap();
        assert!(!h.retry_paused);
        assert_eq!(h.status, HostStatus::Online);

        core.request_shutdown();
        let _ = tokio::time::timeout(Duration::from_secs(1), sup).await;
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn ssh_all_suspended_session_windows_stay_visible_and_block_stale_sync() {
        let root = std::env::temp_dir().join(format!("starfane-ssh-susp-keep-{}", id::new_id("T")));
        std::fs::create_dir_all(&root).unwrap();
        let cfg = crate::DaemonConfig {
            socket: root.join("daemon.sock"),
            state_dir: root.join("state"),
            web_dir: None,
            config: StarfaneConfig::default(),
            foreground: true,
        };
        let core = Core::new(&cfg).unwrap();
        let hid = HostId::new("mac-xiling");
        let provider = MockPushProvider::new(hid.as_str(), HostKind::Ssh);
        let susp_ts = 10_000u64;

        // Simulate suspending ALL windows (%43 and %44) of remote tmux session `agent-session`.
        let mut s43 = provider.mk_session("tmux-%43", "%43", SessionState::Suspended);
        s43.suspended_at_ms = Some(susp_ts);
        s43.resume_id = Some("uuid-43".into());
        let mut s44 = provider.mk_session("tmux-%44", "%44", SessionState::Suspended);
        s44.suspended_at_ms = Some(susp_ts);
        s44.resume_id = Some("uuid-44".into());
        {
            let mut st = lock(&core.inner.state);
            st.sessions.insert(s43.session_id.clone(), s43.clone());
            st.sessions.insert(s44.session_id.clone(), s44.clone());
        }

        let mk_host = |last_seen_ms: u64, sync_ms: u64| HostRecord {
            id: hid.clone(),
            display_name: "mac-xiling".into(),
            kind: HostKind::Ssh,
            status: HostStatus::Online,
            active_endpoint: Some("ssh://mock".into()),
            last_seen_ms: Some(last_seen_ms),
            error: None,
            session_count: 0,
            rtt_ms: Some(5),
            sync_ms: Some(sync_ms),
            next_retry_ms: None,
            retry_paused: false,
            has_ssh_target: true,
            auto_suspend_idle_mins: None,
            available_agents: Vec::new(),
        };

        // 1. Stale pre-suspend in-flight sync (sync_started = 10_020 - 100 = 9_920 <= 10_000):
        //    even though it still saw Idle agents, it must NOT overwrite Suspended!
        let stale_snap = NodeSnapshot {
            host: mk_host(10_020, 100),
            sessions: vec![
                provider.mk_session("tmux-%43", "%43", SessionState::Idle),
                provider.mk_session("tmux-%44", "%44", SessionState::Idle),
            ],
            live_pane_ids: [
                starfane_tmux::qualify_host_pane(&hid, &PaneId::new("%43")),
                starfane_tmux::qualify_host_pane(&hid, &PaneId::new("%44")),
            ]
            .into_iter()
            .collect(),
            events: Vec::new(),
            output_deltas: Vec::new(),
            handoff_statuses: BTreeMap::new(),
        };
        core.apply_remote_snapshot(&hid, &provider, stale_snap, false, false)
            .await;
        {
            let st = lock(&core.inner.state);
            assert_eq!(st.sessions[&s43.session_id].state, SessionState::Suspended);
            assert_eq!(st.sessions[&s44.session_id].state, SessionState::Suspended);
        }

        // 2. Normal post-suspend sync with include_shell_panes=false (sessions empty, panes still live
        //    in live_pane_ids): BOTH suspended windows stay Suspended and session_count stays 2!
        let post_suspend_snap = NodeSnapshot {
            host: mk_host(12_000, 100),
            sessions: Vec::new(),
            live_pane_ids: [
                starfane_tmux::qualify_host_pane(&hid, &PaneId::new("%43")),
                starfane_tmux::qualify_host_pane(&hid, &PaneId::new("%44")),
            ]
            .into_iter()
            .collect(),
            events: Vec::new(),
            output_deltas: Vec::new(),
            handoff_statuses: BTreeMap::new(),
        };
        core.apply_remote_snapshot(&hid, &provider, post_suspend_snap, false, false)
            .await;
        {
            let st = lock(&core.inner.state);
            assert_eq!(st.sessions[&s43.session_id].state, SessionState::Suspended);
            assert_eq!(st.sessions[&s44.session_id].state, SessionState::Suspended);
            assert_eq!(st.hosts[&hid].session_count, 2);
        }

        // 3. Genuine post-suspend wakeup (sync_started = 15_000 - 100 = 14_900 > 10_000) wakes %43.
        let wake_snap = NodeSnapshot {
            host: mk_host(15_000, 100),
            sessions: vec![provider.mk_session("tmux-%43", "%43", SessionState::Idle)],
            live_pane_ids: [
                starfane_tmux::qualify_host_pane(&hid, &PaneId::new("%43")),
                starfane_tmux::qualify_host_pane(&hid, &PaneId::new("%44")),
            ]
            .into_iter()
            .collect(),
            events: Vec::new(),
            output_deltas: Vec::new(),
            handoff_statuses: BTreeMap::new(),
        };
        core.apply_remote_snapshot(&hid, &provider, wake_snap, false, false)
            .await;
        {
            let st = lock(&core.inner.state);
            assert_eq!(st.sessions[&s43.session_id].state, SessionState::Idle);
            assert_eq!(st.sessions[&s43.session_id].suspended_at_ms, None);
            assert_eq!(st.sessions[&s44.session_id].state, SessionState::Suspended);
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn core_feishu_diag_and_stage_input_files_for_session() {
        let root = std::env::temp_dir().join(format!("starfane-core-diag-{}", id::new_id("T")));
        std::fs::create_dir_all(&root).unwrap();
        let mut cfg = StarfaneConfig::default();
        cfg.paths.tmux = "/usr/bin/false".into();
        cfg.zellij.enabled = false;
        cfg.feishu.enabled = true;
        let enabled_core = Core::new(&DaemonConfig {
            state_dir: root.join("enabled-state"),
            socket: root.join("enabled-state/starfaned.sock"),
            config: cfg.clone(),
            web_dir: None,
            foreground: true,
        })
        .unwrap();
        assert!(enabled_core.feishu_diagnostics().snapshot().enabled);

        let provider = Arc::new(MockPushProvider::new("gpu-stage", HostKind::Ssh));
        let (core, hid, _wake) = build_core_with_mock_provider(&root, provider.clone());
        assert!(!core.feishu_diagnostics().snapshot().enabled);
        core.feishu_diagnostics().set_enabled(cfg.feishu.enabled);

        assert_eq!(core.inputs_dir(), core.state_dir().join("inputs"));

        core.feishu_diagnostics()
            .consumer_starting("im.message.receive_v1", Some(4242));
        core.feishu_diagnostics()
            .consumer_ready("im.message.receive_v1", Some(4242));
        core.feishu_diagnostics()
            .record_delivery("send_card", true, 35, Some("ok".into()), None);

        let status = core.notifiers_status_json();
        assert!(status.get("notifiers").is_some());
        assert!(status.get("details").is_some());
        assert!(status.get("global_mute_until_ms").is_some());
        assert!(status.get("channel_mutes").is_some());
        assert!(status.get("any_muted").is_some());
        let diag: crate::feishu_diag::FeishuDiagnosticsSnapshot =
            serde_json::from_value(status["feishu_diagnostics"].clone()).unwrap();
        assert!(diag.enabled);
        assert_eq!(diag.consumers.len(), 1);
        assert_eq!(diag.consumers[0].status, "connected");
        assert_eq!(diag.total_sent, 1);
        assert_eq!(diag.avg_latency_ms, Some(35));

        // Missing session -> NotFound.
        let missing_err = core
            .stage_input_files_for_session(&SessionId::new("missing"), &[])
            .await
            .unwrap_err();
        assert_eq!(missing_err.code, ErrorCode::NotFound);

        // Local session -> direct UTF-8 paths.
        let local_sid = SessionId::new("local-s1");
        let mut local_rec = provider.mk_session("local-s1", "%1", SessionState::Idle);
        local_rec.session_id = local_sid.clone();
        local_rec.host_id = None;
        local_rec.pane = Some(PaneId::new("%1"));

        // Remote session -> delegated to remote provider.
        let remote_rec = provider.mk_session("tmux-%2", "%2", SessionState::Idle);
        let remote_sid = remote_rec.session_id.clone();

        // Remote session with unknown host -> NotFound.
        let mut orphan_remote = provider.mk_session("tmux-%3", "%3", SessionState::Idle);
        orphan_remote.session_id = SessionId::new("dead-host:tmux-%3");
        orphan_remote.host_id = Some(HostId::new("dead-host"));
        let orphan_sid = orphan_remote.session_id.clone();

        {
            let mut st = lock(&core.inner.state);
            st.sessions.insert(local_sid.clone(), local_rec);
            st.sessions.insert(remote_sid.clone(), remote_rec);
            st.sessions.insert(orphan_sid.clone(), orphan_remote);
        }

        let img = core.inputs_dir().join("photo.png");
        let files = vec![("photo.png".to_string(), img.clone())];

        let local_staged = core
            .stage_input_files_for_session(&local_sid, &files)
            .await
            .unwrap();
        assert_eq!(local_staged.get(&img).unwrap(), img.to_str().unwrap());

        let remote_staged = core
            .stage_input_files_for_session(&remote_sid, &files)
            .await
            .unwrap();
        assert_eq!(
            remote_staged.get(&img).map(String::as_str),
            Some(format!("/remote/{}/photo.png", hid).as_str())
        );

        let orphan_err = core
            .stage_input_files_for_session(&orphan_sid, &files)
            .await
            .unwrap_err();
        assert_eq!(orphan_err.code, ErrorCode::NotFound);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn find_or_migrate_notifier_thread_preserves_root_across_rebooted_pane_id() {
        let root = std::env::temp_dir().join(format!("starfane-thread-mig-{}", id::new_id("T")));
        let mut cfg = StarfaneConfig::default();
        cfg.paths.tmux = "/usr/bin/false".into();
        cfg.zellij.enabled = false;
        let core = Core::new(&DaemonConfig {
            state_dir: root.join("state"),
            socket: root.join("state/starfaned.sock"),
            config: cfg,
            web_dir: None,
            foreground: true,
        })
        .unwrap();

        // 1. Pre-reboot local entry on `%12`, `work:0.0`, resume_id `res-uuid-1`.
        core.upsert_notifier_thread(state::NotifierThreadEntry {
            notifier_id: "feishu".into(),
            thread_key: "pane:local:%12".into(),
            chat_id: "oc_topic".into(),
            root_message_id: "om_root_local".into(),
            external_thread_id: None,
            active_session_id: SessionId::new("res-uuid-1"),
            pane_id: Some(PaneId::new("%12")),
            tmux_target: Some("work:0.0".into()),
            resume_id: Some("res-uuid-1".into()),
            anchor_sig: "sig-old".into(),
            created_ms: 100,
            updated_ms: 200,
        });
        // Same-target entry on ANOTHER host (`mac-xiling`) must NOT cross-migrate into `local`.
        core.upsert_notifier_thread(state::NotifierThreadEntry {
            notifier_id: "feishu".into(),
            thread_key: "pane:mac-xiling:%5".into(),
            chat_id: "oc_topic".into(),
            root_message_id: "om_root_mac".into(),
            external_thread_id: None,
            active_session_id: SessionId::new("mac-xiling:tmux-%5"),
            pane_id: Some(PaneId::new("mac-xiling:%5")),
            tmux_target: Some("work:0.0".into()),
            resume_id: Some("mac-uuid-9".into()),
            anchor_sig: "sig-mac".into(),
            created_ms: 100,
            updated_ms: 250,
        });
        core.inner.dirty.store(false, Ordering::Release);

        // Rebooted local session re-appears on `%99` (`pane:local:%99`) -> migrates by resume_id and preserves `om_root_local`!
        let migrated = core
            .find_or_migrate_notifier_thread(
                "feishu",
                "pane:local:%99",
                "local",
                Some("work:0.0"),
                &SessionId::new("tmux-%99"),
                Some("res-uuid-1"),
            )
            .expect("migrated local thread");
        assert_eq!(migrated.root_message_id, "om_root_local");
        assert_eq!(migrated.thread_key, "pane:local:%99");
        assert_eq!(migrated.pane_id, Some(PaneId::new("%99")));
        assert_eq!(migrated.tmux_target.as_deref(), Some("work:0.0"));
        assert_eq!(migrated.resume_id.as_deref(), Some("res-uuid-1"));
        assert_eq!(migrated.active_session_id, SessionId::new("tmux-%99"));
        assert!(core.inner.dirty.load(Ordering::Acquire));
        assert!(core.notifier_thread("feishu", "pane:local:%12").is_none());
        assert_eq!(
            core.notifier_thread("feishu", "pane:local:%99")
                .map(|e| e.root_message_id),
            Some("om_root_local".into())
        );

        // 2. Fallback by normalized `tmux_target` on remote host when `resume_id` is absent after reboot.
        let mac_migrated = core
            .find_or_migrate_notifier_thread(
                "feishu",
                "pane:mac-xiling:%41",
                "mac-xiling",
                Some("mac-xiling:work:0.0"),
                &SessionId::new("mac-xiling:tmux-%41"),
                None,
            )
            .expect("migrated remote thread by tmux_target");
        assert_eq!(mac_migrated.root_message_id, "om_root_mac");
        assert_eq!(mac_migrated.pane_id, Some(PaneId::new("mac-xiling:%41")));
        assert_eq!(mac_migrated.tmux_target.as_deref(), Some("work:0.0"));
        assert!(core
            .notifier_thread("feishu", "pane:mac-xiling:%5")
            .is_none());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn web_token_persists_across_restarts_and_host_catalogs_validate_hosts() {
        let root = std::env::temp_dir().join(format!("starfane-webtok-{}", id::new_id("T")));
        let mut s_cfg = StarfaneConfig::default();
        s_cfg.paths.tmux = "/usr/bin/false".into();
        s_cfg.zellij.enabled = false;
        let state_dir = root.join("state");
        let daemon_cfg = DaemonConfig {
            state_dir: state_dir.clone(),
            socket: state_dir.join("starfaned.sock"),
            config: s_cfg,
            web_dir: None,
            foreground: true,
        };

        let c1 = Core::new(&daemon_cfg).unwrap();
        let tok1 = c1.web_token().to_string();
        assert!(tok1.starts_with('w') && tok1.len() >= 16, "tok={tok1}");
        let disk_tok = std::fs::read_to_string(state_dir.join("web.token")).unwrap();
        assert_eq!(disk_tok.trim(), tok1);

        // Restarting Core with the same state_dir reuses the persisted web.token instead of invalidating sessions.
        drop(c1);
        let c2 = Core::new(&daemon_cfg).unwrap();
        assert_eq!(c2.web_token(), tok1);

        // Host-aware model & slash catalogs accept "local"/None and reject unknown hosts.
        let local_models = c2.model_catalog_for_host(Some("local")).await.unwrap();
        assert!(!local_models.codex.models.is_empty());
        let local_slash = c2
            .slash_commands_for_host(Some(AgentKind::Codex), None)
            .await
            .unwrap();
        assert!(!local_slash.commands.is_empty());
        let err_m = c2
            .model_catalog_for_host(Some("no-such-host"))
            .await
            .unwrap_err();
        assert_eq!(err_m.code, ErrorCode::NotFound);
        let err_s = c2
            .slash_commands_for_host(Some(AgentKind::Claude), Some("no-such-host"))
            .await
            .unwrap_err();
        assert_eq!(err_s.code, ErrorCode::NotFound);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn list_hosts_aggregates_projects_policies_syncs_without_leaking_tokens() {
        let root = std::env::temp_dir().join(format!("starfane-listhosts-{}", id::new_id("T")));
        let mut s_cfg = StarfaneConfig::default();
        s_cfg.paths.tmux = "/usr/bin/false".into();
        s_cfg.zellij.enabled = false;
        s_cfg.agents.codex.default_host = Some("peer-y".into());
        s_cfg.agents.codex.allowed_hosts = vec!["peer-y".into(), "local".into()];
        s_cfg.nodes.push(crate::config::NodeConfig {
            id: "peer-y".into(),
            display_name: Some("Peer Y".into()),
            kind: crate::config::NodeKindConfig::Peer,
            endpoints: vec!["http://127.0.0.1:7879".into()],
            token: "super-secret-peer-token-123".into(),
            ..Default::default()
        });
        let core = Core::new(&DaemonConfig {
            state_dir: root.join("state"),
            socket: root.join("state/starfaned.sock"),
            config: s_cfg,
            web_dir: None,
            foreground: true,
        })
        .unwrap();
        {
            let mut st = lock(&core.inner.state);
            let s1: SessionRecord = serde_json::from_value(serde_json::json!({
                "session_id": "peer-y:s1",
                "host_id": "peer-y",
                "agent": "codex",
                "state": "idle",
                "cwd": "/srv/work/repo/sub",
                "git_root": "/srv/work/repo",
            }))
            .unwrap();
            st.sessions.insert(s1.session_id.clone(), s1);
            st.syncs.insert(
                "sync-repo".into(),
                crate::sync::ManagedSyncRecord {
                    id: "sync-repo".into(),
                    session_id: SessionId::new("peer-y:s1"),
                    host_id: HostId::new("peer-y"),
                    ssh_target: "user@peer-y".into(),
                    local_path: "/Users/alice/Work/repo".into(),
                    remote_path: "/srv/work/repo".into(),
                    created_ms: 1000,
                    paused_by_suspend: false,
                    workspace_host: None,
                    workspace_group: None,
                },
            );
        }

        let resp = core.list_hosts(true, true);
        let json_str = serde_json::to_string(&resp).unwrap();
        assert!(!json_str.contains("super-secret-peer-token-123"));

        let peer = resp
            .hosts
            .iter()
            .find(|h| h.host.id.as_str() == "peer-y")
            .expect("peer-y host present");
        assert_eq!(
            peer.known_projects,
            vec![
                "/srv/work/repo".to_string(),
                "/srv/work/repo/sub".to_string()
            ]
        );
        assert_eq!(
            resp.agent_policies["codex"].default_host.as_deref(),
            Some("peer-y")
        );
        assert_eq!(resp.syncs.len(), 1);
        assert_eq!(resp.syncs[0].local_path, "/Users/alice/Work/repo");
        assert_eq!(resp.syncs[0].remote_path, "/srv/work/repo");

        let bare = core.list_hosts(false, false);
        assert!(bare.agent_policies.is_empty());
        assert!(bare.syncs.is_empty());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn prepare_workspace_sync_validates_inputs_and_finalize_persists_workspace_grouping() {
        let root = std::env::temp_dir().join(format!("starfane-wssync-{}", id::new_id("T")));
        let existing_dir = root.join("local-repo");
        std::fs::create_dir_all(&existing_dir).unwrap();
        let file_not_dir = root.join("not-a-dir.txt");
        std::fs::write(&file_not_dir, "hi").unwrap();

        let mut s_cfg = StarfaneConfig::default();
        s_cfg.paths.tmux = "/usr/bin/false".into();
        s_cfg.zellij.enabled = false;
        s_cfg.sync.mutagen_bin = root.join("missing-mutagen").to_string_lossy().into_owned();
        s_cfg.nodes.push(crate::config::NodeConfig {
            id: "peer-with-ssh".into(),
            kind: crate::config::NodeKindConfig::Peer,
            ssh_target: "user@peer-with-ssh".into(),
            endpoints: vec!["http://127.0.0.1:7879".into()],
            ..Default::default()
        });
        s_cfg.nodes.push(crate::config::NodeConfig {
            id: "peer-no-ssh".into(),
            kind: crate::config::NodeKindConfig::Peer,
            endpoints: vec!["http://127.0.0.1:7880".into()],
            ..Default::default()
        });
        let core = Core::new(&DaemonConfig {
            state_dir: root.join("state"),
            socket: root.join("state/starfaned.sock"),
            config: s_cfg,
            web_dir: None,
            foreground: true,
        })
        .unwrap();

        // Local host cannot be target of remote sync.
        let err = core
            .prepare_workspace_sync_before_spawn(
                Some(&HostId::new(LOCAL_HOST_ID)),
                existing_dir.to_str().unwrap(),
                None,
                None,
                None,
            )
            .await
            .err()
            .expect("local host should fail");
        assert_eq!(err.code, ErrorCode::BadRequest);

        // Non-dir local path fails before touching remote host or mutagen.
        let err = core
            .prepare_workspace_sync_before_spawn(
                Some(&HostId::new("peer-with-ssh")),
                file_not_dir.to_str().unwrap(),
                None,
                None,
                None,
            )
            .await
            .err()
            .expect("regular file local path should fail");
        assert_eq!(err.code, ErrorCode::BadRequest);

        // Missing ssh_target fails clearly.
        let err = core
            .prepare_workspace_sync_before_spawn(
                Some(&HostId::new("peer-no-ssh")),
                existing_dir.to_str().unwrap(),
                None,
                None,
                None,
            )
            .await
            .err()
            .expect("missing ssh_target should fail");
        assert_eq!(err.code, ErrorCode::BadRequest);
        assert!(err.message.contains("ssh_target"));

        // Missing mutagen binary fails clearly before spawning pane.
        let err = core
            .prepare_workspace_sync_before_spawn(
                Some(&HostId::new("peer-with-ssh")),
                existing_dir.to_str().unwrap(),
                None,
                None,
                None,
            )
            .await
            .err()
            .expect("missing mutagen should fail");
        assert_eq!(err.code, ErrorCode::BadRequest);
        assert!(err.message.contains("Mutagen"));

        // Finalize updates session_id and preserves workspace_host + workspace_group.
        let rec = crate::sync::ManagedSyncRecord {
            id: "sf-peer-pre-1-12345678".into(),
            session_id: SessionId::new("peer-with-ssh:pre-1"),
            host_id: HostId::new("peer-with-ssh"),
            ssh_target: "user@peer-with-ssh".into(),
            local_path: existing_dir.to_string_lossy().into_owned(),
            remote_path: "/home/user/.starfane/synced/local-repo-deadbeef".into(),
            created_ms: 100,
            paused_by_suspend: false,
            workspace_host: Some("local".into()),
            workspace_group: Some("learning".into()),
        };
        let snap = core
            .finalize_prepared_workspace_sync(rec, &SessionId::new("peer-with-ssh:tmux-%9"))
            .await;
        assert_eq!(
            snap.session_id.as_ref().map(|s| s.as_str()),
            Some("peer-with-ssh:tmux-%9")
        );
        assert_eq!(snap.workspace_host.as_deref(), Some("local"));
        assert_eq!(snap.workspace_group.as_deref(), Some("learning"));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn find_session_reply_target_skips_subagents_and_federated_subagent_suppresses_errors() {
        let dir = std::env::temp_dir().join(format!("starfane-core-sub-{}", id::new_id("T")));
        let mut cfg = StarfaneConfig::default();
        cfg.feishu.enabled = true;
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

        let mk_rec = |sid: &str,
                      pane: Option<&str>,
                      is_sub: bool,
                      target: Option<&str>,
                      label: Option<&str>| SessionRecord {
            session_id: SessionId::new(sid),
            agent: AgentKind::Claude,
            custom_agent: None,
            pane: pane.map(PaneId::new),
            pane_resolution: PaneResolution::Env,
            cwd: Some("/tmp/repo".into()),
            git_root: Some("/tmp/repo".into()),
            model: Some("opus".into()),
            effort: Some("high".into()),
            state: SessionState::Idle,
            state_since_ms: 1_000,
            last_event_id: None,
            last_event_ms: if is_sub { 5_000 } else { 2_000 },
            last_message: None,
            last_error: None,
            parent_session_id: is_sub.then(|| SessionId::new("root-12")),
            is_subagent: is_sub,
            subagent_count: 0,
            active_subagents: 0,
            stage: None,
            unread_inbox: 0,
            confidence: Confidence::Exact,
            tmux_target: target.map(str::to_string),
            tmux_label: label.map(str::to_string),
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

        {
            let mut st = lock(&core.inner.state);
            st.sessions.insert(
                SessionId::new("sub-idle-12"),
                mk_rec("sub-idle-12", Some("%12"), true, None, None),
            );
            st.sessions.insert(
                SessionId::new("root-12"),
                mk_rec(
                    "root-12",
                    Some("%12"),
                    false,
                    Some("sf-im-qa:0.0"),
                    Some("sf-im-qa-claude"),
                ),
            );
            let mut fed_parent = mk_rec(
                "ssh-1:fed-root",
                Some("ssh-1:%5"),
                false,
                Some("work:0.0"),
                Some("work-claude"),
            );
            fed_parent.host_id = Some(HostId::new("ssh-1"));
            fed_parent.state = SessionState::Working;
            st.sessions
                .insert(fed_parent.session_id.clone(), fed_parent);
        }

        // `/bind %12` must always select root-12 (never subagent) and extract `sf-im-qa` from `tmux_target`.
        let (target, tmux_sess) = core
            .find_session_reply_target("%12")
            .expect("root session found");
        assert_eq!(target.session_id.as_str(), "root-12");
        assert_eq!(tmux_sess.as_deref(), Some("sf-im-qa"));

        // Direct ID lookup of a subagent must NOT be bindable via `find_session_reply_target`.
        assert!(core.find_session_reply_target("sub-idle-12").is_none());

        // Federated remote snapshot event with `subagent_id` + Error must NOT poison parent into Error or notify.
        let hid = HostId::new("ssh-1");
        let provider = MockPushProvider::new(hid.as_str(), HostKind::Ssh);
        let fed_err = NormalizedEvent {
            v: PROTO_VERSION,
            id: EventId::new("E-fed-sub-err"),
            ts_ms: id::now_ms(),
            agent: AgentKind::Claude,
            custom_agent: None,
            kind: EventKind::Error,
            confidence: Confidence::Exact,
            session_id: SessionId::new("ssh-1:fed-root"),
            subagent_id: Some("worker-9".into()),
            pane: Some(PaneId::new("ssh-1:%5")),
            cwd: Some("/tmp/repo".into()),
            model: Some("haiku".into()),
            native_event: "StopFailure".into(),
            transcript_path: None,
            bind_token: None,
            detail: EventDetail {
                error: Some("429 Too Many Requests".into()),
                ..EventDetail::default()
            },
        };
        let fed_snap = NodeSnapshot {
            host: HostRecord {
                id: hid.clone(),
                display_name: "ssh-1".into(),
                kind: HostKind::Ssh,
                status: HostStatus::Online,
                active_endpoint: Some("ssh://mock".into()),
                last_seen_ms: Some(id::now_ms()),
                error: None,
                session_count: 1,
                rtt_ms: Some(5),
                sync_ms: Some(10),
                next_retry_ms: None,
                retry_paused: false,
                has_ssh_target: true,
                auto_suspend_idle_mins: None,
                available_agents: Vec::new(),
            },
            sessions: vec![
                lock(&core.inner.state).sessions[&SessionId::new("ssh-1:fed-root")].clone(),
            ],
            live_pane_ids: [PaneId::new("ssh-1:%5")].into_iter().collect(),
            events: vec![fed_err],
            output_deltas: Vec::new(),
            handoff_statuses: BTreeMap::new(),
        };
        core.apply_remote_snapshot(&hid, &provider, fed_snap, false, false)
            .await;

        assert_eq!(
            lock(&core.inner.state).sessions[&SessionId::new("ssh-1:fed-root")].state,
            SessionState::Working
        );
        assert!(
            rx.try_recv().is_err(),
            "federated subagent error must not emit Hub notification"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn send_session_key_escape_allows_working_and_schedules_followup_refresh() {
        let dir = std::env::temp_dir().join(format!("starfane-core-esc-{}", id::new_id("T")));
        let provider = Arc::new(MockPushProvider::new("esc-host", HostKind::Ssh));
        let (core, _hid, wake) = build_core_with_mock_provider(&dir, provider.clone());

        let working_rec = provider.mk_session("tmux-%1", "%1", SessionState::Working);
        let sid = working_rec.session_id.clone();
        lock(&core.inner.state)
            .sessions
            .insert(sid.clone(), working_rec);

        let res = core
            .send_session_key(&sid, "Escape")
            .await
            .expect("Escape must succeed while session is working");
        assert_eq!(res["sent"], serde_json::json!(true));
        assert_eq!(res["key"], serde_json::json!("Escape"));
        assert_eq!(
            provider.sent_keys.lock().unwrap().as_slice(),
            &[(
                SessionId::new("tmux-%1"),
                PaneId::new("%1"),
                vec!["Escape".to_string()],
            )]
        );

        // Initial 120ms + follow-up 650ms pass should run while session remains Working.
        tokio::select! {
            _ = wake.notified() => {}
            _ = tokio::time::sleep(Duration::from_secs(2)) => panic!("timed out waiting for initial post-Escape refresh"),
        }
        tokio::time::sleep(Duration::from_millis(800)).await;
        let dirty_calls = provider.dirty_syncs.lock().unwrap().len();
        assert!(
            dirty_calls >= 2,
            "expected follow-up dirty syncs for Escape interrupt while Working, got {dirty_calls}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn tier2_ssh_handoff_queues_on_busy_suspended_or_watched_and_flushes_on_idle_sweep() {
        use std::sync::atomic::AtomicBool;

        struct Tier2MockProvider {
            host_id: HostId,
            watching: AtomicBool,
            dispatches: Mutex<Vec<(Option<SessionId>, PaneId, String)>>,
        }

        impl NodeProvider for Tier2MockProvider {
            fn host_id(&self) -> &HostId {
                &self.host_id
            }
            fn kind(&self) -> HostKind {
                HostKind::Ssh
            }
            fn default_display_name(&self) -> &str {
                "SSH Mock"
            }
            fn notify_ownership(&self) -> NotifyOwnership {
                NotifyOwnership::Hub
            }
            fn sync_with_claimed<'a>(
                &'a self,
                _display_name: &'a str,
                _claimed_external_ids: &'a HashSet<String>,
            ) -> BoxFuture<'a, Result<NodeSnapshot, String>> {
                Box::pin(async { Err("unused".into()) })
            }
            fn list_tmux_sessions(&self) -> BoxFuture<'_, Result<Vec<String>, ApiError>> {
                Box::pin(async { Ok(Vec::new()) })
            }
            fn spawn_session<'a>(
                &'a self,
                _display_name: &'a str,
                _req: &'a RemoteSpawnReq,
            ) -> BoxFuture<'a, Result<RemoteSpawnOutcome, ApiError>> {
                Box::pin(async { Err(ApiError::internal("unused")) })
            }
            fn stage_input_files<'a>(
                &'a self,
                _files: &'a [(String, PathBuf)],
            ) -> BoxFuture<'a, Result<HashMap<PathBuf, String>, ApiError>> {
                Box::pin(async { Ok(HashMap::new()) })
            }
            fn probe_now(&self) -> BoxFuture<'_, Result<HostProbeOutcome, ApiError>> {
                Box::pin(async { Err(ApiError::internal("unused")) })
            }
            fn rtt_ms(&self) -> Option<u64> {
                Some(12)
            }
            fn next_retry_ms(&self) -> Option<u64> {
                None
            }
            fn circuit_status(&self) -> HostStatus {
                HostStatus::Online
            }
            fn capture_pane<'a>(
                &'a self,
                _local_pane: &'a PaneId,
                _req: &'a CaptureRequest,
            ) -> BoxFuture<'a, Result<PanePreview, ApiError>> {
                Box::pin(async { Err(ApiError::internal("unused")) })
            }
            fn fetch_transcript<'a>(
                &'a self,
                _remote_session: &'a SessionId,
                _query: &'a TranscriptQuery,
            ) -> BoxFuture<'a, Result<TranscriptResponse, ApiError>> {
                Box::pin(async { Err(ApiError::internal("unused")) })
            }
            fn dispatch_interactive<'a>(
                &'a self,
                remote_session: Option<&'a SessionId>,
                local_pane: &'a PaneId,
                text: &'a str,
                _settle_ms: u64,
            ) -> BoxFuture<'a, Result<DeliveryReport, ApiError>> {
                self.dispatches.lock().unwrap().push((
                    remote_session.cloned(),
                    local_pane.clone(),
                    text.to_string(),
                ));
                Box::pin(async move {
                    Ok(DeliveryReport {
                        level: DeliveryLevel::L2Inject,
                        status: DeliveryStatus::Delivered,
                        gate: None,
                        pane: Some(local_pane.clone()),
                        ack: Some("mock_ssh".into()),
                    })
                })
            }
            fn focus_pane<'a>(
                &'a self,
                _remote_session: &'a SessionId,
                _local_pane: &'a PaneId,
            ) -> BoxFuture<'a, Result<serde_json::Value, ApiError>> {
                Box::pin(async { Err(ApiError::internal("unused")) })
            }
            fn close_pane<'a>(
                &'a self,
                _remote_session: &'a SessionId,
                _local_pane: &'a PaneId,
            ) -> BoxFuture<'a, Result<serde_json::Value, ApiError>> {
                Box::pin(async { Err(ApiError::internal("unused")) })
            }
            fn is_pane_user_watching<'a>(
                &'a self,
                _local_pane: &'a PaneId,
                _inactive_secs: u64,
            ) -> BoxFuture<'a, bool> {
                let w = self.watching.load(Ordering::Acquire);
                Box::pin(async move { w })
            }
        }

        let dir = std::env::temp_dir().join(format!("starfane-tier2-queue-{}", id::new_id("T")));
        let hid = HostId::new("ssh-t2");
        let provider = Arc::new(Tier2MockProvider {
            host_id: hid.clone(),
            watching: AtomicBool::new(true),
            dispatches: Mutex::new(Vec::new()),
        });
        let mut cfg = StarfaneConfig::default();
        cfg.paths.tmux = "/usr/bin/false".into();
        cfg.zellij.enabled = false;
        let core = super::build_core_with_mock_provider(&dir, cfg, provider.clone());

        let from_rec = SessionRecord {
            session_id: SessionId::new("local-from"),
            agent: AgentKind::Claude,
            custom_agent: None,
            pane: Some(PaneId::new("%1")),
            pane_resolution: PaneResolution::Env,
            cwd: Some("/tmp".into()),
            git_root: None,
            model: None,
            effort: None,
            state: SessionState::Idle,
            state_since_ms: id::now_ms(),
            last_event_id: None,
            last_event_ms: id::now_ms(),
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
        let to_sid = SessionId::new("ssh-t2:tmux-%9");
        let to_rec = SessionRecord {
            session_id: to_sid.clone(),
            agent: AgentKind::Claude,
            custom_agent: None,
            pane: Some(PaneId::new("ssh-t2:%9")),
            pane_resolution: PaneResolution::Env,
            cwd: Some("/srv/repo".into()),
            git_root: None,
            model: None,
            effort: None,
            state: SessionState::Working,
            state_since_ms: id::now_ms() - 10_000,
            last_event_id: None,
            last_event_ms: id::now_ms() - 10_000,
            last_message: None,
            last_error: None,
            parent_session_id: None,
            is_subagent: false,
            subagent_count: 0,
            active_subagents: 0,
            stage: None,
            unread_inbox: 0,
            confidence: Confidence::Exact,
            tmux_target: Some("starfane-sessions:0.0".into()),
            tmux_label: None,
            discovered_only: false,
            transcript_path: None,
            metrics: None,
            host_id: Some(hid.clone()),
            host_display_name: Some("SSH Mock".into()),
            mux_kind: None,
            resume_id: None,
            suspended_at_ms: None,
            recovery: None,
            service_tier: None,
            agy_orchestrator: None,
            rollover_from: None,
            rollover_to: None,
        };
        {
            let mut st = lock(&core.inner.state);
            st.sessions
                .insert(from_rec.session_id.clone(), from_rec.clone());
            st.sessions.insert(to_sid.clone(), to_rec);
        }

        // 1. Target is Working -> MUST queue in Hub inbox and NOT force-inject into busy remote PTY!
        let res_busy = core
            .create_handoff(HandoffDraft {
                from_session: from_rec.session_id.clone(),
                to: HandoffTarget {
                    session_id: Some(to_sid.clone()),
                    ..Default::default()
                },
                intent: HandoffIntent::Review,
                mode: AccessMode::ReadOnly,
                summary: "Please review".into(),
                body_md: "Detailed review context".into(),
                self_test: None,
                todo: Vec::new(),
                refs: Vec::new(),
                include_diff: Some(false),
                allow_cross_project: None,
                allow_human_session: None,
            })
            .await
            .unwrap();
        let hid_busy = HandoffId::new(res_busy["handoff_id"].as_str().unwrap());
        assert_eq!(res_busy["delivery"]["status"], serde_json::json!("queued"));
        assert!(provider.dispatches.lock().unwrap().is_empty());
        assert_eq!(lock(&core.inner.state).sessions[&to_sid].unread_inbox, 1);

        // 2. Target becomes Idle, but user is still watching -> sweep keeps Queued & records backoff.
        {
            let mut st = lock(&core.inner.state);
            st.sessions.get_mut(&to_sid).unwrap().state = SessionState::Idle;
            if let Some(entries) = st.inbox.get_mut(&to_sid) {
                entries[0].item.created_ms = id::now_ms() - 10_000;
            }
        }
        core.sweep_pending_idle_inbox().await;
        assert!(provider.dispatches.lock().unwrap().is_empty());
        let state_since = lock(&core.inner.state).sessions[&to_sid].state_since_ms;
        assert!(!lock(&core.inner.idle_poke).is_due(&to_sid, state_since, 1, id::now_ms()));

        // 3. User stops watching and new handoff resets backoff -> sweep delivers Tier 2 inline and marks Delivered!
        provider.watching.store(false, Ordering::Release);
        {
            let res_watch = core
                .create_handoff(HandoffDraft {
                    from_session: from_rec.session_id.clone(),
                    to: HandoffTarget {
                        session_id: Some(to_sid.clone()),
                        ..Default::default()
                    },
                    intent: HandoffIntent::Ask,
                    mode: AccessMode::ReadOnly,
                    summary: "Follow-up".into(),
                    body_md: "Check this too".into(),
                    self_test: None,
                    todo: Vec::new(),
                    refs: Vec::new(),
                    include_diff: Some(false),
                    allow_cross_project: None,
                    allow_human_session: None,
                })
                .await
                .unwrap();
            assert_eq!(
                res_watch["delivery"]["status"],
                serde_json::json!("delivered")
            );
        }
        assert_eq!(provider.dispatches.lock().unwrap().len(), 1);
        assert_eq!(
            lock(&core.inner.state).handoffs[&hid_busy].status,
            HandoffStatus::Pending
        );
        // Backdate created_ms of first queued entry past IDLE_POKE_MIN_AGE_MS and let sweep flush it.
        {
            let mut st = lock(&core.inner.state);
            if let Some(entries) = st.inbox.get_mut(&to_sid) {
                for e in entries.iter_mut() {
                    e.item.created_ms = id::now_ms() - 10_000;
                }
            }
        }
        core.sweep_pending_idle_inbox().await;
        assert_eq!(provider.dispatches.lock().unwrap().len(), 2);
        assert_eq!(
            lock(&core.inner.state).handoffs[&hid_busy].status,
            HandoffStatus::Delivered
        );
        assert_eq!(lock(&core.inner.state).sessions[&to_sid].unread_inbox, 0);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn enqueue_event_and_flush_pending_events_persist_losslessly() {
        let dir = std::env::temp_dir().join(format!("starfane-enqueue-batch-{}", id::new_id("T")));
        let core = Core::new(&DaemonConfig {
            state_dir: dir.join("state"),
            socket: dir.join("state/starfaned.sock"),
            config: StarfaneConfig::default(),
            web_dir: None,
            foreground: true,
        })
        .unwrap();
        for i in 0..5u64 {
            core.enqueue_event(NormalizedEvent {
                v: 1,
                id: starfane_proto::EventId::new(format!("ev-batch-{i}")),
                ts_ms: 1_700_000_000_000 + i,
                agent: AgentKind::Codex,
                custom_agent: None,
                kind: EventKind::TurnComplete,
                confidence: starfane_proto::Confidence::Exact,
                session_id: SessionId::new("batch-s1"),
                subagent_id: None,
                pane: None,
                cwd: Some(dir.to_string_lossy().into_owned()),
                model: None,
                native_event: "Stop".into(),
                transcript_path: None,
                bind_token: None,
                detail: EventDetail::default(),
            });
        }
        core.flush_pending_events().await;
        let db = core.inner.store.db().unwrap();
        let count = db.count_events_for_session("batch-s1").unwrap();
        assert_eq!(count, 5);
        core.request_shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn capture_pane_cache_singleflight_and_invalidation() {
        let dir = std::env::temp_dir().join(format!("starfane-cap-cache-{}", id::new_id("T")));
        let provider = Arc::new(MockPushProvider::new("cap-host", HostKind::Ssh));
        provider.capture_ok.store(true, Ordering::Release);
        provider.capture_delay_ms.store(35, Ordering::Release);
        let mut cfg = StarfaneConfig::default();
        cfg.paths.tmux = "/usr/bin/false".into();
        cfg.zellij.enabled = false;
        let core = super::build_core_with_mock_provider(&dir, cfg, provider.clone());

        let qpane = PaneId::new("cap-host:%1");
        let req = CaptureRequest::tail(80);

        // Concurrent identical requests coalesce via Singleflight into 1 provider call.
        let (r1, r2) = tokio::join!(
            core.capture_pane(&qpane, req.clone()),
            core.capture_pane(&qpane, req.clone())
        );
        let p1 = r1.unwrap();
        let p2 = r2.unwrap();
        assert_eq!(p1.text, "capture-1");
        assert_eq!(p2.text, "capture-1");
        assert_eq!(provider.capture_calls.load(Ordering::SeqCst), 1);

        // Immediate follow-up within 40ms TTL hits cache (still 1 provider call).
        let p3 = core.capture_pane(&qpane, req.clone()).await.unwrap();
        assert_eq!(p3.text, "capture-1");
        assert_eq!(provider.capture_calls.load(Ordering::SeqCst), 1);

        // Invalidation clears cache and forces a fresh capture.
        core.invalidate_pane_capture(&qpane);
        let p4 = core.capture_pane(&qpane, req).await.unwrap();
        assert_eq!(p4.text, "capture-2");
        assert_eq!(provider.capture_calls.load(Ordering::SeqCst), 2);

        core.request_shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn translates_standalone_escape_to_ctrl_c_only_for_working_dsh_sessions() {
        let esc = vec!["Escape".to_string()];
        assert_eq!(
            super::translate_interactive_keys_for_session(
                AgentKind::Dsh,
                SessionState::Working,
                &esc,
                false
            ),
            vec!["C-c".to_string()]
        );
        // Permission dialog cancel (`NeedsPermission`) and `Idle` must preserve raw `Escape`.
        assert_eq!(
            super::translate_interactive_keys_for_session(
                AgentKind::Dsh,
                SessionState::NeedsPermission,
                &esc,
                false
            ),
            esc
        );
        assert_eq!(
            super::translate_interactive_keys_for_session(
                AgentKind::Dsh,
                SessionState::Idle,
                &esc,
                false
            ),
            esc
        );
        // Non-DSH agents preserve `Escape` during `Working`.
        assert_eq!(
            super::translate_interactive_keys_for_session(
                AgentKind::Codex,
                SessionState::Working,
                &esc,
                false
            ),
            esc
        );
    }

    #[tokio::test]
    async fn create_handoff_blocks_cross_project_session_hijack_unless_explicit_or_reply() {
        let dir = std::env::temp_dir().join(format!("sf-xproj-guard-{}", id::new_id("T")));
        std::fs::create_dir_all(&dir).unwrap();
        let mut cfg = StarfaneConfig::default();
        cfg.paths.tmux = "/usr/bin/false".into();
        cfg.zellij.enabled = false;
        let core = Core::new(&DaemonConfig {
            state_dir: dir.join("state"),
            socket: dir.join("state/starfaned.sock"),
            config: cfg,
            web_dir: None,
            foreground: true,
        })
        .unwrap();

        let mk_sess = |sid: &str, pane: &str, target: &str, ws: &str| SessionRecord {
            session_id: SessionId::new(sid),
            agent: AgentKind::Agy,
            custom_agent: None,
            pane: Some(PaneId::new(pane)),
            pane_resolution: PaneResolution::Env,
            cwd: Some(ws.into()),
            git_root: Some(ws.into()),
            model: Some("gemini-4-carbon-high".into()),
            effort: Some("high".into()),
            state: SessionState::Idle,
            state_since_ms: id::now_ms() - 5_000,
            last_event_id: None,
            last_event_ms: id::now_ms() - 5_000,
            last_message: None,
            last_error: None,
            parent_session_id: None,
            is_subagent: false,
            subagent_count: 0,
            active_subagents: 0,
            stage: None,
            unread_inbox: 0,
            confidence: Confidence::Exact,
            tmux_target: Some(target.into()),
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

        let s_modelscope = mk_sess(
            "tmux-%76",
            "%76",
            "opensource:1.0",
            "/Users/xiling/Work/modelscope",
        );
        let s_same_repo_human = mk_sess(
            "tmux-%77",
            "%77",
            "opensource:2.0",
            "/Users/xiling/Work/modelscope",
        );
        let s_cpa = mk_sess(
            "tmux-%26",
            "%26",
            "codex:2.0",
            "/Users/xiling/Work/chatgpt-register",
        );
        let s_starfane_rev = mk_sess(
            "tmux-%78",
            "%78",
            "starfane-sessions:0.0",
            "/Users/xiling/Work/modelscope",
        );
        {
            let mut st = lock(&core.inner.state);
            st.sessions
                .insert(s_modelscope.session_id.clone(), s_modelscope.clone());
            st.sessions.insert(
                s_same_repo_human.session_id.clone(),
                s_same_repo_human.clone(),
            );
            st.sessions.insert(s_cpa.session_id.clone(), s_cpa.clone());
            st.sessions
                .insert(s_starfane_rev.session_id.clone(), s_starfane_rev.clone());
        }

        // 1. Review handoff into another human session (BOTH cross-project `codex:2.0` AND
        // same-project `opensource:2.0` outside `starfane-sessions`) MUST be rejected!
        for human_target in [&s_cpa, &s_same_repo_human] {
            let blocked = core
                .create_handoff(HandoffDraft {
                    from_session: s_modelscope.session_id.clone(),
                    to: HandoffTarget {
                        session_id: Some(human_target.session_id.clone()),
                        ..Default::default()
                    },
                    intent: HandoffIntent::Review,
                    mode: AccessMode::ReadOnly,
                    summary: "盲审 AIHT2027".into(),
                    body_md: "review".into(),
                    todo: Vec::new(),
                    refs: Vec::new(),
                    self_test: None,
                    include_diff: Some(false),
                    allow_cross_project: None,
                    allow_human_session: None,
                })
                .await
                .expect_err("review handoff to human-owned session must be blocked");
            assert_eq!(blocked.code, ErrorCode::Conflict);
            assert!(blocked.message.contains("review handoff blocked"));
        }
        assert!(lock(&core.inner.state).handoffs.is_empty());

        // 2. Non-review (`Ask`) cross-project hijack is ALSO blocked without `allow_cross_project`.
        let blocked_ask = core
            .create_handoff(HandoffDraft {
                from_session: s_modelscope.session_id.clone(),
                to: HandoffTarget {
                    session_id: Some(s_cpa.session_id.clone()),
                    ..Default::default()
                },
                intent: HandoffIntent::Ask,
                mode: AccessMode::ReadOnly,
                summary: "ask".into(),
                body_md: "ask".into(),
                todo: Vec::new(),
                refs: Vec::new(),
                self_test: None,
                include_diff: Some(false),
                allow_cross_project: None,
                allow_human_session: None,
            })
            .await
            .expect_err("cross-project Ask must be blocked");
        assert_eq!(blocked_ask.code, ErrorCode::Conflict);
        assert!(blocked_ask
            .message
            .contains("cross-project handoff blocked"));

        // 3. Dedicated `starfane-sessions` review target in the same project succeeds cleanly!
        core.create_handoff(HandoffDraft {
            from_session: s_modelscope.session_id.clone(),
            to: HandoffTarget {
                session_id: Some(s_starfane_rev.session_id.clone()),
                ..Default::default()
            },
            intent: HandoffIntent::Review,
            mode: AccessMode::ReadOnly,
            summary: "starfane-sessions review".into(),
            body_md: "review".into(),
            todo: Vec::new(),
            refs: Vec::new(),
            self_test: None,
            include_diff: Some(false),
            allow_cross_project: None,
            allow_human_session: None,
        })
        .await
        .expect("starfane-sessions review target must be allowed");

        // 4. And callback reply from `starfane-sessions:0.0` back to the human caller `opensource:1.0`
        // succeeds automatically on the established thread without needing `allow_human_session`!
        core.create_handoff(HandoffDraft {
            from_session: s_starfane_rev.session_id.clone(),
            to: HandoffTarget {
                session_id: Some(s_modelscope.session_id.clone()),
                ..Default::default()
            },
            intent: HandoffIntent::Review,
            mode: AccessMode::ReadOnly,
            summary: "盲审完成回传".into(),
            body_md: "report".into(),
            todo: Vec::new(),
            refs: Vec::new(),
            self_test: None,
            include_diff: Some(false),
            allow_cross_project: None,
            allow_human_session: None,
        })
        .await
        .expect("callback reply from starfane-sessions reviewer back to caller must succeed");

        core.request_shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
