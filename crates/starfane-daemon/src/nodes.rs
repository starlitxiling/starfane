//! Local multi-mux pool (`tmux` + `zellij`) and multi-host federation (`NodeProvider`).
//!
//! Supports mixing zero-install SSH ControlMaster hosts (`SshMuxNodeProvider`) and
//! full peer `starfaned` federation (`PeerDaemonNodeProvider` with multi-candidate
//! outbound endpoint failover & Split Ownership) on the same hub.

use crate::config::{NodeConfig, NodeKindConfig, NotifyOwnership, TeamConfig};
use crate::core::discover::{legacy_session_id, next_sequential_window_name};
use crate::core::metrics::{
    agy_step_timings_to_metrics, encode_claude_project_dir, epoch_i64_to_ms,
    extract_agy_effort_from_model, extract_codex_status_title,
    extract_session_id_from_transcript_path, is_post_birth_timestamp, merge_metrics,
    parse_agy_step_timing_tsv, parse_codex_status_line_model_effort, parse_lsof_agy_presence_all,
    parse_ps_etime_secs, parse_status_line_metrics, AgyStepTiming,
};
use crate::core::transcript::{
    parse_iso8601_ms, TranscriptIndexCache, TranscriptMessage, TranscriptQuery, TranscriptResponse,
    TranscriptWatermark,
};
use crate::core::uploads::{decode_base64, detect_image_magic, MAX_IMAGE_BYTES};
use crate::core::util::sanitize_line;
use crate::notice::BoxFuture;
use crate::peer_client::{
    PeerHttpError, PeerKeepAlivePool, PeerSseEndpoint, PeerSseSignal, PeerSseSubscriber,
    SshLoopbackTunnel,
};
use crate::remote_mirror::{
    parse_codex_default_effort_toml, parse_sf_stat_line, RemoteFileStat, RemoteTranscriptMirror,
    MAX_INLINE_DELTA_BYTES,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use starfane_proto::{
    id, AgentKind, ApiError, Confidence, DaemonEvent, DeliveryLevel, DeliveryReport,
    DeliveryStatus, Effort, ErrorCode, EventDetail, EventId, EventKind, GateCheck, GateReport,
    HandoffId, HandoffStatusEntry, HostId, HostKind, HostRecord, HostStatus, NormalizedEvent,
    PaneId, PaneResolution, PeerHandoffDeliverRequest, PeerHandoffDeliverResponse,
    SessionFileReadResponse, SessionFilesResponse, SessionGitDiffResponse, SessionId,
    SessionMetrics, SessionRecord, SessionState, LOCAL_HOST_ID, PROTO_VERSION,
};
use starfane_tmux::{
    adaptive_paste_settle_ms, build_snapshot, cap_page_bytes, capture_zellij_backup_sessions,
    classify_panes_with_git_lookup, detect_auth_login_prompt, detect_blocking_startup_prompt,
    detect_codex_update_prompt, detect_folder_trust_prompt, detect_interactive_permission_prompt,
    detect_interactive_question_prompt, is_paste_stuck_in_prompt, is_user_watching,
    is_zellij_pane_id, parse_clients, parse_panes, parse_zellij_clients_text, parse_zellij_pane_id,
    parse_zellij_panes_json, parse_zellij_tabs_json, qualify_host_pane, qualify_host_session,
    restore_zellij_sessions, shell_single_quote, split_host_prefix, trim_and_cap_tail,
    validate_interactive_key, validate_interactive_text, CaptureRequest, ClientInfo, ConduitLane,
    DiscoverOptions, DiscoveredPane, ExecTransport, FocusOutcome, GateConfig, PaneAgentHint,
    PaneInfo, PanePreview, PaneStatus, RestoreOptions, RestoreReport, SshConduitPool, SshExec,
    SuspendPaneReq, TerminalMux, Tmux, TmuxBackupSnapshot, TmuxError, WakePaneReq, ZellijMux,
    MAX_CAPTURE_BYTES, MAX_CAPTURE_LINES, MAX_FULL_CAPTURE_BYTES, MAX_FULL_CAPTURE_LINES,
};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{Notify, Semaphore};

const SSH_SPLIT_MARKER: &str = "__SF_SSH_PS_SPLIT__";

const SEC_META: &str = "__SF_SEC_META__";
const SEC_PANES: &str = "__SF_SEC_PANES__";
const SEC_PS: &str = "__SF_SEC_PS__";
const SEC_TAILS: &str = "__SF_SEC_TAILS__";
const SEC_RESOLVE: &str = "__SF_SEC_RESOLVE__";
const SEC_TR_STATS: &str = "__SF_SEC_TR_STATS__";
const SEC_HOT_DELTAS: &str = "__SF_SEC_HOT_DELTAS__";
const SEC_ZELLIJ: &str = "__SF_SEC_ZELLIJ__";

const PF_META: &str = "__SF_PF_META__";
const PF_WINDOWS: &str = "__SF_PF_WINDOWS__";
const PF_TEAM_TOML: &str = "__SF_PF_TEAM_TOML__";
const PF_AGENT_CFG: &str = "__SF_PF_AGENT_CFG__";

const SSH_BG_MAX_CONCURRENT: usize = 4;
const SSH_INTERACTIVE_MAX_CONCURRENT: usize = 1;
const LEGACY_STABLE_TICKS: u32 = 3;
const LEGACY_SPAWN_GRACE_MS: u64 = 15_000;
const CLAUDE_PID_START_MAX_SKEW_MS: u64 = 120_000;
const RECENT_CLOSE_TOMBSTONE_MS: u64 = 5_000;
const MAX_STAGED_CACHE_ENTRIES: usize = 256;
const RTT_UNSET: u64 = u64::MAX;
const SSH_PING_INTERVAL_MS: u64 = 15_000;
const SSH_PING_TIMEOUT: Duration = Duration::from_secs(3);
const SSH_STAGE_CONDUIT_MAX_BYTES: usize = 64 * 1024;
const SSH_HOT_CURSOR_MAX: usize = 6;
const SSH_WARM_TOP_N: usize = 8;
const SSH_INLINE_OUTPUT_MAX_BYTES: usize = 32 * 1024;
const SSH_INLINE_OUTPUT_MAX_TURNS: usize = 32;
const WATCH_DEBOUNCE_MS: u64 = 75;
const WATCH_DEBOUNCE_IDLE_MS: u64 = 400;
const WATCH_DIGEST_ACTIVE_MS: u64 = 1_000;
const WATCH_DIGEST_IDLE_MS: u64 = 3_000;
const WATCH_MAX_LINE_KEEP_BYTES: usize = 4 * 1024;

/// Remote non-interactive `$PATH` + UTF-8 locale bootstrap prepended to SSH POSIX `/bin/sh` scripts.
pub(crate) use starfane_tmux::REMOTE_SHELL_ENV_BOOTSTRAP as REMOTE_PATH_BOOTSTRAP;

/// POSIX `/bin/sh` helper propagating user proxy settings (`http_proxy` / `https_proxy` /
/// `all_proxy` / `no_proxy` from `~/.zshenv`, `~/.zprofile`, `~/.profile`, `~/.zshrc`, `~/.bashrc`)
/// and `AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1` into both the current shell and any live `tmux`
/// server/session before spawning, waking, or suspending remote agent panes.
///
/// Prevents two recurring remote macOS/Linux issues:
/// 1. `tmux new-window -- agy` bypassing interactive `~/.zshrc` proxy exports and timing out on
///    `oauth2.googleapis.com` during silent token refresh (forcing spurious OAuth re-logins).
/// 2. Split-brain OAuth storage on macOS between Keychain (local desktop panes without `SSH_CLIENT`)
///    and `~/.gemini/antigravity-cli/antigravity-oauth-token-unified` (SSH panes).
pub(crate) const REMOTE_TMUX_AGENT_ENV_SYNC_FN: &str = r#"sf_sync_tmux_agent_env() {
  _sf_tsess="${1:-}"
  [ "$#" -gt 0 ] && shift
  if [ -z "${https_proxy:-}${HTTPS_PROXY:-}${http_proxy:-}${HTTP_PROXY:-}${all_proxy:-}${ALL_PROXY:-}" ]; then
    for _rc in "$HOME/.zshenv" "$HOME/.zprofile" "$HOME/.profile" "$HOME/.zshrc" "$HOME/.bashrc"; do
      [ -r "$_rc" ] || continue
      while IFS= read -r _ln || [ -n "$_ln" ]; do
        _trim="${_ln#"${_ln%%[![:space:]]*}"}"
        case "$_trim" in
          ''|'#'*) continue ;;
          *proxy=*|*PROXY=*|*AGY_CLI_FORCE_FILE_TOKEN_STORAGE=*) ;;
          *) continue ;;
        esac
        for _tok in $_trim; do
          case "$_tok" in
            '#'*) break ;;
            export) continue ;;
            http_proxy=*|https_proxy=*|all_proxy=*|no_proxy=*|HTTP_PROXY=*|HTTPS_PROXY=*|ALL_PROXY=*|NO_PROXY=*|AGY_CLI_FORCE_FILE_TOKEN_STORAGE=*)
              _k="${_tok%%=*}"
              _v="${_tok#*=}"
              _v="${_v%;}"
              _v="${_v%\"}"; _v="${_v#\"}"
              _v="${_v%\'}"; _v="${_v#\'}"
              case "$_v" in
                '${'*':-'*'}')
                  _v="${_v#*:-}"
                  _v="${_v%\}}"
                  ;;
              esac
              case "$_v" in
                ''|*'$'*|*'`'*|*'('*|*')'*|*' '*|*';'*|*'&'*|*'|'*) continue ;;
              esac
              eval "_cur=\${$_k:-}"
              if [ -z "$_cur" ]; then
                export "$_k=$_v"
              fi
              ;;
          esac
        done
      done < "$_rc"
    done
  fi
  if [ -n "${https_proxy:-}${HTTPS_PROXY:-}${http_proxy:-}${HTTP_PROXY:-}${all_proxy:-}${ALL_PROXY:-}" ]; then
    if [ -z "${no_proxy:-}" ] && [ -z "${NO_PROXY:-}" ]; then
      export no_proxy="127.0.0.1,localhost,::1"
      export NO_PROXY="127.0.0.1,localhost,::1"
    fi
  fi
  if [ -z "${AGY_CLI_FORCE_FILE_TOKEN_STORAGE:-}" ]; then
    export AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1
  fi
  if [ "$#" -gt 0 ] && "$@" list-sessions >/dev/null 2>&1; then
    for _ev in AGY_CLI_FORCE_FILE_TOKEN_STORAGE http_proxy https_proxy all_proxy no_proxy HTTP_PROXY HTTPS_PROXY ALL_PROXY NO_PROXY; do
      eval "_val=\${$_ev:-}"
      if [ -n "$_val" ]; then
        "$@" set-environment -g "$_ev" "$_val" 2>/dev/null || true
        if [ -n "$_sf_tsess" ]; then
          "$@" set-environment -t "=$_sf_tsess" "$_ev" "$_val" 2>/dev/null || true
        fi
      fi
    done
  fi
}
"#;

/// Portable POSIX `stat` wrapper honoring `SF_STAT_MODE` (`bsd` / `gnu`) detected once by
/// `PersistentSshConduit` (falling back cleanly to auto-detect on one-shot `SshExec`).
pub(crate) const REMOTE_SF_STAT_FN: &str = r#"if [ -z "${SF_STAT_MODE:-}" ]; then
  if stat -c '%s' / >/dev/null 2>&1; then SF_STAT_MODE=gnu
  elif stat -f '%z' / >/dev/null 2>&1; then SF_STAT_MODE=bsd
  else SF_STAT_MODE=unknown; fi
fi
sf_stat() {
  case "$SF_STAT_MODE" in
    gnu) stat -c '%i %s %Y' "$1" 2>/dev/null || printf '0 -1 0\n' ;;
    bsd) stat -f '%i %z %m' "$1" 2>/dev/null || printf '0 -1 0\n' ;;
    *) stat -c '%i %s %Y' "$1" 2>/dev/null || stat -f '%i %z %m' "$1" 2>/dev/null || printf '0 -1 0\n' ;;
  esac
}
sf_batch_stat() {
  [ "$#" -gt 0 ] || return 0
  case "$SF_STAT_MODE" in
    bsd) stat -f '%i %z %m %N' "$@" 2>/dev/null || true ;;
    gnu) stat -c '%i %s %Y %n' "$@" 2>/dev/null || true ;;
    *)
      for _sp in "$@"; do
        printf '%s %s\n' "$(sf_stat "$_sp")" "$_sp"
      done
      ;;
  esac
}
"#;

// ---------------------------------------------------------------------------
// LocalMuxPool (Tmux + optional Zellij >= 0.44)
// ---------------------------------------------------------------------------

/// Coordinates all local terminal multiplexers (`tmux` and optional `zellij >= 0.44`).
#[derive(Debug, Clone)]
pub struct LocalMuxPool {
    pub tmux: Tmux,
    pub zellij: Option<ZellijMux>,
}

impl LocalMuxPool {
    pub fn new(tmux: Tmux, zellij_bin: PathBuf, zellij_enabled: bool) -> Self {
        let zellij = if zellij_enabled {
            let z = ZellijMux::new(zellij_bin).with_custom_agents(tmux.custom_agents().to_vec());
            if z.available() {
                log::info!("zellij multiplexer detected ({:?})", z.version());
                Some(z)
            } else {
                None
            }
        } else {
            None
        };
        Self { tmux, zellij }
    }

    pub fn is_zellij_pane(pane: &PaneId) -> bool {
        parse_zellij_pane_id(pane.as_str()).is_some()
    }

    pub fn list_all_panes(&self) -> Result<Vec<PaneInfo>, TmuxError> {
        let mut panes = match self.tmux.list_panes() {
            Ok(p) => p,
            Err(e) if self.zellij.is_some() => {
                log::debug!("tmux list_panes skipped (zellij active): {e}");
                Vec::new()
            }
            Err(e) => return Err(e),
        };
        if let Some(zj) = &self.zellij {
            match zj.list_panes() {
                Ok(mut zpanes) => panes.append(&mut zpanes),
                Err(e) => log::debug!("zellij list_panes failed: {e}"),
            }
        }
        Ok(panes)
    }

    pub fn list_all_clients(&self) -> Result<Vec<ClientInfo>, TmuxError> {
        let mut clients = self.tmux.list_clients().unwrap_or_default();
        if let Some(zj) = &self.zellij {
            if let Ok(mut zclients) = zj.list_clients() {
                clients.append(&mut zclients);
            }
        }
        Ok(clients)
    }

    pub fn discover_panes_from(
        &self,
        panes: &[PaneInfo],
        opts: DiscoverOptions,
    ) -> Vec<DiscoveredPane> {
        let mut tmux_panes = Vec::new();
        let mut zj_panes = Vec::new();
        for p in panes {
            if Self::is_zellij_pane(&p.pane_id) {
                zj_panes.push(p.clone());
            } else {
                tmux_panes.push(p.clone());
            }
        }
        let mut out = if !tmux_panes.is_empty() {
            self.tmux.discover_panes_from(&tmux_panes, opts)
        } else {
            Vec::new()
        };
        if let (Some(zj), false) = (&self.zellij, zj_panes.is_empty()) {
            out.extend(zj.discover_panes_from(&zj_panes, opts));
        }
        out
    }

    pub fn capture_pane(
        &self,
        pane: &PaneId,
        req: &CaptureRequest,
    ) -> Result<PanePreview, TmuxError> {
        if Self::is_zellij_pane(pane) {
            let zj = self.zellij.as_ref().ok_or_else(|| {
                TmuxError::InvalidRequest("zellij mux is not enabled or unavailable".into())
            })?;
            zj.capture_pane(pane, req)
        } else {
            self.tmux.capture_pane(pane, req)
        }
    }

    pub fn capture_panes_tail_batch(
        &self,
        targets: &[(&PaneId, usize)],
    ) -> HashMap<PaneId, String> {
        let mut tmux_targets = Vec::new();
        let mut zj_targets = Vec::new();
        for &(p, n) in targets {
            if Self::is_zellij_pane(p) {
                zj_targets.push((p, n));
            } else {
                tmux_targets.push((p, n));
            }
        }
        let mut out = if !tmux_targets.is_empty() {
            self.tmux.capture_panes_tail_batch(&tmux_targets)
        } else {
            HashMap::new()
        };
        if let (Some(zj), false) = (&self.zellij, zj_targets.is_empty()) {
            out.extend(zj.capture_panes_tail_batch(&zj_targets));
        }
        out
    }

    pub fn cursor_line(&self, pane: &PaneId, cursor_y: u32) -> Result<String, TmuxError> {
        if Self::is_zellij_pane(pane) {
            let zj = self.zellij.as_ref().ok_or_else(|| {
                TmuxError::InvalidRequest("zellij mux is not enabled or unavailable".into())
            })?;
            zj.cursor_line(pane, cursor_y)
        } else {
            self.tmux.cursor_line(pane, cursor_y)
        }
    }

    pub fn capture_visible_screen(&self, pane: &PaneId) -> Result<String, TmuxError> {
        if Self::is_zellij_pane(pane) {
            let zj = self.zellij.as_ref().ok_or_else(|| {
                TmuxError::InvalidRequest("zellij mux is not enabled or unavailable".into())
            })?;
            zj.capture_visible_screen(pane)
        } else {
            self.tmux.capture_visible_screen(pane)
        }
    }

    pub fn exit_copy_mode(&self, pane: &PaneId) -> Result<bool, TmuxError> {
        if Self::is_zellij_pane(pane) {
            Ok(false)
        } else {
            self.tmux.exit_copy_mode(pane)
        }
    }

    pub fn paste_pointer_text(
        &self,
        pane: &PaneId,
        text: &str,
        cfg: &GateConfig,
    ) -> Result<(), TmuxError> {
        if Self::is_zellij_pane(pane) {
            let zj = self.zellij.as_ref().ok_or_else(|| {
                TmuxError::InvalidRequest("zellij mux is not enabled or unavailable".into())
            })?;
            zj.paste_pointer_text(pane, text, cfg)
        } else {
            self.tmux.paste_pointer_text(pane, text, cfg)
        }
    }

    pub fn paste_interactive_text(&self, pane: &PaneId, text: &str) -> Result<(), TmuxError> {
        if Self::is_zellij_pane(pane) {
            let zj = self.zellij.as_ref().ok_or_else(|| {
                TmuxError::InvalidRequest("zellij mux is not enabled or unavailable".into())
            })?;
            zj.paste_interactive_text(pane, text)
        } else {
            self.tmux.paste_interactive_text(pane, text)
        }
    }

    pub fn submit_enter(&self, pane: &PaneId) -> Result<(), TmuxError> {
        if Self::is_zellij_pane(pane) {
            let zj = self.zellij.as_ref().ok_or_else(|| {
                TmuxError::InvalidRequest("zellij mux is not enabled or unavailable".into())
            })?;
            zj.submit_enter(pane)
        } else {
            self.tmux.submit_enter(pane)
        }
    }

    pub fn send_key(&self, pane: &PaneId, key: &str) -> Result<(), TmuxError> {
        if Self::is_zellij_pane(pane) {
            let zj = self.zellij.as_ref().ok_or_else(|| {
                TmuxError::InvalidRequest("zellij mux is not enabled or unavailable".into())
            })?;
            zj.send_key(pane, key)
        } else {
            self.tmux.send_key(pane, key)
        }
    }

    pub fn focus_pane(&self, pane: &PaneId) -> Result<FocusOutcome, TmuxError> {
        if Self::is_zellij_pane(pane) {
            let zj = self.zellij.as_ref().ok_or_else(|| {
                TmuxError::InvalidRequest("zellij mux is not enabled or unavailable".into())
            })?;
            zj.focus_pane(pane)
        } else {
            self.tmux.focus_pane(pane)
        }
    }

    pub fn kill_pane(&self, pane: &PaneId) -> Result<(), TmuxError> {
        if Self::is_zellij_pane(pane) {
            let zj = self.zellij.as_ref().ok_or_else(|| {
                TmuxError::InvalidRequest("zellij mux is not enabled or unavailable".into())
            })?;
            zj.kill_pane(pane)
        } else {
            self.tmux.kill_pane(pane)
        }
    }

    pub fn resize_pane(
        &self,
        pane: &PaneId,
        cols: u16,
        rows: Option<u16>,
    ) -> Result<starfane_tmux::PaneResizeOutcome, TmuxError> {
        if Self::is_zellij_pane(pane) {
            Err(TmuxError::InvalidRequest(
                "zellij pane resize is not supported".into(),
            ))
        } else {
            self.tmux.resize_pane(pane, cols, rows)
        }
    }

    pub fn suspend_pane(&self, req: &starfane_tmux::SuspendPaneReq) -> Result<PaneId, TmuxError> {
        if Self::is_zellij_pane(&req.pane) {
            let zj = self.zellij.as_ref().ok_or_else(|| {
                TmuxError::InvalidRequest("zellij mux is not enabled or unavailable".into())
            })?;
            zj.suspend_pane(req)
        } else {
            self.tmux.suspend_pane(req)
        }
    }

    pub fn wake_suspended_pane(
        &self,
        req: &starfane_tmux::WakePaneReq,
    ) -> Result<PaneId, TmuxError> {
        if Self::is_zellij_pane(&req.pane) {
            let zj = self.zellij.as_ref().ok_or_else(|| {
                TmuxError::InvalidRequest("zellij mux is not enabled or unavailable".into())
            })?;
            zj.wake_suspended_pane(req)
        } else {
            self.tmux.wake_suspended_pane(req)
        }
    }

    pub fn set_status(&self, pane: &PaneId, st: &PaneStatus) -> Result<(), TmuxError> {
        if Self::is_zellij_pane(pane) {
            Ok(())
        } else {
            self.tmux.set_status(pane, st)
        }
    }

    pub fn clear_status(&self, pane: &PaneId) -> Result<(), TmuxError> {
        if Self::is_zellij_pane(pane) {
            Ok(())
        } else {
            self.tmux.clear_status(pane)
        }
    }
}

// ---------------------------------------------------------------------------
// Multi-host NodeProvider abstraction & HostCircuitBreaker
// ---------------------------------------------------------------------------

/// Asynchronous push signal emitted by a remote host's push watcher (`tmux -C` on SSH or
/// `/api/events` SSE subscriber on Peer) to wake `Core`'s per-host supervisor immediately.
#[derive(Debug, Clone)]
#[allow(clippy::large_enum_variant)]
pub enum HostPushSignal {
    DirtyPanes(Vec<PaneId>),
    FullSync,
    PeerSnapshot(Box<NodeSnapshot>),
    PeerEvent(DaemonEvent),
    Reconnect,
}

#[derive(Debug, Clone)]
pub struct NodeSnapshot {
    pub host: HostRecord,
    pub sessions: Vec<SessionRecord>,
    /// Live host-qualified pane IDs currently present on this remote host (when full discovery ran).
    pub live_pane_ids: HashSet<PaneId>,
    /// Heuristic events produced during SSH discovery (`TurnComplete`, `NeedsPermission`, `NeedsInput`).
    pub events: Vec<NormalizedEvent>,
    /// Incremental `DaemonEvent::Output` payloads emitted when remote transcripts or live tails advance.
    pub output_deltas: Vec<DaemonEvent>,
    /// Active handoff statuses (`handoff_id -> {status, updated_ms}`) synced from a Peer daemon.
    pub handoff_statuses: BTreeMap<HandoffId, HandoffStatusEntry>,
}

/// Request payload for spawning an interactive coding-agent session on a remote host.
#[derive(Debug, Clone)]
pub struct RemoteSpawnReq {
    pub agent: AgentKind,
    pub project_root: Option<String>,
    pub tmux_session: String,
    pub window_name: Option<String>,
    pub model: Option<String>,
    pub effort: Option<Effort>,
    pub service_tier: Option<String>,
    pub agy_orchestrator: Option<starfane_proto::AgyOrchestratorConfig>,
    pub permission_mode: Option<String>,
    pub codex_sandbox: Option<String>,
    pub codex_approval: Option<String>,
    pub codex_web_search: bool,
    pub prompt: Option<String>,
    pub known_host_projects: Vec<String>,
    pub create_dir: bool,
    pub auto_spawned: bool,
}

/// Result of spawning an interactive coding-agent session on a remote host.
#[derive(Debug, Clone)]
pub struct RemoteSpawnOutcome {
    pub session: SessionRecord,
    pub response: serde_json::Value,
}

/// Result of resuming a historical Codex thread on a remote host.
#[derive(Debug, Clone)]
pub struct RemoteResumeCodexOutcome {
    pub session: Option<SessionRecord>,
    pub response: serde_json::Value,
}

/// Outcome of an explicit immediate host probe (`POST /api/hosts/{id}/probe`).
#[derive(Debug, Clone, Serialize)]
pub struct HostProbeOutcome {
    pub host_id: HostId,
    pub status: HostStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rtt_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_retry_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub retry_paused: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing)]
    pub snapshot: Option<NodeSnapshot>,
}

/// Per-host circuit breaker isolating flaky or unreachable WAN/VPN hosts:
/// - `Online` (`0` consecutive failures)
/// - `Degraded` (`1..=2` failures: backoff `5s -> 10s`)
/// - `Offline` (`>= 3` failures: exponential backoff `15s -> 30s -> 60s` with ±10% jitter;
///   background reads fast-fail in 0ms until `next_retry_ms` or explicit `reset_for_probe`)
#[derive(Debug, Clone)]
pub struct HostCircuitBreaker {
    host_hash: u64,
    consecutive_failures: u32,
    next_retry_ms: Option<u64>,
    last_error: Option<String>,
    retry_paused: bool,
}

impl HostCircuitBreaker {
    pub fn new(host_id: &str) -> Self {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        host_id.hash(&mut h);
        Self {
            host_hash: h.finish(),
            consecutive_failures: 0,
            next_retry_ms: None,
            last_error: None,
            retry_paused: false,
        }
    }

    pub fn status(&self) -> HostStatus {
        match self.consecutive_failures {
            0 => HostStatus::Online,
            1..=2 => HostStatus::Degraded,
            _ => HostStatus::Offline,
        }
    }

    pub fn consecutive_failures(&self) -> u32 {
        self.consecutive_failures
    }

    pub fn next_retry_ms(&self) -> Option<u64> {
        self.next_retry_ms
    }

    pub fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    pub fn is_retry_paused(&self) -> bool {
        self.retry_paused
    }

    pub fn pause_retry(&mut self) {
        self.retry_paused = true;
        self.next_retry_ms = None;
    }

    pub fn record_success(&mut self) {
        self.consecutive_failures = 0;
        self.next_retry_ms = None;
        self.last_error = None;
        self.retry_paused = false;
    }

    pub fn record_failure(&mut self, now_ms: u64, err: impl Into<String>) -> (HostStatus, u64) {
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        self.last_error = Some(err.into());
        if self.retry_paused {
            self.next_retry_ms = None;
            return (self.status(), now_ms);
        }
        let delay_ms = self.compute_backoff_ms(now_ms, self.consecutive_failures);
        let retry_at = now_ms.saturating_add(delay_ms);
        self.next_retry_ms = Some(retry_at);
        (self.status(), retry_at)
    }

    fn compute_backoff_ms(&self, now_ms: u64, failures: u32) -> u64 {
        match failures {
            0 => 0,
            1 => 5_000,
            2 => 10_000,
            n => {
                let base_ms: u64 = match n {
                    3 => 15_000,
                    4 => 30_000,
                    _ => 60_000,
                };
                // Deterministic ±10% jitter (`900..=1100` thousandths) without external crates.
                let mix = now_ms.wrapping_mul(0x9e37_79b9_7f4a_7c15)
                    ^ self.host_hash
                    ^ (u64::from(n)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
                let mixed = (mix ^ (mix >> 30)).wrapping_mul(0x94d0_49bb_1331_11eb);
                let factor_milli = 900 + ((mixed ^ (mixed >> 31)) % 201);
                base_ms.saturating_mul(factor_milli) / 1_000
            }
        }
    }

    /// Clear the retry gate so an explicit user `probe_now` executes immediately.
    pub fn reset_for_probe(&mut self) {
        self.retry_paused = false;
        self.next_retry_ms = None;
    }

    /// True if a scheduled background sync should be skipped because the backoff window is active.
    pub fn active_backoff_until(&self, now_ms: u64) -> Option<u64> {
        self.next_retry_ms.filter(|&until| now_ms < until)
    }

    /// Fast-fail silent background reads (`capture_pane`, `fetch_transcript`, `list_tmux_sessions`)
    /// in 0ms when the host circuit is paused or `Offline` inside its cooldown window.
    pub fn fast_fail_if_offline(&self, host_id: &HostId, now_ms: u64) -> Result<(), ApiError> {
        if self.retry_paused {
            return Err(ApiError::new(
                ErrorCode::Unavailable,
                format!("host {host_id} auto-retry is paused — click Reconnect to resume"),
            ));
        }
        if self.status() == HostStatus::Offline {
            if let Some(until) = self.active_backoff_until(now_ms) {
                let rem_secs = until.saturating_sub(now_ms).div_ceil(1_000);
                return Err(ApiError::new(
                    ErrorCode::Unavailable,
                    format!("host {host_id} is offline (retry in {rem_secs}s)"),
                ));
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RemoteDirEntry {
    pub is_dir: bool,
    pub name: String,
    pub path: String,
    pub size: u64,
}

#[derive(Debug, Clone)]
pub struct RemoteFileRead {
    pub canonical_path: String,
    pub is_dir: bool,
    pub total_size: u64,
    pub offset: u64,
    pub data: Vec<u8>,
    pub entries: Vec<RemoteDirEntry>,
}

/// Summary of one persisted Codex turn returned by `codex app-server` (`thread/turns/list`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodexTurnSummary {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root_turn_id: Option<String>,
    #[serde(default)]
    pub user_text: String,
}

/// Extract normalized turn metadata and user prompt text from one `Turn` JSON object.
pub(crate) fn extract_codex_turn_summary(val: &Value) -> Option<CodexTurnSummary> {
    let id = val.get("id")?.as_str()?.trim();
    if id.is_empty() {
        return None;
    }
    let root_turn_id = val
        .get("rootTurnId")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let mut user_parts = Vec::new();
    if let Some(items) = val.get("items").and_then(|v| v.as_array()) {
        for item in items {
            if item.get("type").and_then(|v| v.as_str()) != Some("userMessage") {
                continue;
            }
            if let Some(content) = item.get("content").and_then(|v| v.as_array()) {
                for part in content {
                    if let Some(txt) = part.get("text").and_then(|v| v.as_str()) {
                        let t = txt.trim();
                        if !t.is_empty() {
                            user_parts.push(t.to_string());
                        }
                    }
                }
            }
        }
    }
    Some(CodexTurnSummary {
        id: id.to_string(),
        root_turn_id,
        user_text: user_parts.join("\n"),
    })
}

/// Extract turns and `nextCursor` from one `thread/turns/list` JSON result payload.
pub(crate) fn extract_codex_turns_from_page(
    page: &Value,
) -> (Vec<CodexTurnSummary>, Option<String>) {
    let turns = page
        .get("data")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(extract_codex_turn_summary)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let next_cursor = page
        .get("nextCursor")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    (turns, next_cursor)
}

pub trait NodeProvider: Send + Sync {
    fn host_id(&self) -> &HostId;
    fn kind(&self) -> HostKind;
    fn default_display_name(&self) -> &str;
    fn notify_ownership(&self) -> NotifyOwnership;

    fn sync_with_claimed<'a>(
        &'a self,
        display_name: &'a str,
        claimed_external_ids: &'a HashSet<String>,
    ) -> BoxFuture<'a, Result<NodeSnapshot, String>>;

    fn sync<'a>(&'a self, display_name: &'a str) -> BoxFuture<'a, Result<NodeSnapshot, String>> {
        Box::pin(async move {
            let empty = HashSet::new();
            self.sync_with_claimed(display_name, &empty).await
        })
    }

    fn list_tmux_sessions(&self) -> BoxFuture<'_, Result<Vec<String>, ApiError>>;

    fn spawn_session<'a>(
        &'a self,
        display_name: &'a str,
        req: &'a RemoteSpawnReq,
    ) -> BoxFuture<'a, Result<RemoteSpawnOutcome, ApiError>>;

    fn stage_input_files<'a>(
        &'a self,
        files: &'a [(String, PathBuf)],
    ) -> BoxFuture<'a, Result<HashMap<PathBuf, String>, ApiError>>;

    fn probe_now(&self) -> BoxFuture<'_, Result<HostProbeOutcome, ApiError>>;

    fn rtt_ms(&self) -> Option<u64>;

    fn sync_ms(&self) -> Option<u64> {
        None
    }

    fn next_retry_ms(&self) -> Option<u64>;

    fn circuit_status(&self) -> HostStatus;

    fn is_retry_paused(&self) -> bool {
        false
    }

    fn set_retry_paused(&self, _paused: bool) {}

    fn sync_dirty_panes<'a>(
        &'a self,
        display_name: &'a str,
        dirty_panes: &'a [PaneId],
        claimed_external_ids: &'a HashSet<String>,
    ) -> BoxFuture<'a, Result<NodeSnapshot, String>> {
        let _ = dirty_panes;
        self.sync_with_claimed(display_name, claimed_external_ids)
    }

    fn spawn_push_watcher(
        &self,
        _tx: tokio::sync::mpsc::UnboundedSender<HostPushSignal>,
    ) -> Option<tokio::task::JoinHandle<()>> {
        None
    }

    fn capture_pane<'a>(
        &'a self,
        local_pane: &'a PaneId,
        req: &'a CaptureRequest,
    ) -> BoxFuture<'a, Result<PanePreview, ApiError>>;

    fn resize_pane<'a>(
        &'a self,
        local_pane: &'a PaneId,
        cols: u16,
        rows: Option<u16>,
    ) -> BoxFuture<'a, Result<starfane_tmux::PaneResizeOutcome, ApiError>> {
        let _ = (local_pane, cols, rows);
        Box::pin(async {
            Err(ApiError::bad_request(
                "remote host does not support pane resize",
            ))
        })
    }

    fn fetch_transcript<'a>(
        &'a self,
        remote_session: &'a SessionId,
        query: &'a TranscriptQuery,
    ) -> BoxFuture<'a, Result<TranscriptResponse, ApiError>>;

    fn fetch_transcript_with_hint<'a>(
        &'a self,
        remote_session: &'a SessionId,
        query: &'a TranscriptQuery,
        fallback_record: Option<&'a SessionRecord>,
    ) -> BoxFuture<'a, Result<TranscriptResponse, ApiError>> {
        let _ = fallback_record;
        self.fetch_transcript(remote_session, query)
    }

    fn dispatch_interactive<'a>(
        &'a self,
        remote_session: Option<&'a SessionId>,
        local_pane: &'a PaneId,
        text: &'a str,
        settle_ms: u64,
    ) -> BoxFuture<'a, Result<DeliveryReport, ApiError>>;

    fn dispatch_interactive_with_attachments<'a>(
        &'a self,
        remote_session: Option<&'a SessionId>,
        local_pane: &'a PaneId,
        text: &'a str,
        attachments: &'a [starfane_proto::PasteAttachment],
        settle_ms: u64,
    ) -> BoxFuture<'a, Result<DeliveryReport, ApiError>> {
        let _ = attachments;
        self.dispatch_interactive(remote_session, local_pane, text, settle_ms)
    }

    fn fetch_model_catalog(
        &self,
    ) -> BoxFuture<'_, Result<crate::core::models::ModelCatalog, ApiError>> {
        Box::pin(async {
            Err(ApiError::new(
                ErrorCode::Unavailable,
                "remote model catalog unsupported on this node kind",
            ))
        })
    }

    fn fetch_model_catalog_with_refresh(
        &self,
        _force_refresh: bool,
    ) -> BoxFuture<'_, Result<crate::core::models::ModelCatalog, ApiError>> {
        self.fetch_model_catalog()
    }

    fn fetch_slash_commands(
        &self,
        _agent: Option<AgentKind>,
    ) -> BoxFuture<'_, Result<crate::core::slash::SlashCommandsResponse, ApiError>> {
        Box::pin(async {
            Err(ApiError::new(
                ErrorCode::Unavailable,
                "remote slash command catalog unsupported on this node kind",
            ))
        })
    }

    fn list_codex_threads<'a>(
        &'a self,
        _query: Option<&'a str>,
        _limit: usize,
        _include_archived: bool,
    ) -> BoxFuture<'a, Result<Vec<crate::core::codex_history::CodexThreadItem>, ApiError>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn resume_codex_thread<'a>(
        &'a self,
        _host_display_name: &'a str,
        _req: &'a crate::core::codex_history::ResumeCodexThreadRequest,
    ) -> BoxFuture<'a, Result<RemoteResumeCodexOutcome, ApiError>> {
        Box::pin(async {
            Err(ApiError::new(
                ErrorCode::Unavailable,
                "remote codex thread resume unsupported on this node kind",
            ))
        })
    }

    fn codex_doctor(
        &self,
    ) -> BoxFuture<'_, Result<crate::core::codex_history::CodexDoctorResponse, ApiError>> {
        Box::pin(async {
            Err(ApiError::new(
                ErrorCode::Unavailable,
                "remote codex doctor unsupported on this node kind",
            ))
        })
    }

    fn probe_agy_disk_health<'a>(
        &'a self,
        _conv_ids: &'a [String],
    ) -> BoxFuture<'a, Result<crate::core::disk_guard::RemoteAgyDiskProbe, ApiError>> {
        Box::pin(async { Ok(crate::core::disk_guard::RemoteAgyDiskProbe::default()) })
    }

    fn compact_agy_conversation<'a>(
        &'a self,
        _conv_id: &'a str,
    ) -> BoxFuture<'a, Result<(u64, u64, String), ApiError>> {
        Box::pin(async {
            Err(ApiError::new(
                ErrorCode::Unavailable,
                "remote agy conversation compact unsupported on this node kind",
            ))
        })
    }

    fn probe_agent_versions(
        &self,
    ) -> BoxFuture<'_, Result<crate::core::agent_upgrade::RawHostAgentProbe, ApiError>> {
        Box::pin(async {
            Err(ApiError::new(
                ErrorCode::Unavailable,
                "remote agent version probe unsupported on this node kind",
            ))
        })
    }

    fn run_agent_upgrade_script<'a>(
        &'a self,
        _script: &'a str,
        _timeout: Duration,
        _on_log: Arc<dyn Fn(&str) + Send + Sync>,
    ) -> BoxFuture<'a, Result<(), ApiError>> {
        Box::pin(async {
            Err(ApiError::new(
                ErrorCode::Unavailable,
                "remote agent upgrade unsupported on this node kind",
            ))
        })
    }

    fn start_peer_agent_upgrade<'a>(
        &'a self,
        _req: &'a crate::core::agent_upgrade::AgentUpgradeRequest,
    ) -> BoxFuture<'a, Result<crate::core::agent_upgrade::AgentUpgradeJob, ApiError>> {
        Box::pin(async {
            Err(ApiError::new(
                ErrorCode::Unavailable,
                "peer agent upgrade unsupported on this node kind",
            ))
        })
    }

    fn get_peer_agent_upgrade_job<'a>(
        &'a self,
        _job_id: &'a str,
    ) -> BoxFuture<'a, Result<crate::core::agent_upgrade::AgentUpgradeJob, ApiError>> {
        Box::pin(async {
            Err(ApiError::new(
                ErrorCode::Unavailable,
                "peer agent upgrade polling unsupported on this node kind",
            ))
        })
    }

    fn session_metrics<'a>(
        &'a self,
        _remote_session: &'a SessionId,
    ) -> BoxFuture<'a, Result<Option<SessionMetrics>, ApiError>> {
        Box::pin(async { Ok(None) })
    }

    fn focus_pane<'a>(
        &'a self,
        remote_session: &'a SessionId,
        local_pane: &'a PaneId,
    ) -> BoxFuture<'a, Result<serde_json::Value, ApiError>>;

    fn close_pane<'a>(
        &'a self,
        remote_session: &'a SessionId,
        local_pane: &'a PaneId,
    ) -> BoxFuture<'a, Result<serde_json::Value, ApiError>>;

    fn archive_codex_thread<'a>(
        &'a self,
        _thread_id: &'a str,
    ) -> BoxFuture<'a, Result<(), ApiError>> {
        Box::pin(async {
            Err(ApiError::new(
                ErrorCode::Unavailable,
                "remote codex archive unsupported on this node kind",
            ))
        })
    }

    fn suspend_pane<'a>(
        &'a self,
        remote_session: &'a SessionId,
        local_pane: &'a PaneId,
        cwd: Option<&'a str>,
        waiter_script: &'a str,
        allow_fresh: bool,
    ) -> BoxFuture<'a, Result<PaneId, ApiError>> {
        let _ = (remote_session, local_pane, cwd, waiter_script, allow_fresh);
        Box::pin(async {
            Err(ApiError::bad_request(
                "remote host does not support suspending agent sessions",
            ))
        })
    }

    fn wake_suspended_pane<'a>(
        &'a self,
        remote_session: &'a SessionId,
        local_pane: &'a PaneId,
    ) -> BoxFuture<'a, Result<PaneId, ApiError>> {
        let _ = (remote_session, local_pane);
        Box::pin(async {
            Err(ApiError::bad_request(
                "remote host does not support waking suspended sessions",
            ))
        })
    }

    fn takeover_suspended_dsh<'a>(
        &'a self,
        cwd: Option<&'a str>,
        window_name: Option<&'a str>,
        resume_argv: &'a [String],
    ) -> BoxFuture<'a, Result<PaneId, ApiError>> {
        let _ = (cwd, window_name, resume_argv);
        Box::pin(async {
            Err(ApiError::bad_request(
                "remote host does not support resuming paneless DSH desktop sessions",
            ))
        })
    }

    fn respawn_session_in_place<'a>(
        &'a self,
        local_pane: &'a PaneId,
        cwd: Option<&'a str>,
        agent: AgentKind,
        argv: &'a [String],
    ) -> BoxFuture<'a, Result<(), ApiError>> {
        let _ = (local_pane, cwd, agent, argv);
        Box::pin(async {
            Err(ApiError::bad_request(
                "remote host does not support in-place session respawn",
            ))
        })
    }

    fn spawn_resumed_window<'a>(
        &'a self,
        tmux_session: &'a str,
        window_name: &'a str,
        cwd: Option<&'a str>,
        agent: AgentKind,
        resume_argv: &'a [String],
    ) -> BoxFuture<'a, Result<(PaneId, String, String), ApiError>> {
        let _ = (tmux_session, window_name, cwd, agent, resume_argv);
        Box::pin(async {
            Err(ApiError::bad_request(
                "remote host does not support spawning resumed windows",
            ))
        })
    }

    fn codex_list_turns<'a>(
        &'a self,
        thread_id: &'a str,
    ) -> BoxFuture<'a, Result<Vec<CodexTurnSummary>, ApiError>> {
        let _ = thread_id;
        Box::pin(async {
            Err(ApiError::bad_request(
                "remote host does not support codex turn listing",
            ))
        })
    }

    fn codex_revert_thread<'a>(
        &'a self,
        thread_id: &'a str,
        before_turn_id: &'a str,
    ) -> BoxFuture<'a, Result<(), ApiError>> {
        let _ = (thread_id, before_turn_id);
        Box::pin(async {
            Err(ApiError::bad_request(
                "remote host does not support codex thread/revert",
            ))
        })
    }

    fn switch_session_model<'a>(
        &'a self,
        remote_session: &'a SessionId,
        req: &'a crate::core::model_switch::SwitchModelRequest,
    ) -> BoxFuture<'a, Result<crate::core::model_switch::SwitchModelResponse, ApiError>> {
        let _ = (remote_session, req);
        Box::pin(async {
            Err(ApiError::bad_request(
                "remote host does not support peer model switching",
            ))
        })
    }

    fn send_key<'a>(
        &'a self,
        remote_session: &'a SessionId,
        local_pane: &'a PaneId,
        key: &'a str,
    ) -> BoxFuture<'a, Result<(), ApiError>> {
        let _ = (remote_session, local_pane, key);
        Box::pin(async {
            Err(ApiError::bad_request(
                "remote host does not support interactive keys",
            ))
        })
    }

    fn send_keys_and_text<'a>(
        &'a self,
        remote_session: &'a SessionId,
        local_pane: &'a PaneId,
        keys: &'a [String],
        text: Option<&'a str>,
        submit_text: bool,
    ) -> BoxFuture<'a, Result<(), ApiError>> {
        let _ = submit_text;
        if text.is_some_and(|t| !t.is_empty()) {
            return Box::pin(async {
                Err(ApiError::bad_request(
                    "remote host does not support interactive Write-in text",
                ))
            });
        }
        let keys_owned = keys.to_vec();
        Box::pin(async move {
            for (idx, k) in keys_owned.iter().enumerate() {
                self.send_key(remote_session, local_pane, k).await?;
                if idx + 1 < keys_owned.len() {
                    tokio::time::sleep(Duration::from_millis(35)).await;
                }
            }
            Ok(())
        })
    }

    fn fetch_quota<'a>(
        &'a self,
        agent: AgentKind,
    ) -> BoxFuture<'a, Result<crate::core::quota::AgentQuotaReport, ApiError>> {
        let hid = self.host_id().to_string();
        Box::pin(async move { Ok(crate::core::quota::not_implemented_report(agent, &hid)) })
    }

    fn consume_quota_reset_credit<'a>(
        &'a self,
        agent: AgentKind,
        _credit_id: Option<String>,
        _idempotency_key: String,
    ) -> BoxFuture<'a, Result<crate::core::quota::QuotaResetCreditOutcomeResponse, ApiError>> {
        let _ = agent;
        Box::pin(async {
            Err(ApiError::bad_request(
                "remote host does not support quota reset-credit redemption",
            ))
        })
    }

    /// Fail-closed check whether a human client is currently watching `local_pane`
    /// within `inactive_secs`. Returns `true` on error or unknown state.
    fn is_pane_user_watching<'a>(
        &'a self,
        local_pane: &'a PaneId,
        inactive_secs: u64,
    ) -> BoxFuture<'a, bool> {
        let _ = (local_pane, inactive_secs);
        Box::pin(async { true })
    }

    fn capture_backup_snapshot<'a>(
        &'a self,
        hints: &'a HashMap<PaneId, PaneAgentHint>,
        exclude: &'a [String],
        now_ms: u64,
    ) -> BoxFuture<'a, Result<TmuxBackupSnapshot, ApiError>> {
        let _ = (hints, exclude, now_ms);
        Box::pin(async {
            Err(ApiError::bad_request(
                "host does not support backup capture",
            ))
        })
    }

    fn restore_backup_snapshot<'a>(
        &'a self,
        snap: &'a TmuxBackupSnapshot,
        opts: &'a RestoreOptions,
    ) -> BoxFuture<'a, Result<RestoreReport, ApiError>> {
        let _ = (snap, opts);
        Box::pin(async {
            Err(ApiError::bad_request(
                "host does not support backup restore",
            ))
        })
    }

    fn run_shell_cmd<'a>(
        &'a self,
        _script: &'a str,
        _timeout: Duration,
        _background: bool,
    ) -> BoxFuture<'a, Result<Option<starfane_tmux::ExecBytesOutput>, ApiError>> {
        Box::pin(async { Ok(None) })
    }

    fn auto_restore_on_reboot(&self) -> bool {
        false
    }

    fn ssh_target_hint(&self) -> Option<&str> {
        None
    }

    fn read_remote_file<'a>(
        &'a self,
        raw_path: &'a str,
        allowed_roots: &'a [String],
        offset: u64,
        max_bytes: usize,
        list_dir: bool,
    ) -> BoxFuture<'a, Result<RemoteFileRead, ApiError>> {
        let _ = (raw_path, allowed_roots, offset, max_bytes, list_dir);
        Box::pin(async {
            Err(ApiError::new(
                ErrorCode::Conflict,
                "remote host does not support on-demand file preview",
            ))
        })
    }

    fn session_files<'a>(
        &'a self,
        session: &'a SessionRecord,
        query: Option<&'a str>,
        grep: Option<&'a str>,
        regex: bool,
        path_prefix: Option<&'a str>,
        limit: usize,
    ) -> BoxFuture<'a, Result<SessionFilesResponse, ApiError>> {
        let _ = (session, query, grep, regex, path_prefix, limit);
        Box::pin(async {
            Err(ApiError::new(
                ErrorCode::Unavailable,
                "remote host does not support session_files",
            ))
        })
    }

    fn read_session_file<'a>(
        &'a self,
        session: &'a SessionRecord,
        path: &'a str,
        line_start: Option<usize>,
        line_end: Option<usize>,
        max_bytes: usize,
    ) -> BoxFuture<'a, Result<SessionFileReadResponse, ApiError>> {
        let _ = (session, path, line_start, line_end, max_bytes);
        Box::pin(async {
            Err(ApiError::new(
                ErrorCode::Unavailable,
                "remote host does not support read_session_file",
            ))
        })
    }

    fn session_git_diff<'a>(
        &'a self,
        session: &'a SessionRecord,
        file: Option<&'a str>,
        context: usize,
        stat_only: bool,
        exclude_secrets: bool,
    ) -> BoxFuture<'a, Result<SessionGitDiffResponse, ApiError>> {
        let _ = (session, file, context, stat_only, exclude_secrets);
        Box::pin(async {
            Err(ApiError::new(
                ErrorCode::Unavailable,
                "remote host does not support session_git_diff",
            ))
        })
    }

    fn deliver_handoff<'a>(
        &'a self,
        req: &'a PeerHandoffDeliverRequest,
    ) -> BoxFuture<'a, Result<PeerHandoffDeliverResponse, ApiError>> {
        let _ = req;
        Box::pin(async {
            Err(ApiError::new(
                ErrorCode::Unavailable,
                "remote host does not support peer handoff deposit",
            ))
        })
    }
}

/// Strip `<host_id>:` prefix from a host-qualified session ID before sending outbound to that host.
pub(crate) fn unqualify_host_session(host_id: &HostId, sid: &SessionId) -> SessionId {
    let prefix = format!("{}:", host_id.as_str());
    match sid.as_str().strip_prefix(&prefix) {
        Some(rest) if !rest.is_empty() => SessionId::new(rest),
        _ => sid.clone(),
    }
}

pub fn build_remote_providers(
    nodes: &[NodeConfig],
    state_dir: &Path,
) -> HashMap<HostId, Arc<dyn NodeProvider>> {
    let shared_idx = Arc::new(TranscriptIndexCache::default());
    build_remote_providers_with_transcript_cache(nodes, state_dir, shared_idx)
}

pub type SseActivityHandle = (Arc<std::sync::atomic::AtomicUsize>, Arc<Notify>);

pub fn build_remote_providers_with_transcript_cache(
    nodes: &[NodeConfig],
    state_dir: &Path,
    transcript_index: Arc<TranscriptIndexCache>,
) -> HashMap<HostId, Arc<dyn NodeProvider>> {
    build_remote_providers_with_caches(nodes, state_dir, transcript_index, None)
}

pub fn build_single_remote_provider(
    cfg: &NodeConfig,
    state_dir: &Path,
    shared_mirror: Arc<RemoteTranscriptMirror>,
    transcript_index: Arc<TranscriptIndexCache>,
    sse_activity: Option<SseActivityHandle>,
) -> Option<(HostId, Arc<dyn NodeProvider>)> {
    if !cfg.enabled {
        return None;
    }
    let host_id = HostId::new(cfg.id.trim());
    if host_id.is_empty() || host_id.as_str() == LOCAL_HOST_ID {
        return None;
    }
    let provider: Arc<dyn NodeProvider> = match cfg.kind {
        NodeKindConfig::Ssh => Arc::new(
            SshMuxNodeProvider::with_shared_caches(cfg, state_dir, shared_mirror, transcript_index)
                .with_sse_activity(sse_activity),
        ),
        NodeKindConfig::Peer => Arc::new(PeerDaemonNodeProvider::with_state_dir(cfg, state_dir)),
        NodeKindConfig::Bridge => {
            Arc::new(crate::bridge_node::BridgeNodeProvider::with_shared_caches(
                cfg,
                state_dir,
                shared_mirror,
                transcript_index,
            ))
        }
    };
    Some((host_id, provider))
}

pub fn build_remote_providers_with_caches(
    nodes: &[NodeConfig],
    state_dir: &Path,
    transcript_index: Arc<TranscriptIndexCache>,
    sse_activity: Option<SseActivityHandle>,
) -> HashMap<HostId, Arc<dyn NodeProvider>> {
    let shared_mirror = Arc::new(RemoteTranscriptMirror::new(state_dir.to_path_buf()));
    build_remote_providers_with_shared_mirror(
        nodes,
        state_dir,
        shared_mirror,
        transcript_index,
        sse_activity,
    )
}

pub fn build_remote_providers_with_shared_mirror(
    nodes: &[NodeConfig],
    state_dir: &Path,
    shared_mirror: Arc<RemoteTranscriptMirror>,
    transcript_index: Arc<TranscriptIndexCache>,
    sse_activity: Option<SseActivityHandle>,
) -> HashMap<HostId, Arc<dyn NodeProvider>> {
    let mut map: HashMap<HostId, Arc<dyn NodeProvider>> = HashMap::new();
    for cfg in nodes {
        if let Some((host_id, provider)) = build_single_remote_provider(
            cfg,
            state_dir,
            shared_mirror.clone(),
            transcript_index.clone(),
            sse_activity.clone(),
        ) {
            map.insert(host_id, provider);
        }
    }
    map
}

// ---------------------------------------------------------------------------
// Remote SSH Discovery State, V2 Compound Script & Remote-Clock Isolation
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub(crate) struct SshTailCacheEntry {
    pub(crate) history_size: u32,
    pub(crate) cursor_x: u32,
    pub(crate) cursor_y: u32,
    pub(crate) in_mode: bool,
    pub(crate) current_command: String,
    pub(crate) agent_pid: Option<u32>,
    pub(crate) tail: String,
}

#[derive(Debug, Clone)]
pub(crate) struct SshPaneWatch {
    pub(crate) last_hash: u64,
    pub(crate) stable_ticks: u32,
    pub(crate) state: SessionState,
    pub(crate) state_since_ms: u64,
    pub(crate) last_event_ms: u64,
    pub(crate) last_error: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct SshSpawnedPaneMeta {
    pub(crate) remote_spawned_at_ms: u64,
    pub(crate) hub_spawned_at_ms: u64,
    pub(crate) agent: AgentKind,
    pub(crate) cwd: String,
    pub(crate) git_root: Option<String>,
    pub(crate) tmux_target: String,
    pub(crate) tmux_label: String,
    pub(crate) model: Option<String>,
    pub(crate) effort: Option<String>,
    pub(crate) service_tier: Option<String>,
    pub(crate) agy_orchestrator: Option<starfane_proto::AgyOrchestratorConfig>,
}

#[derive(Debug, Clone)]
pub(crate) struct ResolvedRemoteTranscript {
    pub(crate) path: String,
    pub(crate) external_id: Option<String>,
    pub(crate) authoritative: bool,
    /// Non-`None` when bound via Codex live bottom status-bar title (`extract_codex_status_title`).
    /// Used to detect interactive `/resume` thread switches or `/new` blank prompts on later ticks.
    pub(crate) title_hint: Option<String>,
    pub(crate) last_stat: Option<RemoteFileStat>,
    pub(crate) metrics: Option<SessionMetrics>,
    pub(crate) model: Option<String>,
    pub(crate) effort: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct RemoteSessionLookup {
    pub(crate) agent: AgentKind,
    pub(crate) remote_path: String,
    pub(crate) latest_stat: Option<RemoteFileStat>,
    pub(crate) metrics: Option<SessionMetrics>,
}

#[derive(Debug, Clone)]
struct RemoteClaudePidInfo {
    pid: u32,
    session_id: String,
    cwd: Option<String>,
    started_at_ms: Option<u64>,
    file_mtime_ms: Option<u64>,
}

#[derive(Debug, Clone)]
struct RemoteCodexThreadRow {
    id: String,
    rollout_path: String,
    cwd: String,
    name: Option<String>,
    #[allow(dead_code)]
    created_at: i64,
    #[allow(dead_code)]
    updated_at: i64,
}

#[derive(Debug, Clone)]
struct RemoteCodexRolloutCandidate {
    id: String,
    cwd: String,
    timestamp_ms: Option<u64>,
    path: String,
    stat: RemoteFileStat,
}

#[derive(Debug, Clone)]
struct RemoteAgyRootRow {
    conversation_id: String,
    workspace_uris: String,
    status: String,
    last_modified_time: String,
    last_user_input_time: String,
    step_count: i64,
}

#[derive(Debug, Clone)]
struct RemoteAgyChildRow {
    conversation_id: String,
    parent_conversation_id: String,
    agent_name: String,
    status: String,
    killed: i64,
    last_modified_time: String,
    not_fully_idle: i64,
}

#[derive(Debug, Default)]
pub(crate) struct SshDiscoveryState {
    pub(crate) remote_home: Option<String>,
    pub(crate) available_agents: Vec<AgentKind>,
    /// Monotonic discovery tick counter used to stagger active-pane verification captures.
    pub(crate) discover_tick: u64,
    /// OS process birth timestamps strictly in the **Remote Host Clock Domain** (`remote_now_ms - etime`).
    pid_birth_remote_ms: HashMap<u32, u64>,
    /// Cached AGY presence locks keyed by live remote `pid -> (birth_remote_s, lock_uuids)` so
    /// macOS `lsof -p` runs once per AGY process lifetime (invalidated on PID death or birth skew).
    resolved_agy_locks: HashMap<u32, (u64, Vec<String>)>,
    pub(crate) pane_agent_pid: HashMap<PaneId, u32>,
    pub(crate) pane_agent: HashMap<PaneId, AgentKind>,
    pub(crate) pane_first_seen_remote_ms: HashMap<PaneId, u64>,
    pub(crate) pane_birth_remote_ms: HashMap<PaneId, u64>,
    pub(crate) spawned_panes: HashMap<PaneId, SshSpawnedPaneMeta>,
    pub(crate) tail_cache: HashMap<PaneId, SshTailCacheEntry>,
    pub(crate) pane_watch: HashMap<PaneId, SshPaneWatch>,
    pub(crate) resolved_by_pane: HashMap<PaneId, ResolvedRemoteTranscript>,
    /// Lookup from unqualified remote `SessionId` (`tmux-%N`, subagent conv id, etc.) -> remote transcript info.
    pub(crate) session_lookup: HashMap<SessionId, RemoteSessionLookup>,
    /// Cached remote SQLite DB signatures & rows to skip re-running `sqlite3` on unchanged DBs.
    pub(crate) agy_db_sig: Option<String>,
    agy_roots: Vec<RemoteAgyRootRow>,
    agy_children: Vec<RemoteAgyChildRow>,
    pub(crate) codex_db_sig: Option<String>,
    codex_threads: Vec<RemoteCodexThreadRow>,
    /// Brief tombstone set populated on `close_pane` so an in-flight `sync` cannot re-insert a closed pane.
    pub(crate) recently_closed_panes: HashMap<PaneId, u64>,
    /// Latest stat map from `__SF_SEC_TR_STATS__`.
    pub(crate) latest_tr_stats: HashMap<String, RemoteFileStat>,
    /// Latest complete session snapshot for fast targeted `sync_dirty_panes` patching.
    pub(crate) last_sessions: Vec<SessionRecord>,
    /// Fingerprinted metadata cache for remote `$HOME/.dsh/sessions/*/*/session.v4.jsonl.zstd`.
    pub(crate) dsh_desktop_cache: RemoteDshDesktopCache,
    /// Last emitted transcript watermark per qualified session id (for `DaemonEvent::Output` deltas).
    pub(crate) last_emitted_watermarks: HashMap<SessionId, TranscriptWatermark>,
    /// Last emitted live-tail content hash per local pane id (for `DaemonEvent::Output` `live_tail` updates).
    pub(crate) last_emitted_tail_hash: HashMap<PaneId, u64>,
    /// Last hub timestamp (`now_hub`) at which a full `.zstd` archive was mirrored over SSH per remote path.
    pub(crate) last_zstd_mirror_ms: HashMap<String, u64>,
}

type RemoteDshDesktopCache = HashMap<
    String,
    (
        RemoteFileStat,
        Option<crate::core::discover::DshDesktopMeta>,
    ),
>;

struct ResolvedRemoteDshArchive {
    dsh_sid: String,
    remote_path: String,
    stat_opt: Option<RemoteFileStat>,
    meta: crate::core::discover::DshDesktopMeta,
}

fn pane_numeric_id(pane: &PaneId) -> u64 {
    pane.as_str()
        .strip_prefix('%')
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0)
}

impl SshDiscoveryState {
    /// Evict per-pane discovery/tail caches without inserting a close tombstone (for live suspend/wake).
    pub(crate) fn clear_pane_cache(&mut self, local_pane: &PaneId) {
        self.pane_agent_pid.remove(local_pane);
        self.pane_agent.remove(local_pane);
        self.pane_first_seen_remote_ms.remove(local_pane);
        self.pane_birth_remote_ms.remove(local_pane);
        self.spawned_panes.remove(local_pane);
        self.tail_cache.remove(local_pane);
        self.pane_watch.remove(local_pane);
        self.resolved_by_pane.remove(local_pane);
        self.last_emitted_tail_hash.remove(local_pane);
        self.recently_closed_panes.remove(local_pane);
        let leg = legacy_session_id(local_pane);
        self.session_lookup.remove(&leg);
        let pane_suffix = format!(":{}", local_pane.as_str());
        let leg_suffix = format!(":{}", leg.as_str());
        let mut evicted_sids: HashSet<SessionId> = HashSet::new();
        for s in &self.last_sessions {
            if s.pane
                .as_ref()
                .is_some_and(|p| p.as_str().ends_with(&pane_suffix))
                || s.session_id == leg
                || s.session_id.as_str().ends_with(&leg_suffix)
            {
                evicted_sids.insert(s.session_id.clone());
            }
        }
        for s in &self.last_sessions {
            if s.parent_session_id
                .as_ref()
                .is_some_and(|p| evicted_sids.contains(p))
            {
                evicted_sids.insert(s.session_id.clone());
            }
        }
        self.last_emitted_watermarks.retain(|sid, _| {
            !evicted_sids.contains(sid) && sid != &leg && !sid.as_str().ends_with(&leg_suffix)
        });
        self.last_sessions
            .retain(|s| !evicted_sids.contains(&s.session_id));
    }

    pub(crate) fn evict_pane(&mut self, local_pane: &PaneId, now_hub_ms: u64) {
        self.clear_pane_cache(local_pane);
        self.recently_closed_panes
            .insert(local_pane.clone(), now_hub_ms);
    }

    /// Return pane tail fingerprints that may skip `tmux capture-pane` on this tick:
    /// - `Idle` / `Ended` panes with unchanged `(history_size, cursor_x, cursor_y, in_mode, cmd, agent_pid)`
    ///   never suffer a synchronized `TAIL_CACHE_MAX_TICKS` expiry cliff (**0 captures when idle**).
    /// - Active (`Working`/`Starting`/`Needs*`) panes stagger verification via
    ///   `(pane_num + discover_tick) % 4 == 0` so at most 1/4 verify on any given tick.
    pub(crate) fn cached_tail_fingerprints(&self, tick: u64) -> Vec<String> {
        self.tail_cache
            .iter()
            .filter(|(pane, entry)| {
                // If agent_pid changed since cache entry, never treat as cached.
                if self.pane_agent_pid.get(*pane).copied() != entry.agent_pid {
                    return false;
                }
                let is_active = self.pane_watch.get(*pane).is_some_and(|w| {
                    matches!(
                        w.state,
                        SessionState::Working
                            | SessionState::Starting
                            | SessionState::NeedsPermission
                            | SessionState::NeedsInput
                    )
                });
                // Active DSH bridge panes render in-place spinner frames and mid-turn `[thought]`
                // chunks without incrementing tmux `history_size` until the visible viewport fills;
                // never stagger/skip active DSH captures across 4 ticks.
                if is_active && self.pane_agent.get(*pane) == Some(&AgentKind::Dsh) {
                    return false;
                }
                !(is_active && (pane_numeric_id(pane).wrapping_add(tick)) % 4 == 0)
            })
            .map(|(pane, e)| {
                format!(
                    "{}|{}|{}|{}|{}|{}",
                    pane.as_str(),
                    e.history_size,
                    e.cursor_x,
                    e.cursor_y,
                    u8::from(e.in_mode),
                    e.current_command
                )
            })
            .collect()
    }

    /// Already-resolved live AGY `(pid, birth_remote_s)` pairs so `lsof -p` runs once per AGY PID.
    pub(crate) fn resolved_agy_pid_births(&self) -> Vec<(u32, u64)> {
        let mut out: Vec<(u32, u64)> = self
            .resolved_agy_locks
            .iter()
            .filter(|(_, (_, locks))| !locks.is_empty())
            .map(|(&pid, &(birth_s, _))| (pid, birth_s))
            .collect();
        out.sort_unstable();
        out
    }

    /// Panes that should still be tail-captured even if `include_shell_panes == false`
    /// (e.g. freshly spawned panes within startup grace).
    pub(crate) fn force_capture_panes(&self, now_hub_ms: u64) -> Vec<String> {
        self.spawned_panes
            .iter()
            .filter(|(_, m)| now_hub_ms.saturating_sub(m.hub_spawned_at_ms) < LEGACY_SPAWN_GRACE_MS)
            .map(|(p, _)| p.as_str().to_string())
            .collect()
    }

    /// Select up to `SSH_HOT_CURSOR_MAX` (6) active/`Working` sessions' `(remote_path, ino, synced_offset)`
    /// for inline `<= 64 KiB` hot delta delivery inside `compound_discover_script_v3`.
    pub(crate) fn hot_transcript_cursors(
        &self,
        host_id: &HostId,
        mirror: &RemoteTranscriptMirror,
    ) -> Vec<(String, u64, u64)> {
        let mut ranked: Vec<(u8, u64, String, u64, u64)> = Vec::new();
        for (pane, res) in &self.resolved_by_pane {
            let Some(&agent) = self.pane_agent.get(pane) else {
                continue;
            };
            if agent.is_shell() || res.path.ends_with(".zstd") || res.path.ends_with(".zst") {
                continue;
            }
            let Some((ino, synced_off)) =
                mirror.cached_sync_cursor(host_id.as_str(), agent, &res.path)
            else {
                continue;
            };
            if ino == 0 {
                continue;
            }
            let (priority, last_ms) = match self.pane_watch.get(pane) {
                Some(w) if w.state == SessionState::Working => (3, w.last_event_ms),
                Some(w)
                    if matches!(
                        w.state,
                        SessionState::Starting
                            | SessionState::NeedsPermission
                            | SessionState::NeedsInput
                    ) =>
                {
                    (2, w.last_event_ms)
                }
                Some(w) => (1, w.last_event_ms),
                None => (0, 0),
            };
            ranked.push((priority, last_ms, res.path.clone(), ino, synced_off));
        }
        ranked.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
        let mut seen = HashSet::new();
        let mut out = Vec::with_capacity(SSH_HOT_CURSOR_MAX);
        for (_, _, path, ino, off) in ranked {
            if seen.insert(path.clone()) {
                out.push((path, ino, off));
                if out.len() >= SSH_HOT_CURSOR_MAX {
                    break;
                }
            }
        }
        out
    }

    fn has_active_session(&self) -> bool {
        self.pane_watch.values().any(|w| {
            matches!(
                w.state,
                SessionState::Working
                    | SessionState::Starting
                    | SessionState::NeedsPermission
                    | SessionState::NeedsInput
            )
        })
    }

    pub(crate) fn known_transcript_paths(&self) -> Vec<String> {
        let mut seen = HashSet::new();
        let mut paths = Vec::new();
        for r in self.resolved_by_pane.values() {
            if seen.insert(r.path.clone()) {
                paths.push(r.path.clone());
            }
        }
        for l in self.session_lookup.values() {
            if seen.insert(l.remote_path.clone()) {
                paths.push(l.remote_path.clone());
            }
        }
        paths
    }
}

#[derive(Debug, Default)]
pub(crate) struct StagedFileCache {
    entries: HashMap<(String, u64, u64), String>,
    order: VecDeque<(String, u64, u64)>,
}

impl StagedFileCache {
    pub(crate) fn get(&self, key: &(String, u64, u64)) -> Option<&str> {
        self.entries.get(key).map(String::as_str)
    }

    pub(crate) fn insert(&mut self, key: (String, u64, u64), remote_path: String) {
        if let Some(slot) = self.entries.get_mut(&key) {
            *slot = remote_path;
            return;
        }
        while self.entries.len() >= MAX_STAGED_CACHE_ENTRIES {
            if let Some(old) = self.order.pop_front() {
                self.entries.remove(&old);
            } else {
                break;
            }
        }
        self.order.push_back(key.clone());
        self.entries.insert(key, remote_path);
    }
}

/// Inline `<= 64 KiB` transcript delta piggybacked inside `compound_discover_script_v3` or
/// `sync_dirty_panes` (`__SF_HOT_DELTA__`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InlineHotDelta {
    pub stat: RemoteFileStat,
    pub base_offset: u64,
    pub bytes: Vec<u8>,
}

/// Raw per-session Zellij discovery payload emitted in `__SF_SEC_ZELLIJ__`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParsedZellijSessionData {
    pub session_name: String,
    pub tabs_json: String,
    pub panes_json: String,
    pub clients_text: String,
}

/// Parsed structured output of `compound_discover_script_v2` / `compound_discover_script_v3`.
#[derive(Debug, Default)]
pub struct ParsedSshDiscoveryV2 {
    pub remote_now_ms: u64,
    pub remote_home: String,
    pub available_agents: Vec<AgentKind>,
    pub panes: Vec<PaneInfo>,
    pub ps_for_classify: String,
    pub pid_birth_remote_ms: HashMap<u32, u64>,
    pub live_remote_pids: HashSet<u32>,
    pub captured_tails: HashMap<PaneId, String>,
    claude_sessions: Vec<RemoteClaudePidInfo>,
    agy_locks_by_pid: HashMap<u32, Vec<String>>,
    agy_db_sig: Option<String>,
    agy_roots: Option<Vec<RemoteAgyRootRow>>,
    agy_children: Option<Vec<RemoteAgyChildRow>>,
    codex_resume_paths: HashMap<String, String>,
    codex_db_sig: Option<String>,
    codex_threads: Option<Vec<RemoteCodexThreadRow>>,
    codex_rollouts: Vec<RemoteCodexRolloutCandidate>,
    pub dsh_zstd_paths: Vec<String>,
    pub tr_stats: HashMap<String, RemoteFileStat>,
    pub hot_deltas: HashMap<String, InlineHotDelta>,
    pub zellij_sessions: Vec<ParsedZellijSessionData>,
    pub zellij_panes: Vec<PaneInfo>,
    pub zellij_clients: Vec<ClientInfo>,
}

/// Parse `LC_ALL=C ps -eo pid=,ppid=,etime=,args=` into:
/// 1. `pid ppid args` text compatible with `starfane_tmux::classify_panes_with_git_lookup`,
/// 2. `pid -> birth_remote_ms` computed strictly in the remote host clock domain,
/// 3. full set of live remote PIDs for dead-PID pruning.
fn parse_ps_with_etime(
    ps_raw: &str,
    remote_now_ms: u64,
) -> (String, HashMap<u32, u64>, HashSet<u32>) {
    let mut normalized = String::with_capacity(ps_raw.len());
    let mut births = HashMap::new();
    let mut live_pids = HashSet::new();
    for line in ps_raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let Some(pid) = parts.next().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        let Some(ppid) = parts.next().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        let Some(tok3) = parts.next() else {
            continue;
        };
        live_pids.insert(pid);
        if let Some(etime_secs) = parse_ps_etime_secs(tok3) {
            if remote_now_ms > 0 {
                births.insert(
                    pid,
                    remote_now_ms.saturating_sub(etime_secs.saturating_mul(1_000)),
                );
            }
            let args = after_n_tokens(trimmed, 3);
            if !args.is_empty() {
                normalized.push_str(&format!("{pid} {ppid} {args}\n"));
            }
        } else {
            // Backward-compatible fallback if a synthetic line omitted `etime`.
            let args = after_n_tokens(trimmed, 2);
            if !args.is_empty() {
                normalized.push_str(&format!("{pid} {ppid} {args}\n"));
            }
        }
    }
    (normalized, births, live_pids)
}

fn after_n_tokens(s: &str, n: usize) -> &str {
    let mut idx = 0;
    let bytes = s.as_bytes();
    for _ in 0..n {
        while idx < bytes.len() && bytes[idx].is_ascii_whitespace() {
            idx += 1;
        }
        while idx < bytes.len() && !bytes[idx].is_ascii_whitespace() {
            idx += 1;
        }
    }
    while idx < bytes.len() && bytes[idx].is_ascii_whitespace() {
        idx += 1;
    }
    &s[idx..]
}

fn split_marker_line_first<'a>(src: &'a str, marker: &str) -> Option<(&'a str, &'a str)> {
    let needle = format!("\n{marker}\n");
    if let Some(rest) = src.strip_prefix(&format!("{marker}\n")) {
        return Some(("", rest));
    }
    if let Some((before, after)) = src.split_once(&needle) {
        return Some((before, after));
    }
    let tail_needle = format!("\n{marker}");
    if let Some(before) = src.strip_suffix(&tail_needle) {
        return Some((before, ""));
    }
    None
}

fn split_marker_line_last<'a>(src: &'a str, marker: &str) -> Option<(&'a str, &'a str)> {
    let needle = format!("\n{marker}\n");
    if let Some((before, after)) = src.rsplit_once(&needle) {
        return Some((before, after));
    }
    let tail_needle = format!("\n{marker}");
    if let Some(before) = src.strip_suffix(&tail_needle) {
        return Some((before, ""));
    }
    if let Some(rest) = src.strip_prefix(&format!("{marker}\n")) {
        return Some(("", rest));
    }
    None
}

fn parse_stat_and_path(line: &str) -> Option<(RemoteFileStat, String)> {
    let (stat, path) = parse_sf_stat_line(line)?;
    Some((stat, path.to_string()))
}

fn extract_presence_lock_uuid(path: &str) -> Option<String> {
    let p = path.trim();
    if !p.contains("/presence/") || !p.ends_with(".lock") {
        return None;
    }
    let stem = Path::new(p).file_stem()?.to_str()?;
    if stem.len() >= 16
        && stem
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        Some(stem.to_string())
    } else {
        None
    }
}

/// Parse all 6 deterministic sections of `compound_discover_script_v2`.
///
/// Uses forward splitting for `META -> PANES -> PS -> TAILS` and reverse (`rsplit_once`)
/// splitting for `TR_STATS` and `RESOLVE` so terminal tail captures containing literal marker
/// strings can never corrupt section boundaries.
pub fn parse_ssh_compound_v2_output(
    stdout: &str,
    fallback_now_ms: u64,
) -> Result<ParsedSshDiscoveryV2, String> {
    let clean = stdout.replace("\r\n", "\n");
    let (_, after_meta) = split_marker_line_first(&clean, SEC_META)
        .ok_or_else(|| "missing __SF_SEC_META__ marker".to_string())?;
    let (meta_sec, after_panes) = split_marker_line_first(after_meta, SEC_PANES)
        .ok_or_else(|| "missing __SF_SEC_PANES__ marker".to_string())?;
    let (panes_sec, after_ps) = split_marker_line_first(after_panes, SEC_PS)
        .ok_or_else(|| "missing __SF_SEC_PS__ marker".to_string())?;
    let (ps_sec, after_tails) = split_marker_line_first(after_ps, SEC_TAILS)
        .ok_or_else(|| "missing __SF_SEC_TAILS__ marker".to_string())?;
    let (before_tr_stats, tr_stats_sec) = split_marker_line_last(after_tails, SEC_TR_STATS)
        .ok_or_else(|| "missing __SF_SEC_TR_STATS__ marker".to_string())?;
    let (tails_sec, resolve_sec) = split_marker_line_last(before_tr_stats, SEC_RESOLVE)
        .ok_or_else(|| "missing __SF_SEC_RESOLVE__ marker".to_string())?;

    let mut out = ParsedSshDiscoveryV2::default();
    let mut remote_now_s: Option<u64> = None;
    for line in meta_sec.lines() {
        let t = line.trim();
        if let Some(v) = t.strip_prefix("REMOTE_NOW_S=") {
            if let Ok(sec) = v.trim().parse::<u64>() {
                if sec > 0 {
                    remote_now_s = Some(sec);
                }
            }
        } else if let Some(v) = t.strip_prefix("REMOTE_HOME=") {
            out.remote_home = v.trim().to_string();
        } else if let Some(v) = t.strip_prefix("AVAIL_AGENTS=") {
            for tok in v.split(',') {
                if let Some(ag) = AgentKind::parse(tok.trim()) {
                    if !ag.is_shell() && !out.available_agents.contains(&ag) {
                        out.available_agents.push(ag);
                    }
                }
            }
        }
    }
    out.remote_now_ms = remote_now_s
        .map(|s| s.saturating_mul(1_000))
        .unwrap_or(fallback_now_ms);

    out.panes = parse_panes(panes_sec).map_err(|e| e.to_string())?;
    let (ps_norm, pid_births, live_pids) = parse_ps_with_etime(ps_sec, out.remote_now_ms);
    out.ps_for_classify = ps_norm;
    out.pid_birth_remote_ms = pid_births;
    out.live_remote_pids = live_pids;

    // Parse captured pane tails (`__SF_TAIL_BEGIN__ %N` .. `__SF_TAIL_END__ %N`).
    let mut cur_pane: Option<PaneId> = None;
    let mut cur_buf = String::new();
    for line in tails_sec.lines() {
        if let Some(pid_raw) = line.strip_prefix("__SF_TAIL_BEGIN__ ") {
            cur_pane = Some(PaneId::new(pid_raw.trim()));
            cur_buf.clear();
        } else if let Some(pid_raw) = line.strip_prefix("__SF_TAIL_END__ ") {
            if let Some(p) = cur_pane.take() {
                if p.as_str() == pid_raw.trim() {
                    out.captured_tails
                        .insert(p, trim_and_cap_tail(&cur_buf, 64, MAX_CAPTURE_BYTES));
                }
            }
            cur_buf.clear();
        } else if cur_pane.is_some() {
            if !cur_buf.is_empty() {
                cur_buf.push('\n');
            }
            cur_buf.push_str(line);
        }
    }

    // Parse `__SF_SEC_RESOLVE__`.
    parse_resolve_section(resolve_sec, &mut out);

    // Optional `__SF_SEC_ZELLIJ__` trailing section (emitted by `compound_discover_script_v3`).
    let (tr_and_hot_sec, zellij_sec) = match split_marker_line_last(tr_stats_sec, SEC_ZELLIJ) {
        Some((before, zj_part)) => (before, zj_part),
        None => (tr_stats_sec, ""),
    };

    // Optional `__SF_SEC_HOT_DELTAS__` section (emitted by `compound_discover_script_v3`).
    let (real_tr_stats_sec, hot_deltas_sec) =
        match split_marker_line_last(tr_and_hot_sec, SEC_HOT_DELTAS) {
            Some((stats_part, deltas_part)) => (stats_part, deltas_part),
            None => (tr_and_hot_sec, ""),
        };

    // Parse `__SF_SEC_TR_STATS__`.
    for line in real_tr_stats_sec.lines() {
        if let Some((stat, path)) = parse_stat_and_path(line) {
            out.tr_stats.insert(path, stat);
        }
    }

    // Parse `__SF_SEC_HOT_DELTAS__` (`__SF_HOT_DELTA__ <ino> <size> <mtime_s> <base_off> <delta_len> <path>\n<b64>`).
    parse_hot_deltas_section(hot_deltas_sec, &mut out.hot_deltas);

    // Parse `__SF_SEC_ZELLIJ__`.
    if !zellij_sec.trim().is_empty() {
        parse_zellij_section(zellij_sec, &mut out);
        let (zj_panes, zj_clients) = parse_zellij_sessions_into_panes_and_clients(
            &out.zellij_sessions,
            out.remote_now_ms / 1_000,
        );
        out.zellij_panes = zj_panes;
        out.zellij_clients = zj_clients;
    }

    Ok(out)
}

/// Alias entry point for parsing `compound_discover_script_v3` output (superset of v2).
pub fn parse_ssh_compound_v3_output(
    stdout: &str,
    fallback_now_ms: u64,
) -> Result<ParsedSshDiscoveryV2, String> {
    parse_ssh_compound_v2_output(stdout, fallback_now_ms)
}

fn extract_zellij_pane_tab_map_from_json(raw: &str) -> Option<HashMap<String, String>> {
    if raw.trim().is_empty() {
        return None;
    }
    let items = serde_json::from_str::<Vec<Value>>(raw).ok()?;
    let mut map = HashMap::with_capacity(items.len());
    for item in items {
        if let (Some(id), Some(tab_id)) = (
            item.get("id").and_then(Value::as_u64),
            item.get("tab_id").and_then(Value::as_u64),
        ) {
            let is_plugin = item
                .get("is_plugin")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let prefix = if is_plugin { "plugin" } else { "terminal" };
            map.insert(format!("{prefix}_{id}"), format!("tab_{tab_id}"));
        }
    }
    Some(map)
}

pub(crate) fn parse_zellij_sessions_into_panes_and_clients(
    sessions: &[ParsedZellijSessionData],
    now_s: u64,
) -> (Vec<PaneInfo>, Vec<ClientInfo>) {
    let mut panes = Vec::new();
    let mut clients = Vec::new();
    for sess in sessions {
        if sess.session_name.is_empty() {
            continue;
        }
        let tabs = parse_zellij_tabs_json(&sess.tabs_json).unwrap_or_default();
        let pane_to_tab = extract_zellij_pane_tab_map_from_json(&sess.panes_json);
        let sess_clients = parse_zellij_clients_text(
            &sess.session_name,
            &sess.clients_text,
            now_s,
            pane_to_tab.as_ref(),
        );
        let attached_count = sess_clients.len() as u32;
        clients.extend(sess_clients);
        if let Ok(mut parsed_panes) =
            parse_zellij_panes_json(&sess.session_name, &sess.panes_json, &tabs, attached_count)
        {
            panes.append(&mut parsed_panes);
        }
    }
    (panes, clients)
}

fn parse_zellij_section(sec: &str, out: &mut ParsedSshDiscoveryV2) {
    let mut sess_idx: HashMap<String, usize> = HashMap::new();
    let mut ensure_sess = |sessions: &mut Vec<ParsedZellijSessionData>, name: &str| -> usize {
        if let Some(&idx) = sess_idx.get(name) {
            return idx;
        }
        let idx = sessions.len();
        sessions.push(ParsedZellijSessionData {
            session_name: name.to_string(),
            ..Default::default()
        });
        sess_idx.insert(name.to_string(), idx);
        idx
    };

    let mut cur_tail_pane: Option<PaneId> = None;
    let mut cur_tail_buf = String::new();
    for line in sec.lines() {
        if let Some(pid_raw) = line.strip_prefix("__SF_TAIL_BEGIN__ ") {
            let trimmed = pid_raw.trim();
            if is_zellij_pane_id(trimmed) {
                cur_tail_pane = Some(PaneId::new(trimmed));
                cur_tail_buf.clear();
            }
            continue;
        }
        if let Some(pid_raw) = line.strip_prefix("__SF_TAIL_END__ ") {
            if let Some(p) = cur_tail_pane.take() {
                if p.as_str() == pid_raw.trim() {
                    out.captured_tails
                        .insert(p, trim_and_cap_tail(&cur_tail_buf, 36, MAX_CAPTURE_BYTES));
                }
            }
            cur_tail_buf.clear();
            continue;
        }
        if cur_tail_pane.is_some() {
            if !cur_tail_buf.is_empty() {
                cur_tail_buf.push('\n');
            }
            cur_tail_buf.push_str(line);
            continue;
        }

        if let Some(name) = line.strip_prefix("ZJ_SESS:") {
            let clean = name.trim();
            if !clean.is_empty() {
                ensure_sess(&mut out.zellij_sessions, clean);
            }
        } else if let Some(rest) = line.strip_prefix("ZJ_TABS:") {
            if let Some((sess, json)) = rest.split_once('\t') {
                let clean = sess.trim();
                if !clean.is_empty() {
                    let idx = ensure_sess(&mut out.zellij_sessions, clean);
                    out.zellij_sessions[idx].tabs_json = json.trim().to_string();
                }
            }
        } else if let Some(rest) = line.strip_prefix("ZJ_PANES:") {
            if let Some((sess, json)) = rest.split_once('\t') {
                let clean = sess.trim();
                if !clean.is_empty() {
                    let idx = ensure_sess(&mut out.zellij_sessions, clean);
                    out.zellij_sessions[idx].panes_json = json.trim().to_string();
                }
            }
        } else if let Some(rest) = line.strip_prefix("ZJ_CLIENTS:") {
            if let Some((sess, b64)) = rest.split_once('\t') {
                let clean = sess.trim();
                if !clean.is_empty() {
                    let idx = ensure_sess(&mut out.zellij_sessions, clean);
                    if let Ok(bytes) = decode_base64(b64.trim()) {
                        out.zellij_sessions[idx].clients_text =
                            String::from_utf8_lossy(&bytes).into_owned();
                    }
                }
            }
        } else if let Some(rest) = line.strip_prefix("ZJ_TAIL:") {
            if let Some((pane_raw, b64)) = rest.split_once('\t') {
                let pane_trim = pane_raw.trim();
                if is_zellij_pane_id(pane_trim) {
                    if let Ok(bytes) = decode_base64(b64.trim()) {
                        let txt = String::from_utf8_lossy(&bytes);
                        out.captured_tails.insert(
                            PaneId::new(pane_trim),
                            trim_and_cap_tail(&txt, 36, MAX_CAPTURE_BYTES),
                        );
                    }
                }
            }
        }
    }
}

fn parse_hot_deltas_section(sec: &str, out: &mut HashMap<String, InlineHotDelta>) {
    let lines: Vec<&str> = sec.lines().collect();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        if let Some(rest) = line.strip_prefix("__SF_HOT_DELTA__ ") {
            let b64_line = lines.get(i + 1).copied().unwrap_or("").trim();
            i += 2;
            let trimmed = rest.trim();
            let mut cols = trimmed.split_whitespace();
            let (Some(ino_s), Some(size_s), Some(mt_s), Some(off_s), Some(dlen_s)) = (
                cols.next(),
                cols.next(),
                cols.next(),
                cols.next(),
                cols.next(),
            ) else {
                continue;
            };
            let path = after_n_tokens(trimmed, 5).trim();
            if path.is_empty() {
                continue;
            }
            let (Ok(ino), Ok(size), Ok(mtime_s), Ok(base_offset), Ok(delta_len)) = (
                ino_s.parse::<u64>(),
                size_s.parse::<u64>(),
                mt_s.parse::<i64>(),
                off_s.parse::<u64>(),
                dlen_s.parse::<usize>(),
            ) else {
                continue;
            };
            if delta_len == 0 || delta_len > MAX_INLINE_DELTA_BYTES {
                continue;
            }
            if let Ok(bytes) = decode_base64(b64_line) {
                if bytes.len() == delta_len {
                    out.insert(
                        path.to_string(),
                        InlineHotDelta {
                            stat: RemoteFileStat { ino, size, mtime_s },
                            base_offset,
                            bytes,
                        },
                    );
                }
            }
            continue;
        }
        i += 1;
    }
}

fn parse_resolve_section(sec: &str, out: &mut ParsedSshDiscoveryV2) {
    let lines: Vec<&str> = sec.lines().collect();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        if let Some(rest) = line.strip_prefix("CLAUDE_SESS ") {
            let mut cols = rest.split_whitespace();
            let pid_opt = cols.next().and_then(|s| s.parse::<u32>().ok());
            let _ino = cols.next();
            let _sz = cols.next();
            let mtime_s = cols.next().and_then(|s| s.parse::<i64>().ok());
            let json_line = lines.get(i + 1).copied().unwrap_or("");
            i += 2;
            if let Some(pid) = pid_opt {
                if let Ok(v) = serde_json::from_str::<Value>(json_line.trim()) {
                    let rec_pid_ok = v
                        .get("pid")
                        .and_then(Value::as_u64)
                        .is_none_or(|rp| rp == u64::from(pid));
                    if rec_pid_ok {
                        if let Some(sid) = v
                            .get("sessionId")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty() && !s.contains('/') && !s.contains(".."))
                        {
                            let cwd = v
                                .get("cwd")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(str::to_string);
                            let started_at_ms = v
                                .get("startedAt")
                                .and_then(Value::as_i64)
                                .and_then(epoch_i64_to_ms);
                            let file_mtime_ms = mtime_s.and_then(epoch_i64_to_ms);
                            out.claude_sessions.push(RemoteClaudePidInfo {
                                pid,
                                session_id: sid.to_string(),
                                cwd,
                                started_at_ms,
                                file_mtime_ms,
                            });
                        }
                    }
                }
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix("AGY_LOCK ") {
            let mut cols = rest.split_whitespace();
            if let Some(pid) = cols.next().and_then(|s| s.parse::<u32>().ok()) {
                let path = after_n_tokens(rest.trim(), 1);
                if let Some(uuid) = extract_presence_lock_uuid(path) {
                    let entry = out.agy_locks_by_pid.entry(pid).or_default();
                    if !entry.iter().any(|x| x == &uuid) {
                        entry.push(uuid);
                    }
                }
            }
            i += 1;
            continue;
        }
        if line.trim() == "AGY_LSOF_BEGIN" {
            let mut block = String::new();
            i += 1;
            while i < lines.len() && lines[i].trim() != "AGY_LSOF_END" {
                block.push_str(lines[i]);
                block.push('\n');
                i += 1;
            }
            let parsed = parse_lsof_agy_presence_all(&block);
            for (pid, cids) in parsed {
                let entry = out.agy_locks_by_pid.entry(pid).or_default();
                for c in cids {
                    if !entry.iter().any(|x| x == &c) {
                        entry.push(c);
                    }
                }
            }
            i += 1;
            continue;
        }
        if let Some(sig) = line.strip_prefix("AGY_DB_SIG ") {
            let s = sig.trim();
            if !s.is_empty() {
                out.agy_db_sig = Some(s.to_string());
            }
            i += 1;
            continue;
        }
        if line.trim() == "AGY_DB_ROOTS_BEGIN" {
            let mut rows = Vec::new();
            i += 1;
            while i < lines.len() && lines[i].trim() != "AGY_DB_ROOTS_END" {
                let raw = lines[i];
                if !raw.trim().is_empty() {
                    let parts: Vec<&str> = raw.split(starfane_tmux::FIELD_SEP).collect();
                    if parts.len() >= 6 {
                        let cid = parts[0].trim();
                        if !cid.is_empty() && !cid.contains('/') && !cid.contains("..") {
                            rows.push(RemoteAgyRootRow {
                                conversation_id: cid.to_string(),
                                workspace_uris: parts[1].to_string(),
                                status: parts[2].trim().to_string(),
                                last_modified_time: parts[3].trim().to_string(),
                                last_user_input_time: parts[4].trim().to_string(),
                                step_count: parts[5].trim().parse::<i64>().unwrap_or(0),
                            });
                        }
                    }
                }
                i += 1;
            }
            out.agy_roots = Some(rows);
            i += 1;
            continue;
        }
        if line.trim() == "AGY_DB_CHILDREN_BEGIN" {
            let mut rows = Vec::new();
            i += 1;
            while i < lines.len() && lines[i].trim() != "AGY_DB_CHILDREN_END" {
                let raw = lines[i];
                if !raw.trim().is_empty() {
                    let parts: Vec<&str> = raw.split(starfane_tmux::FIELD_SEP).collect();
                    if parts.len() >= 5 {
                        let cid = parts[0].trim();
                        if !cid.is_empty() && !cid.contains('/') && !cid.contains("..") {
                            rows.push(RemoteAgyChildRow {
                                conversation_id: cid.to_string(),
                                parent_conversation_id: parts[1].trim().to_string(),
                                agent_name: parts[2].trim().to_string(),
                                status: parts[3].trim().to_string(),
                                killed: parts[4].trim().parse::<i64>().unwrap_or(0),
                                last_modified_time: parts
                                    .get(5)
                                    .map(|s| s.trim().to_string())
                                    .unwrap_or_default(),
                                not_fully_idle: parts
                                    .get(6)
                                    .and_then(|s| s.trim().parse::<i64>().ok())
                                    .unwrap_or(0),
                            });
                        }
                    }
                }
                i += 1;
            }
            out.agy_children = Some(rows);
            i += 1;
            continue;
        }
        if let Some(rest) = line.strip_prefix("CODEX_RESUME ") {
            let trimmed = rest.trim();
            if let Some(uuid) = trimmed.split_whitespace().next() {
                let path = after_n_tokens(trimmed, 1).trim();
                if !uuid.is_empty() && !path.is_empty() {
                    out.codex_resume_paths
                        .insert(uuid.to_string(), path.to_string());
                }
            }
            i += 1;
            continue;
        }
        if let Some(sig) = line.strip_prefix("CODEX_DB_SIG ") {
            let s = sig.trim();
            if !s.is_empty() {
                out.codex_db_sig = Some(s.to_string());
            }
            i += 1;
            continue;
        }
        if line.trim() == "CODEX_DB_BEGIN" {
            let mut rows = Vec::new();
            i += 1;
            while i < lines.len() && lines[i].trim() != "CODEX_DB_END" {
                let raw = lines[i];
                if !raw.trim().is_empty() {
                    let parts: Vec<&str> = raw.split(starfane_tmux::FIELD_SEP).collect();
                    if parts.len() >= 6 {
                        let id = parts[0].trim();
                        let rp = parts[1].trim();
                        if !id.is_empty() && !rp.is_empty() {
                            let nm = parts[3].trim();
                            rows.push(RemoteCodexThreadRow {
                                id: id.to_string(),
                                rollout_path: rp.to_string(),
                                cwd: parts[2].trim().to_string(),
                                name: (!nm.is_empty()).then(|| nm.to_string()),
                                created_at: parts[4].trim().parse::<i64>().unwrap_or(0),
                                updated_at: parts[5].trim().parse::<i64>().unwrap_or(0),
                            });
                        }
                    }
                }
                i += 1;
            }
            out.codex_threads = Some(rows);
            i += 1;
            continue;
        }
        if let Some(rest) = line.strip_prefix("CODEX_ROLLOUT ") {
            let hdr_line = lines.get(i + 1).copied().unwrap_or("");
            i += 2;
            if let Some((stat, path)) = parse_stat_and_path(rest) {
                if let Some((cid, cwd, ts_ms)) = parse_codex_session_meta_line(hdr_line) {
                    out.codex_rollouts.push(RemoteCodexRolloutCandidate {
                        id: cid,
                        cwd,
                        timestamp_ms: ts_ms,
                        path,
                        stat,
                    });
                }
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix("DSH_ZSTD ") {
            let p = rest.trim();
            if !p.is_empty() && !out.dsh_zstd_paths.iter().any(|x| x == p) {
                out.dsh_zstd_paths.push(p.to_string());
            }
            i += 1;
            continue;
        }
        i += 1;
    }
}

/// Pure parser for a Codex rollout JSONL line 1 (`session_meta` `{id, timestamp, cwd}`).
fn parse_codex_session_meta_line(line: &str) -> Option<(String, String, Option<u64>)> {
    let trimmed = line.trim();
    if !trimmed.starts_with('{') {
        return None;
    }
    let obj: Value = serde_json::from_str(trimmed).ok()?;
    let payload = obj.get("payload").unwrap_or(&obj);
    let id = payload
        .get("id")
        .or_else(|| obj.get("id"))
        .and_then(Value::as_str)?
        .trim();
    if id.is_empty() || id.contains('/') || id.contains("..") {
        return None;
    }
    let cwd = payload
        .get("cwd")
        .or_else(|| obj.get("cwd"))
        .and_then(Value::as_str)?
        .trim();
    if cwd.is_empty() {
        return None;
    }
    let ts_ms = payload
        .get("timestamp")
        .and_then(Value::as_str)
        .and_then(parse_iso8601_ms)
        .or_else(|| {
            obj.get("timestamp")
                .and_then(Value::as_str)
                .and_then(parse_iso8601_ms)
        });
    Some((id.to_string(), cwd.to_string(), ts_ms))
}

fn same_remote_dir(a: &str, b: &str) -> bool {
    let na = a.trim().trim_end_matches('/');
    let nb = b.trim().trim_end_matches('/');
    !na.is_empty() && !nb.is_empty() && na == nb
}

pub(crate) fn hash_tail(text: &str) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    for line in text.lines() {
        let t = line.trim();
        if t.is_empty() || t.contains("← for agents") || t.contains("? for shortcuts") {
            continue;
        }
        t.hash(&mut h);
        b'\n'.hash(&mut h);
    }
    h.finish()
}

/// Apply heuristic tail-hash state transition (`Idle <-> Working -> TurnComplete`,
/// `NeedsPermission` on folder trust prompts, `NeedsInput` on Codex update prompts)
/// for a remote SSH pane, mirroring `core/discover.rs::apply_legacy_tail_hash`.
#[allow(clippy::too_many_arguments)]
fn apply_ssh_pane_tail_watch(
    watch_map: &mut HashMap<PaneId, SshPaneWatch>,
    local_pane: &PaneId,
    qualified_sid: &SessionId,
    qualified_pane: &PaneId,
    agent: AgentKind,
    cwd: Option<&str>,
    model: Option<&str>,
    tail: &str,
    initial_state: SessionState,
    now_ms: u64,
) -> (
    SessionState,
    u64,
    u64,
    Option<String>,
    Option<NormalizedEvent>,
) {
    let h = hash_tail(tail);
    let entry = watch_map
        .entry(local_pane.clone())
        .or_insert_with(|| SshPaneWatch {
            last_hash: h,
            stable_ticks: 0,
            state: initial_state,
            state_since_ms: now_ms,
            last_event_ms: now_ms,
            last_error: None,
        });

    let apply_prompt = |entry: &mut SshPaneWatch,
                        target_state: SessionState,
                        ev_kind: EventKind,
                        native_event: &'static str,
                        reason: &'static str| {
        entry.last_hash = h;
        entry.stable_ticks = 0;
        let changed = entry.state != target_state || entry.last_error.as_deref() != Some(reason);
        let ev = if changed {
            entry.state = target_state;
            entry.last_error = Some(reason.to_string());
            entry.state_since_ms = now_ms;
            entry.last_event_ms = now_ms;
            Some(NormalizedEvent {
                v: PROTO_VERSION,
                id: EventId::new(id::new_id(id::prefix::EVENT)),
                ts_ms: now_ms,
                agent,
                custom_agent: None,
                kind: ev_kind,
                confidence: Confidence::Heuristic,
                session_id: qualified_sid.clone(),
                subagent_id: None,
                pane: Some(qualified_pane.clone()),
                cwd: cwd.map(str::to_string),
                model: model.map(str::to_string),
                native_event: native_event.into(),
                transcript_path: None,
                bind_token: None,
                detail: EventDetail {
                    error: Some(reason.to_string()),
                    ..EventDetail::default()
                },
            })
        } else {
            None
        };
        (
            entry.state,
            entry.state_since_ms,
            entry.last_event_ms,
            entry.last_error.clone(),
            ev,
        )
    };

    if let Some(reason) = detect_folder_trust_prompt(agent, tail) {
        return apply_prompt(
            entry,
            SessionState::NeedsPermission,
            EventKind::NeedsPermission,
            "tmux_trust_prompt_heuristic",
            reason,
        );
    }

    if let Some(reason) = detect_codex_update_prompt(agent, tail) {
        return apply_prompt(
            entry,
            SessionState::NeedsInput,
            EventKind::NeedsInput,
            "tmux_startup_modal_heuristic",
            reason,
        );
    }

    if let Some(reason) = detect_auth_login_prompt(agent, tail) {
        return apply_prompt(
            entry,
            SessionState::NeedsInput,
            EventKind::NeedsInput,
            "tmux_auth_prompt_heuristic",
            reason,
        );
    }

    if let Some(reason) = detect_interactive_permission_prompt(agent, tail) {
        return apply_prompt(
            entry,
            SessionState::NeedsPermission,
            EventKind::NeedsPermission,
            "tmux_permission_prompt_heuristic",
            reason,
        );
    }

    if let Some(reason) = detect_interactive_question_prompt(agent, tail) {
        return apply_prompt(
            entry,
            SessionState::NeedsInput,
            EventKind::NeedsInput,
            "tmux_question_prompt_heuristic",
            reason,
        );
    }

    let active_busy = !agent.is_shell() && starfane_tmux::detect_tail_active_busy(agent, tail);

    if entry.last_hash != h || active_busy {
        entry.last_hash = h;
        entry.stable_ticks = 0;
        if matches!(
            entry.state,
            SessionState::NeedsPermission | SessionState::NeedsInput
        ) || (entry.state == SessionState::Error
            && starfane_tmux::is_heuristic_transient_error_reason(entry.last_error.as_deref()))
        {
            entry.last_error = None;
        }
        if entry.state != SessionState::Working {
            entry.state = SessionState::Working;
            entry.state_since_ms = now_ms;
        }
        entry.last_event_ms = now_ms;
        return (
            entry.state,
            entry.state_since_ms,
            entry.last_event_ms,
            entry.last_error.clone(),
            None,
        );
    }

    if let Some(detected) = starfane_tmux::detect_tail_transient_error(agent, tail) {
        entry.stable_ticks = 0;
        let summary = detected.summary;
        let changed =
            entry.state != SessionState::Error || entry.last_error.as_deref() != Some(&summary);
        let ev = if changed {
            entry.state = SessionState::Error;
            entry.last_error = Some(summary.clone());
            entry.state_since_ms = now_ms;
            entry.last_event_ms = now_ms;
            Some(NormalizedEvent {
                v: PROTO_VERSION,
                id: EventId::new(id::new_id(id::prefix::EVENT)),
                ts_ms: now_ms,
                agent,
                custom_agent: None,
                kind: EventKind::Error,
                confidence: Confidence::Heuristic,
                session_id: qualified_sid.clone(),
                subagent_id: None,
                pane: Some(qualified_pane.clone()),
                cwd: cwd.map(str::to_string),
                model: model.map(str::to_string),
                native_event: "tmux_transient_error_heuristic".into(),
                transcript_path: None,
                bind_token: None,
                detail: EventDetail {
                    error: Some(summary),
                    ..EventDetail::default()
                },
            })
        } else {
            None
        };
        return (
            entry.state,
            entry.state_since_ms,
            entry.last_event_ms,
            entry.last_error.clone(),
            ev,
        );
    }

    entry.stable_ticks = entry.stable_ticks.saturating_add(1);
    let mut ev = None;
    if entry.stable_ticks >= LEGACY_STABLE_TICKS {
        if entry.state == SessionState::Working {
            if agent == AgentKind::Dsh
                && starfane_tmux::check_tail_idle_for_recovery_continue(AgentKind::Dsh, tail)
                    .is_err()
            {
                return (
                    entry.state,
                    entry.state_since_ms,
                    entry.last_event_ms,
                    entry.last_error.clone(),
                    None,
                );
            }
            entry.state = SessionState::Idle;
            entry.state_since_ms = now_ms;
            entry.last_event_ms = now_ms;
            if !agent.is_shell() {
                ev = Some(NormalizedEvent {
                    v: PROTO_VERSION,
                    id: EventId::new(id::new_id(id::prefix::EVENT)),
                    ts_ms: now_ms,
                    agent,
                    custom_agent: None,
                    kind: EventKind::TurnComplete,
                    confidence: Confidence::Heuristic,
                    session_id: qualified_sid.clone(),
                    subagent_id: None,
                    pane: Some(qualified_pane.clone()),
                    cwd: cwd.map(str::to_string),
                    model: model.map(str::to_string),
                    native_event: "tmux_idle_heuristic".into(),
                    transcript_path: None,
                    bind_token: None,
                    detail: EventDetail::default(),
                });
            }
        } else if matches!(
            entry.state,
            SessionState::Starting | SessionState::NeedsPermission | SessionState::NeedsInput
        ) || (entry.state == SessionState::Error
            && starfane_tmux::is_heuristic_transient_error_reason(entry.last_error.as_deref()))
        {
            entry.state = SessionState::Idle;
            entry.last_error = None;
            entry.state_since_ms = now_ms;
            entry.last_event_ms = now_ms;
        }
    }
    (
        entry.state,
        entry.state_since_ms,
        entry.last_event_ms,
        entry.last_error.clone(),
        ev,
    )
}

pub(crate) struct SshReconcileResult {
    pub(crate) sessions: Vec<SessionRecord>,
    pub(crate) live_pane_ids: HashSet<PaneId>,
    pub(crate) events: Vec<NormalizedEvent>,
    pub(crate) need_mirror: Vec<(PaneId, AgentKind, String, Option<RemoteFileStat>)>,
    pub(crate) unmatched_dsh: Vec<(PaneId, String)>,
}

/// Reconcile a parsed `compound_discover_script_v2` snapshot against `SshDiscoveryState`
/// using strictly remote-host clock birth-time math, dead-PID pruning, PID-restart scrubbing,
/// `LEGACY_SPAWN_GRACE_MS` protection, and strict `claimed_external_ids` + `unique_in_cwd` isolation.
#[allow(dead_code)]
fn reconcile_ssh_discovery_v2(
    state: &mut SshDiscoveryState,
    host_id: &HostId,
    display_name: &str,
    parsed: ParsedSshDiscoveryV2,
    include_shell_panes: bool,
    claimed_external_ids: &HashSet<String>,
    now_hub_ms: u64,
) -> SshReconcileResult {
    let zj_discovered = if parsed.zellij_panes.is_empty() {
        Vec::new()
    } else {
        classify_panes_with_git_lookup(
            &parsed.zellij_panes,
            "",
            DiscoverOptions {
                include_shell_panes,
            },
            false,
        )
    };
    reconcile_ssh_discovery_inner(
        state,
        host_id,
        display_name,
        parsed,
        zj_discovered,
        include_shell_panes,
        claimed_external_ids,
        now_hub_ms,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn reconcile_ssh_discovery_inner(
    state: &mut SshDiscoveryState,
    host_id: &HostId,
    display_name: &str,
    parsed: ParsedSshDiscoveryV2,
    zj_discovered: Vec<DiscoveredPane>,
    include_shell_panes: bool,
    claimed_external_ids: &HashSet<String>,
    now_hub_ms: u64,
) -> SshReconcileResult {
    if !parsed.remote_home.is_empty() {
        state.remote_home = Some(parsed.remote_home.clone());
    }
    let remote_home = state.remote_home.clone().unwrap_or_default();
    let remote_now_ms = parsed.remote_now_ms;

    // Update cached remote SQLite tables when remote DB `(ino, size, mtime)` changed.
    if let Some(sig) = parsed.agy_db_sig {
        state.agy_db_sig = Some(sig);
    }
    if let Some(roots) = parsed.agy_roots {
        state.agy_roots = roots;
    }
    if let Some(children) = parsed.agy_children {
        state.agy_children = children;
    }
    if let Some(sig) = parsed.codex_db_sig {
        state.codex_db_sig = Some(sig);
    }
    if let Some(threads) = parsed.codex_threads {
        state.codex_threads = threads;
    }
    state.latest_tr_stats = parsed.tr_stats;

    // Prune dead remote PIDs so recycled OS PIDs on the remote host never reuse stale birth times.
    state
        .pid_birth_remote_ms
        .retain(|pid, _| parsed.live_remote_pids.contains(pid));
    for (pid, birth_ms) in parsed.pid_birth_remote_ms {
        state.pid_birth_remote_ms.entry(pid).or_insert(birth_ms);
    }

    // Prune dead or recycled AGY PID lock cache entries and merge newly discovered locks.
    state.resolved_agy_locks.retain(|pid, (birth_s, _)| {
        if !parsed.live_remote_pids.contains(pid) {
            return false;
        }
        state.pid_birth_remote_ms.get(pid).is_none_or(|&b_ms| {
            let cur_s = b_ms / 1_000;
            cur_s.abs_diff(*birth_s) <= 5
        })
    });
    for (pid, cids) in &parsed.agy_locks_by_pid {
        let birth_s = state
            .pid_birth_remote_ms
            .get(pid)
            .copied()
            .unwrap_or(remote_now_ms)
            / 1_000;
        let entry = state
            .resolved_agy_locks
            .entry(*pid)
            .or_insert_with(|| (birth_s, Vec::new()));
        entry.0 = birth_s;
        for c in cids {
            if !entry.1.iter().any(|x| x == c) {
                entry.1.push(c.clone());
            }
        }
    }

    // Expire old close tombstones.
    state
        .recently_closed_panes
        .retain(|_, ts| now_hub_ms.saturating_sub(*ts) < RECENT_CLOSE_TOMBSTONE_MS);

    let live_panes: HashMap<PaneId, &PaneInfo> = parsed
        .panes
        .iter()
        .chain(parsed.zellij_panes.iter())
        .filter(|p| !p.dead && !state.recently_closed_panes.contains_key(&p.pane_id))
        .map(|p| (p.pane_id.clone(), p))
        .collect();
    let live_pane_ids: HashSet<PaneId> = live_panes.keys().cloned().collect();

    // Evict dead/disappeared panes from all per-pane caches.
    state
        .pane_agent_pid
        .retain(|p, _| live_pane_ids.contains(p));
    state.pane_agent.retain(|p, _| live_pane_ids.contains(p));
    state
        .pane_first_seen_remote_ms
        .retain(|p, _| live_pane_ids.contains(p));
    state
        .pane_birth_remote_ms
        .retain(|p, _| live_pane_ids.contains(p));
    state.spawned_panes.retain(|p, _| live_pane_ids.contains(p));
    state.tail_cache.retain(|p, _| live_pane_ids.contains(p));
    state.pane_watch.retain(|p, _| live_pane_ids.contains(p));
    state
        .resolved_by_pane
        .retain(|p, _| live_pane_ids.contains(p));

    let discovered: Vec<DiscoveredPane> = classify_panes_with_git_lookup(
        &parsed.panes,
        &parsed.ps_for_classify,
        DiscoverOptions {
            include_shell_panes,
        },
        false,
    )
    .into_iter()
    .chain(zj_discovered)
    .filter(|dp| !state.recently_closed_panes.contains_key(&dp.pane_id))
    .collect();

    // Detect PID restarts inside a live pane and scrub stale transcript/metrics/watch state.
    let mut pane_eff_birth_remote: HashMap<PaneId, u64> = HashMap::new();
    for dp in &discovered {
        if dp.pane_dead {
            continue;
        }
        state
            .pane_first_seen_remote_ms
            .entry(dp.pane_id.clone())
            .or_insert(remote_now_ms);
        let eff_pid = dp
            .agent_pid
            .or_else(|| dp.subtree_pids.first().copied())
            .filter(|&p| p > 0);
        let agent_changed = state
            .pane_agent
            .insert(dp.pane_id.clone(), dp.agent)
            .is_some_and(|prev| prev != dp.agent);
        let pid_restarted = eff_pid.is_some_and(|cur_pid| {
            state
                .pane_agent_pid
                .insert(dp.pane_id.clone(), cur_pid)
                .is_some_and(|prev_pid| prev_pid != cur_pid)
        });
        if pid_restarted || agent_changed {
            state.resolved_by_pane.remove(&dp.pane_id);
            state.tail_cache.remove(&dp.pane_id);
            state.pane_watch.remove(&dp.pane_id);
            state.spawned_panes.remove(&dp.pane_id);
            let qsid = qualify_host_session(host_id, &legacy_session_id(&dp.pane_id));
            state.last_emitted_watermarks.remove(&qsid);
            state
                .pane_first_seen_remote_ms
                .insert(dp.pane_id.clone(), remote_now_ms);
        }

        let proc_birth = dp
            .agent_pid
            .and_then(|pid| state.pid_birth_remote_ms.get(&pid).copied())
            .or_else(|| {
                dp.subtree_pids
                    .iter()
                    .filter_map(|pid| state.pid_birth_remote_ms.get(pid).copied())
                    .max()
            });
        let spawned_remote_birth = state
            .spawned_panes
            .get(&dp.pane_id)
            .map(|m| m.remote_spawned_at_ms);
        let first_seen = state
            .pane_first_seen_remote_ms
            .get(&dp.pane_id)
            .copied()
            .unwrap_or(remote_now_ms);
        let eff_birth = match (proc_birth, spawned_remote_birth) {
            (Some(pb), Some(sb)) => pb.max(sb),
            (Some(pb), None) => pb,
            (None, Some(sb)) => sb,
            (None, None) => first_seen,
        };
        pane_eff_birth_remote.insert(dp.pane_id.clone(), eff_birth);
        state
            .pane_birth_remote_ms
            .insert(dp.pane_id.clone(), eff_birth);

        // Update fingerprint tail cache from newly captured tails.
        if let Some(fresh_tail) = parsed.captured_tails.get(&dp.pane_id) {
            state.tail_cache.insert(
                dp.pane_id.clone(),
                SshTailCacheEntry {
                    history_size: dp.history_size,
                    cursor_x: dp.cursor_x,
                    cursor_y: dp.cursor_y,
                    in_mode: dp.pane_in_mode,
                    current_command: dp.pane_current_command.clone(),
                    agent_pid: eff_pid,
                    tail: fresh_tail.clone(),
                },
            );
        }
    }

    // Dynamic invalidation for Codex status-bar title bindings: if a non-CLI-resume Codex pane's
    // live bottom status bar changed to a different thread title (`/resume`) or became blank
    // (`/new`), drop its old title binding cleanly before building `sibling_claimed`.
    for dp in &discovered {
        if dp.pane_dead || dp.agent != AgentKind::Codex || dp.codex_resume_id.is_some() {
            continue;
        }
        let prev_title = state
            .resolved_by_pane
            .get(&dp.pane_id)
            .and_then(|r| r.title_hint.as_deref());
        let Some(prev_title) = prev_title else {
            continue;
        };
        if let Some(tail_entry) = state.tail_cache.get(&dp.pane_id) {
            let cur_title = extract_codex_status_title(&tail_entry.tail);
            if cur_title.as_deref() != Some(prev_title) {
                state.resolved_by_pane.remove(&dp.pane_id);
            }
        }
    }

    // Build per-pane excluded external IDs (all Hub-claimed IDs + IDs owned by sibling panes).
    let sibling_claimed: HashMap<PaneId, String> = state
        .resolved_by_pane
        .iter()
        .filter_map(|(p, r)| r.external_id.as_ref().map(|eid| (p.clone(), eid.clone())))
        .collect();
    let excluded_for_pane = |pane: &PaneId, newly_claimed: &HashSet<String>| -> HashSet<String> {
        let mut ex = claimed_external_ids.clone();
        // If this pane itself already holds an ID in `sibling_claimed`, keep it valid.
        if let Some(own_eid) = sibling_claimed.get(pane) {
            ex.remove(own_eid);
        }
        for (owner, eid) in &sibling_claimed {
            if owner != pane {
                ex.insert(eid.clone());
            }
        }
        ex.extend(newly_claimed.iter().cloned());
        ex
    };
    let live_excluded_for_pane =
        |pane: &PaneId, newly_claimed: &HashSet<String>| -> HashSet<String> {
            let mut ex = HashSet::new();
            for (owner, eid) in &sibling_claimed {
                if owner != pane {
                    ex.insert(eid.clone());
                }
            }
            ex.extend(newly_claimed.iter().cloned());
            ex
        };

    // Pass 1: Authoritative resolution across all 3 agents (Claude PID file, AGY presence lock, Codex resume UUID).
    let mut newly_claimed_ids: HashSet<String> = HashSet::new();
    let mut unmatched_codex: Vec<&DiscoveredPane> = Vec::new();
    let mut unmatched_agy: Vec<&DiscoveredPane> = Vec::new();
    let mut unmatched_dsh: Vec<(PaneId, String)> = Vec::new();
    let agy_root_id_set: HashSet<String> = state
        .agy_roots
        .iter()
        .map(|r| r.conversation_id.clone())
        .collect();

    for dp in &discovered {
        if dp.pane_dead {
            continue;
        }
        let pids: Vec<u32> = if !dp.subtree_pids.is_empty() {
            dp.subtree_pids.clone()
        } else {
            dp.agent_pid.into_iter().collect()
        };
        let exclude = excluded_for_pane(&dp.pane_id, &newly_claimed_ids);

        match dp.agent {
            AgentKind::Claude => {
                if let Some((sid, path)) = resolve_remote_claude_by_pids(
                    &remote_home,
                    &pids,
                    &parsed.claude_sessions,
                    &state.pid_birth_remote_ms,
                    &state.latest_tr_stats,
                    &exclude,
                ) {
                    newly_claimed_ids.insert(sid.clone());
                    upsert_resolved_transcript(state, &dp.pane_id, path, Some(sid), true, None);
                }
            }
            AgentKind::Codex => {
                if let Some(resume_id) = dp.codex_resume_id.as_deref() {
                    let resolved_path = parsed
                        .codex_resume_paths
                        .get(resume_id)
                        .cloned()
                        .or_else(|| {
                            state
                                .codex_threads
                                .iter()
                                .find(|r| r.id == resume_id)
                                .map(|r| r.rollout_path.clone())
                        })
                        .or_else(|| {
                            parsed
                                .codex_rollouts
                                .iter()
                                .find(|r| r.id == resume_id)
                                .map(|r| r.path.clone())
                        });
                    if let Some(path) = resolved_path {
                        newly_claimed_ids.insert(resume_id.to_string());
                        upsert_resolved_transcript(
                            state,
                            &dp.pane_id,
                            path,
                            Some(resume_id.to_string()),
                            true,
                            None,
                        );
                    } else {
                        unmatched_codex.push(dp);
                    }
                } else {
                    unmatched_codex.push(dp);
                }
            }
            AgentKind::Agy => {
                let mut found_lock: Option<String> = None;
                // Prefer known `nesting_depth = 0` root conversations over child locks
                // (consulting both fresh locks and PID-birth-cached locks).
                for pid in &pids {
                    let locks_opt = parsed
                        .agy_locks_by_pid
                        .get(pid)
                        .map(Vec::as_slice)
                        .or_else(|| state.resolved_agy_locks.get(pid).map(|(_, v)| v.as_slice()));
                    if let Some(cids) = locks_opt {
                        if let Some(root_cid) =
                            cids.iter().find(|c| agy_root_id_set.contains(c.as_str()))
                        {
                            found_lock = Some(root_cid.clone());
                            break;
                        }
                    }
                }
                if found_lock.is_none() {
                    for pid in &pids {
                        let locks_opt = parsed
                            .agy_locks_by_pid
                            .get(pid)
                            .map(Vec::as_slice)
                            .or_else(|| {
                                state.resolved_agy_locks.get(pid).map(|(_, v)| v.as_slice())
                            });
                        if let Some(cids) = locks_opt {
                            if let Some(first) = cids.first() {
                                found_lock = Some(first.clone());
                                break;
                            }
                        }
                    }
                }
                let mut from_cli_resume = false;
                if found_lock.is_none() {
                    if let Some(rid) = dp
                        .codex_resume_id
                        .as_deref()
                        .filter(|id| !exclude.contains(*id))
                    {
                        found_lock = Some(rid.to_string());
                        from_cli_resume = true;
                    }
                }
                if let Some(conv_id) = found_lock {
                    newly_claimed_ids.insert(conv_id.clone());
                    let path_opt =
                        resolve_remote_agy_path(&remote_home, &conv_id, &state.latest_tr_stats)
                            .or_else(|| {
                                let home = remote_home.trim_end_matches('/');
                                (from_cli_resume
                                    && !home.is_empty()
                                    && !conv_id.contains('/')
                                    && !conv_id.contains(".."))
                                .then(|| {
                                    format!(
                                        "{home}/.gemini/antigravity-cli/brain/{conv_id}/.system_generated/logs/transcript.jsonl"
                                    )
                                })
                            });
                    if let Some(path) = path_opt {
                        upsert_resolved_transcript(
                            state,
                            &dp.pane_id,
                            path,
                            Some(conv_id),
                            true,
                            None,
                        );
                    }
                } else {
                    unmatched_agy.push(dp);
                }
            }
            AgentKind::Dsh => {
                let dsh_rid = dp.codex_resume_id.clone().or_else(|| {
                    state
                        .tail_cache
                        .get(&dp.pane_id)
                        .and_then(|e| extract_dsh_banner_session_id(&e.tail))
                });
                if let Some(rid) = dsh_rid {
                    if let Some(path) = remote_dsh_transcript_path(&remote_home, &dp.cwd, &rid) {
                        newly_claimed_ids.insert(rid.clone());
                        upsert_resolved_transcript(state, &dp.pane_id, path, Some(rid), true, None);
                    }
                } else if !state.resolved_by_pane.contains_key(&dp.pane_id)
                    && !dp.suspended_waiter
                    && !is_zellij_pane_id(dp.pane_id.as_str())
                {
                    unmatched_dsh.push((dp.pane_id.clone(), dp.cwd.clone()));
                }
            }
            AgentKind::Shell => {}
        }
    }

    // Pass 1b: Explicit Codex status-bar title matching (`extract_codex_status_title(tail) == Some(hint)`).
    // Does NOT require `unique_in_cwd` or `created_at/updated_at >= birth_ms`, so multiple Codex panes
    // sharing a CWD (including blank siblings) AND interactive TUI `/resume` threads resolve cleanly.
    // Strictly enforces: matching `cwd`, unique live `(cwd, title)` across panes, `!live_claimed`, and
    // unambiguous single hit in `state_5.sqlite`. Treated as authoritative while live tail shows that title.
    let mut codex_title_counts: HashMap<(String, String), usize> = HashMap::new();
    for dp in &unmatched_codex {
        let tail = state
            .tail_cache
            .get(&dp.pane_id)
            .map(|e| e.tail.as_str())
            .unwrap_or("");
        if let Some(title) = extract_codex_status_title(tail) {
            *codex_title_counts
                .entry((dp.cwd.trim_end_matches('/').to_string(), title))
                .or_insert(0) += 1;
        }
    }
    let mut titleless_codex: Vec<&DiscoveredPane> = Vec::new();
    for dp in &unmatched_codex {
        let tail = state
            .tail_cache
            .get(&dp.pane_id)
            .map(|e| e.tail.as_str())
            .unwrap_or("");
        if let Some(title) = extract_codex_status_title(tail) {
            let unique_title = codex_title_counts
                .get(&(dp.cwd.trim_end_matches('/').to_string(), title.clone()))
                .copied()
                .unwrap_or(0)
                == 1;
            if unique_title {
                let live_exclude = live_excluded_for_pane(&dp.pane_id, &newly_claimed_ids);
                if let Some((cid, path)) =
                    match_remote_codex_sqlite(&state.codex_threads, &dp.cwd, tail, &live_exclude)
                {
                    newly_claimed_ids.insert(cid.clone());
                    upsert_resolved_transcript(
                        state,
                        &dp.pane_id,
                        path,
                        Some(cid),
                        true,
                        Some(title),
                    );
                    continue;
                }
            }
        }
        titleless_codex.push(dp);
    }

    // Pass 2: Strict non-authoritative title-less CWD fallback for unlocked Codex & AGY panes
    // (`unique_in_cwd && !claimed && post_birth && unambiguous`).
    let mut codex_cwd_counts: HashMap<String, usize> = HashMap::new();
    for dp in &titleless_codex {
        *codex_cwd_counts
            .entry(dp.cwd.trim_end_matches('/').to_string())
            .or_insert(0) += 1;
    }
    for dp in &titleless_codex {
        let unique = codex_cwd_counts
            .get(dp.cwd.trim_end_matches('/'))
            .copied()
            .unwrap_or(0)
            == 1;
        if !unique {
            continue;
        }
        let birth_ms = pane_eff_birth_remote
            .get(&dp.pane_id)
            .copied()
            .unwrap_or(remote_now_ms);
        let exclude = excluded_for_pane(&dp.pane_id, &newly_claimed_ids);
        if let Some((cid, path)) =
            match_remote_codex_rollout_fallback(&parsed.codex_rollouts, &dp.cwd, &exclude, birth_ms)
        {
            newly_claimed_ids.insert(cid.clone());
            upsert_resolved_transcript(state, &dp.pane_id, path, Some(cid), false, None);
        }
    }

    let mut agy_cwd_counts: HashMap<String, usize> = HashMap::new();
    for dp in &unmatched_agy {
        *agy_cwd_counts
            .entry(dp.cwd.trim_end_matches('/').to_string())
            .or_insert(0) += 1;
    }
    for dp in &unmatched_agy {
        let unique = agy_cwd_counts
            .get(dp.cwd.trim_end_matches('/'))
            .copied()
            .unwrap_or(0)
            == 1;
        if !unique {
            continue;
        }
        let birth_ms = pane_eff_birth_remote
            .get(&dp.pane_id)
            .copied()
            .unwrap_or(remote_now_ms);
        let exclude = excluded_for_pane(&dp.pane_id, &newly_claimed_ids);
        if let Some((cid, path)) = match_remote_agy_unlocked(
            &remote_home,
            &state.agy_roots,
            &state.latest_tr_stats,
            &dp.cwd,
            &exclude,
            birth_ms,
        ) {
            newly_claimed_ids.insert(cid.clone());
            upsert_resolved_transcript(state, &dp.pane_id, path, Some(cid), false, None);
        }
    }

    // Pass 3: Self-heal any non-authoritative pane holding a pre-birth or sibling-claimed transcript.
    let mut eid_owner_counts: HashMap<String, usize> = HashMap::new();
    for res in state.resolved_by_pane.values() {
        if let Some(eid) = &res.external_id {
            *eid_owner_counts.entry(eid.clone()).or_insert(0) += 1;
        }
    }
    let to_scrub: Vec<PaneId> = state
        .resolved_by_pane
        .iter()
        .filter(|(pane, res)| {
            if res.authoritative {
                return false;
            }
            let claimed_other = res.external_id.as_deref().is_some_and(|eid| {
                let duplicate_live_owner = eid_owner_counts.get(eid).copied().unwrap_or(0) > 1;
                let owned_by_self_prev =
                    sibling_claimed.get(*pane).map(String::as_str) == Some(eid);
                let claimed_externally = !owned_by_self_prev && claimed_external_ids.contains(eid);
                duplicate_live_owner || claimed_externally
            });
            let stat = state.latest_tr_stats.get(&res.path);
            let pre_birth = stat.is_some_and(|st| {
                let mtime_ms = (st.mtime_s.max(0) as u64).saturating_mul(1_000);
                pane_eff_birth_remote
                    .get(*pane)
                    .is_some_and(|&b| !is_post_birth_timestamp(mtime_ms, b))
            });
            claimed_other || pre_birth
        })
        .map(|(p, _)| p.clone())
        .collect();
    for p in to_scrub {
        state.resolved_by_pane.remove(&p);
    }

    // Pass 4: Assemble qualified SessionRecords, heuristic events, AGY Swarm children, and
    // list of transcripts whose remote `(ino, size)` changed and need Hub mirror delta sync.
    let mut sessions = Vec::with_capacity(discovered.len());
    let mut events = Vec::new();
    let mut need_mirror: Vec<(PaneId, AgentKind, String, Option<RemoteFileStat>)> = Vec::new();
    let mut discovered_pane_ids: HashSet<PaneId> = HashSet::new();
    state.session_lookup.clear();

    for dp in &discovered {
        discovered_pane_ids.insert(dp.pane_id.clone());
        let qualified_pane = qualify_host_pane(host_id, &dp.pane_id);
        let local_sid = legacy_session_id(&dp.pane_id);
        let qualified_sid = qualify_host_session(host_id, &local_sid);
        let spawned_meta = state.spawned_panes.get(&dp.pane_id).cloned();

        let resolved = state.resolved_by_pane.get(&dp.pane_id).cloned();
        let tr_path = resolved.as_ref().map(|r| r.path.clone());
        let tr_stat = tr_path
            .as_deref()
            .and_then(|p| state.latest_tr_stats.get(p).copied());

        if let Some(r) = resolved.as_ref() {
            let needs_sync = match tr_stat {
                Some(st) => r.last_stat.is_none_or(|prev| {
                    prev.ino != st.ino || prev.size != st.size || prev.mtime_s != st.mtime_s
                }),
                // Newly resolved transcript not yet in `latest_tr_stats` (e.g. a resumed thread
                // ranked below the top-30 SQLite rows): mirror immediately on tick 1!
                None => r.last_stat.is_none(),
            };
            if needs_sync {
                need_mirror.push((dp.pane_id.clone(), dp.agent, r.path.clone(), tr_stat));
            }
        }

        let tail_opt = state
            .tail_cache
            .get(&dp.pane_id)
            .map(|e| e.tail.as_str())
            .map(str::to_string);
        let (st_model, st_effort) = match dp.agent {
            AgentKind::Codex => tail_opt
                .as_deref()
                .map(parse_codex_status_line_model_effort)
                .unwrap_or((None, None)),
            AgentKind::Agy => tail_opt
                .as_deref()
                .map(crate::core::metrics::parse_agy_status_line_model_effort)
                .unwrap_or((None, None)),
            _ => (None, None),
        };

        // Model & effort precedence: verified transcript > CLI args > spawn metadata > Codex status bar > AGY model suffix.
        let model = resolved
            .as_ref()
            .and_then(|r| r.model.clone())
            .or_else(|| dp.model.clone())
            .or_else(|| spawned_meta.as_ref().and_then(|m| m.model.clone()))
            .or(st_model);
        let effort = resolved
            .as_ref()
            .and_then(|r| r.effort.clone())
            .or_else(|| dp.effort.clone())
            .or_else(|| spawned_meta.as_ref().and_then(|m| m.effort.clone()))
            .or(st_effort)
            .or_else(|| {
                (dp.agent == AgentKind::Agy)
                    .then(|| model.as_deref().and_then(extract_agy_effort_from_model))
                    .flatten()
            });

        // Heuristic state transitions from captured/cached tail.
        let init_state = if dp.pane_dead {
            SessionState::Ended
        } else if spawned_meta
            .as_ref()
            .is_some_and(|m| now_hub_ms.saturating_sub(m.hub_spawned_at_ms) < LEGACY_SPAWN_GRACE_MS)
        {
            SessionState::Starting
        } else {
            SessionState::Idle
        };

        let (sess_state, state_since_ms, last_event_ms, last_error, hev) = if dp.pane_dead {
            (SessionState::Ended, now_hub_ms, now_hub_ms, None, None)
        } else if dp.suspended_waiter {
            (SessionState::Suspended, now_hub_ms, now_hub_ms, None, None)
        } else if let Some(ref tail) = tail_opt {
            apply_ssh_pane_tail_watch(
                &mut state.pane_watch,
                &dp.pane_id,
                &qualified_sid,
                &qualified_pane,
                dp.agent,
                Some(&dp.cwd),
                model.as_deref(),
                tail,
                init_state,
                now_hub_ms,
            )
        } else {
            (init_state, now_hub_ms, now_hub_ms, None, None)
        };
        if let Some(ev) = hev {
            events.push(ev);
        }

        // Status-line fallback metrics merged with transcript-derived metrics.
        let st_metrics = tail_opt
            .as_deref()
            .and_then(|t| parse_status_line_metrics(dp.agent, t, now_hub_ms));
        let tr_metrics = resolved.as_ref().and_then(|r| r.metrics.clone());
        let metrics = merge_metrics(tr_metrics, st_metrics);

        // AGY Swarm subagent children attached to this root session & root IDLE hint.
        let mut subagent_count: u32 = 0;
        let mut active_subagents: u32 = 0;
        let mut agy_root_is_idle = false;
        if dp.agent == AgentKind::Agy {
            if let Some(ext_id) = resolved.as_ref().and_then(|r| r.external_id.as_deref()) {
                agy_root_is_idle = state.agy_roots.iter().any(|r| {
                    r.conversation_id == ext_id
                        && r.status.contains("IDLE")
                        && !r.status.contains("RUNNING")
                });
                let mut parent_by_cid: HashMap<&str, &str> =
                    HashMap::with_capacity(state.agy_children.len());
                for c in &state.agy_children {
                    let cid = c.conversation_id.trim();
                    let pid = c.parent_conversation_id.trim();
                    if !cid.is_empty() && !pid.is_empty() {
                        parent_by_cid.insert(cid, pid);
                    }
                }
                for child in &state.agy_children {
                    let cid = child.conversation_id.trim();
                    if cid.is_empty() || cid.contains('/') || cid.contains("..") {
                        continue;
                    }
                    let mut root = parent_by_cid.get(cid).copied().unwrap_or("");
                    let mut hops = 0usize;
                    while !root.is_empty() && hops < 8 {
                        if let Some(&next) = parent_by_cid.get(root) {
                            if next == root || next == cid {
                                break;
                            }
                            root = next;
                            hops += 1;
                        } else {
                            break;
                        }
                    }
                    if root != ext_id {
                        continue;
                    }
                    let child_tr = format!(
                        "{}/.gemini/antigravity-cli/brain/{cid}/.system_generated/logs/transcript.jsonl",
                        remote_home.trim_end_matches('/')
                    );
                    const AGY_SUBAGENT_IDLE_ENDED_MS: u64 = 10 * 60 * 1_000;
                    let child_state = if child.killed != 0 {
                        SessionState::Ended
                    } else if child.status.contains("RUNNING") {
                        SessionState::Working
                    } else if child.not_fully_idle == 0
                        && parse_iso8601_ms(&child.last_modified_time).is_some_and(|m| {
                            remote_now_ms.saturating_sub(m) >= AGY_SUBAGENT_IDLE_ENDED_MS
                        })
                    {
                        SessionState::Ended
                    } else {
                        SessionState::Idle
                    };
                    subagent_count += 1;
                    if !matches!(child_state, SessionState::Ended | SessionState::Idle) {
                        active_subagents += 1;
                    }
                    let local_child_sid = SessionId::new(cid);
                    let qualified_child_sid = qualify_host_session(host_id, &local_child_sid);
                    let child_stat = state.latest_tr_stats.get(&child_tr).copied();
                    state.session_lookup.insert(
                        local_child_sid,
                        RemoteSessionLookup {
                            agent: AgentKind::Agy,
                            remote_path: child_tr.clone(),
                            latest_stat: child_stat,
                            metrics: None,
                        },
                    );
                    sessions.push(SessionRecord {
                        session_id: qualified_child_sid,
                        agent: AgentKind::Agy,
                        custom_agent: None,
                        pane: None,
                        pane_resolution: PaneResolution::Unknown,
                        cwd: Some(dp.cwd.clone()),
                        git_root: spawned_meta.as_ref().and_then(|m| m.git_root.clone()),
                        model: None,
                        effort: None,
                        state: child_state,
                        state_since_ms: now_hub_ms,
                        last_event_id: None,
                        last_event_ms: now_hub_ms,
                        last_message: None,
                        last_error: None,
                        parent_session_id: Some(qualified_sid.clone()),
                        is_subagent: true,
                        subagent_count: 0,
                        active_subagents: 0,
                        stage: None,
                        unread_inbox: 0,
                        confidence: Confidence::Heuristic,
                        tmux_target: None,
                        tmux_label: (!child.agent_name.is_empty())
                            .then(|| child.agent_name.clone()),
                        discovered_only: true,
                        transcript_path: Some(child_tr),
                        metrics: None,
                        host_id: Some(host_id.clone()),
                        host_display_name: Some(display_name.to_string()),
                        mux_kind: None,
                        resume_id: None,
                        suspended_at_ms: None,
                        recovery: None,
                        service_tier: None,
                        agy_orchestrator: None,
                        rollover_from: None,
                        rollover_to: None,
                    });
                }
            }
        }

        if let Some(ref tp) = tr_path {
            state.session_lookup.insert(
                local_sid,
                RemoteSessionLookup {
                    agent: dp.agent,
                    remote_path: tp.clone(),
                    latest_stat: tr_stat,
                    metrics: metrics.clone(),
                },
            );
        }

        let effective_state = if dp.agent == AgentKind::Agy
            && agy_root_is_idle
            && active_subagents == 0
            && sess_state == SessionState::Working
            && now_hub_ms.saturating_sub(last_event_ms) >= 10_000
        {
            SessionState::Idle
        } else {
            sess_state
        };

        let is_zj = is_zellij_pane_id(dp.pane_id.as_str());
        sessions.push(SessionRecord {
            session_id: qualified_sid,
            agent: dp.agent,
            custom_agent: dp.custom_agent.clone(),
            pane: Some(qualified_pane),
            pane_resolution: PaneResolution::Env,
            cwd: Some(dp.cwd.clone()),
            git_root: spawned_meta
                .as_ref()
                .and_then(|m| m.git_root.clone())
                .or_else(|| dp.git_root.clone()),
            model,
            effort,
            state: effective_state,
            state_since_ms,
            last_event_id: None,
            last_event_ms,
            last_message: None,
            last_error,
            parent_session_id: None,
            is_subagent: false,
            subagent_count,
            active_subagents,
            stage: None,
            unread_inbox: 0,
            confidence: Confidence::Heuristic,
            tmux_target: Some(if is_zj {
                dp.pane_id.as_str().to_string()
            } else {
                dp.tmux_target.clone()
            }),
            tmux_label: Some(dp.tmux_label.clone()),
            discovered_only: true,
            transcript_path: tr_path,
            metrics,
            host_id: Some(host_id.clone()),
            host_display_name: Some(display_name.to_string()),
            mux_kind: Some(if is_zj {
                "zellij".to_string()
            } else {
                "tmux".to_string()
            }),
            resume_id: dp.codex_resume_id.clone().or_else(|| {
                (dp.agent == AgentKind::Dsh)
                    .then(|| resolved.as_ref().and_then(|r| r.external_id.clone()))
                    .flatten()
            }),
            suspended_at_ms: dp.suspended_waiter.then_some(now_hub_ms),
            recovery: None,
            service_tier: spawned_meta.as_ref().and_then(|m| m.service_tier.clone()),
            agy_orchestrator: spawned_meta
                .as_ref()
                .and_then(|m| m.agy_orchestrator.clone()),
            rollover_from: None,
            rollover_to: None,
        });
    }

    // Preserve freshly spawned `Starting` panes during `LEGACY_SPAWN_GRACE_MS` while the
    // remote agent CLI is still booting inside the live tmux pane.
    for (local_pane, meta) in &state.spawned_panes {
        if discovered_pane_ids.contains(local_pane) {
            continue;
        }
        if !live_pane_ids.contains(local_pane) {
            continue;
        }
        if now_hub_ms.saturating_sub(meta.hub_spawned_at_ms) >= LEGACY_SPAWN_GRACE_MS {
            continue;
        }
        let qualified_pane = qualify_host_pane(host_id, local_pane);
        let qualified_sid = qualify_host_session(host_id, &legacy_session_id(local_pane));
        let is_zj = is_zellij_pane_id(local_pane.as_str());
        sessions.push(SessionRecord {
            session_id: qualified_sid,
            agent: meta.agent,
            custom_agent: None,
            pane: Some(qualified_pane),
            pane_resolution: PaneResolution::Env,
            cwd: Some(meta.cwd.clone()),
            git_root: meta.git_root.clone(),
            model: meta.model.clone(),
            effort: meta.effort.clone(),
            state: SessionState::Starting,
            state_since_ms: meta.hub_spawned_at_ms,
            last_event_id: None,
            last_event_ms: meta.hub_spawned_at_ms,
            last_message: None,
            last_error: None,
            parent_session_id: None,
            is_subagent: false,
            subagent_count: 0,
            active_subagents: 0,
            stage: None,
            unread_inbox: 0,
            confidence: Confidence::Heuristic,
            tmux_target: Some(if is_zj {
                local_pane.as_str().to_string()
            } else {
                meta.tmux_target.clone()
            }),
            tmux_label: Some(meta.tmux_label.clone()),
            discovered_only: true,
            transcript_path: None,
            metrics: None,
            host_id: Some(host_id.clone()),
            host_display_name: Some(display_name.to_string()),
            mux_kind: Some(if is_zj {
                "zellij".to_string()
            } else {
                "tmux".to_string()
            }),
            resume_id: None,
            suspended_at_ms: None,
            recovery: None,
            service_tier: meta.service_tier.clone(),
            agy_orchestrator: meta.agy_orchestrator.clone(),
            rollover_from: None,
            rollover_to: None,
        });
    }

    let qualified_live_panes: HashSet<PaneId> = live_pane_ids
        .iter()
        .map(|p| qualify_host_pane(host_id, p))
        .collect();

    SshReconcileResult {
        sessions,
        live_pane_ids: qualified_live_panes,
        events,
        need_mirror,
        unmatched_dsh,
    }
}

pub(crate) fn extract_dsh_banner_session_id(text: &str) -> Option<String> {
    for line in text.lines() {
        let trimmed = line.trim();
        if !trimmed.contains("[deepseek-harness]") {
            continue;
        }
        let Some(after) = trimmed.split("session=").nth(1) else {
            continue;
        };
        let tok = after
            .split_whitespace()
            .next()
            .unwrap_or("")
            .trim_matches(|c: char| matches!(c, ',' | ';' | ')' | ']' | '"' | '\''));
        if is_safe_dsh_session_id(tok) {
            return Some(tok.to_string());
        }
    }
    None
}

fn is_safe_dsh_session_id(tok: &str) -> bool {
    !tok.is_empty()
        && tok.len() <= 128
        && tok
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn extract_dsh_session_id_from_path(path: &str) -> Option<String> {
    let p = Path::new(path.trim());
    if p.file_name().and_then(|n| n.to_str()) != Some("session.v4.jsonl.zstd") {
        return None;
    }
    let sid = p.parent()?.file_name()?.to_str()?;
    is_safe_dsh_session_id(sid).then(|| sid.to_string())
}

pub(crate) fn remote_dsh_transcript_path(
    remote_home: &str,
    cwd: &str,
    session_id: &str,
) -> Option<String> {
    let home = remote_home.trim().trim_end_matches('/');
    let sid = session_id.trim();
    if home.is_empty()
        || sid.is_empty()
        || sid.contains('/')
        || sid.contains("..")
        || cwd.trim().is_empty()
    {
        return None;
    }
    let slug = crate::core::transcript::encode_dsh_workspace_dir(cwd);
    if slug.is_empty() || slug.contains('/') || slug.contains("..") {
        return None;
    }
    Some(format!(
        "{home}/.dsh/sessions/{slug}/{sid}/session.v4.jsonl.zstd"
    ))
}

fn upsert_resolved_transcript(
    state: &mut SshDiscoveryState,
    pane: &PaneId,
    path: String,
    external_id: Option<String>,
    authoritative: bool,
    title_hint: Option<String>,
) {
    match state.resolved_by_pane.get_mut(pane) {
        Some(existing) if existing.path == path => {
            existing.authoritative |= authoritative;
            if existing.external_id.is_none() {
                existing.external_id = external_id;
            }
            if title_hint.is_some() {
                existing.title_hint = title_hint;
            }
        }
        _ => {
            state.resolved_by_pane.insert(
                pane.clone(),
                ResolvedRemoteTranscript {
                    path,
                    external_id,
                    authoritative,
                    title_hint,
                    last_stat: None,
                    metrics: None,
                    model: None,
                    effort: None,
                },
            );
        }
    }
}

fn resolve_remote_claude_by_pids(
    remote_home: &str,
    subtree_pids: &[u32],
    claude_sessions: &[RemoteClaudePidInfo],
    pid_births: &HashMap<u32, u64>,
    tr_stats: &HashMap<String, RemoteFileStat>,
    claimed_ids: &HashSet<String>,
) -> Option<(String, String)> {
    let home = remote_home.trim_end_matches('/');
    if home.is_empty() {
        return None;
    }
    for &pid in subtree_pids {
        let Some(info) = claude_sessions.iter().find(|c| c.pid == pid) else {
            continue;
        };
        if claimed_ids.contains(&info.session_id) {
            continue;
        }
        // Reject recycled PID leftovers whose `startedAt` diverges >2m from remote OS process birth.
        if let Some(&os_birth_ms) = pid_births.get(&pid) {
            if let Some(started_ms) = info.started_at_ms {
                if started_ms.abs_diff(os_birth_ms) > CLAUDE_PID_START_MAX_SKEW_MS {
                    continue;
                }
            } else if let Some(mtime_ms) = info.file_mtime_ms {
                if mtime_ms.saturating_add(86_400_000) < os_birth_ms {
                    continue;
                }
            }
        }
        let target_suffix = format!("/{}.jsonl", info.session_id);
        if let Some(ref cwd) = info.cwd {
            let enc = encode_claude_project_dir(cwd);
            let direct = format!("{home}/.claude/projects/{enc}/{}.jsonl", info.session_id);
            if tr_stats.contains_key(&direct) {
                return Some((info.session_id.clone(), direct));
            }
        }
        let projects_prefix = format!("{home}/.claude/projects/");
        if let Some(found) = tr_stats
            .keys()
            .find(|p| p.starts_with(&projects_prefix) && p.ends_with(&target_suffix))
        {
            return Some((info.session_id.clone(), found.clone()));
        }
    }
    None
}

fn resolve_remote_agy_path(
    remote_home: &str,
    conv_id: &str,
    tr_stats: &HashMap<String, RemoteFileStat>,
) -> Option<String> {
    let home = remote_home.trim_end_matches('/');
    let cid = conv_id.trim();
    if home.is_empty() || cid.is_empty() || cid.contains('/') || cid.contains("..") {
        return None;
    }
    let compact = format!(
        "{home}/.gemini/antigravity-cli/brain/{cid}/.system_generated/logs/transcript.jsonl"
    );
    if tr_stats.contains_key(&compact) {
        return Some(compact);
    }
    let full = format!(
        "{home}/.gemini/antigravity-cli/brain/{cid}/.system_generated/logs/transcript_full.jsonl"
    );
    if tr_stats.contains_key(&full) {
        return Some(full);
    }
    None
}

fn match_remote_codex_sqlite(
    rows: &[RemoteCodexThreadRow],
    cwd: &str,
    tail: &str,
    claimed_ids: &HashSet<String>,
) -> Option<(String, String)> {
    let hint = extract_codex_status_title(tail)?;
    let hint_clean = hint.trim_end_matches(['…', '.']).trim();
    if hint_clean.is_empty() {
        return None;
    }
    let check_row = |r: &RemoteCodexThreadRow| -> Option<(String, String)> {
        let id = r.id.trim();
        let path = r.rollout_path.trim();
        if id.is_empty()
            || path.is_empty()
            || claimed_ids.contains(id)
            || !same_remote_dir(&r.cwd, cwd)
        {
            return None;
        }
        Some((r.id.clone(), r.rollout_path.clone()))
    };

    let mut exact = Vec::new();
    for r in rows {
        let nm = r.name.as_deref().unwrap_or("").trim();
        if !nm.is_empty() && nm == hint {
            if let Some(hit) = check_row(r) {
                exact.push(hit);
                if exact.len() > 1 {
                    return None;
                }
            }
        }
    }
    if exact.len() == 1 {
        return exact.pop();
    }

    if hint_clean.chars().count() >= 8 {
        let mut prefix = Vec::new();
        for r in rows {
            let nm = r.name.as_deref().unwrap_or("").trim();
            if nm.starts_with(hint_clean) {
                if let Some(hit) = check_row(r) {
                    prefix.push(hit);
                    if prefix.len() > 1 {
                        return None;
                    }
                }
            }
        }
        if prefix.len() == 1 {
            return prefix.pop();
        }
    }
    None
}

fn match_remote_codex_rollout_fallback(
    rollouts: &[RemoteCodexRolloutCandidate],
    cwd: &str,
    claimed_ids: &HashSet<String>,
    min_birth_remote_ms: u64,
) -> Option<(String, String)> {
    let mut hits = Vec::new();
    for r in rollouts {
        if claimed_ids.contains(&r.id) || !same_remote_dir(&r.cwd, cwd) {
            continue;
        }
        let Some(ts_ms) = r.timestamp_ms else {
            continue;
        };
        if !is_post_birth_timestamp(ts_ms, min_birth_remote_ms) {
            continue;
        }
        let mtime_ms = (r.stat.mtime_s.max(0) as u64).saturating_mul(1_000);
        if !is_post_birth_timestamp(mtime_ms, min_birth_remote_ms) {
            continue;
        }
        hits.push((r.id.clone(), r.path.clone()));
        if hits.len() > 1 {
            return None;
        }
    }
    if hits.len() == 1 {
        hits.pop()
    } else {
        None
    }
}

fn match_remote_agy_unlocked(
    remote_home: &str,
    rows: &[RemoteAgyRootRow],
    tr_stats: &HashMap<String, RemoteFileStat>,
    cwd: &str,
    claimed_ids: &HashSet<String>,
    min_birth_remote_ms: u64,
) -> Option<(String, String)> {
    let uri = format!("file://{}", cwd.trim_end_matches('/'));
    let quoted = format!("\"{uri}\"");
    let quoted_slash = format!("\"{uri}/\"");
    let mut hits = Vec::new();
    for r in rows {
        let cid = r.conversation_id.trim();
        if cid.is_empty() || cid.contains('/') || cid.contains("..") || claimed_ids.contains(cid) {
            continue;
        }
        if !r.workspace_uris.contains(&quoted) && !r.workspace_uris.contains(&quoted_slash) {
            continue;
        }
        let Some(tr_path) = resolve_remote_agy_path(remote_home, cid, tr_stats) else {
            continue;
        };
        let Some(st) = tr_stats.get(&tr_path) else {
            continue;
        };
        if r.step_count <= 0 && st.size == 0 {
            continue;
        }
        if let Some(mod_ms) = parse_iso8601_ms(&r.last_modified_time) {
            if !is_post_birth_timestamp(mod_ms, min_birth_remote_ms) {
                continue;
            }
        }
        if let Some(in_ms) = parse_iso8601_ms(&r.last_user_input_time) {
            if !is_post_birth_timestamp(in_ms, min_birth_remote_ms) {
                continue;
            }
        }
        let mtime_ms = (st.mtime_s.max(0) as u64).saturating_mul(1_000);
        if !is_post_birth_timestamp(mtime_ms, min_birth_remote_ms) {
            continue;
        }
        hits.push((cid.to_string(), tr_path));
        if hits.len() > 1 {
            return None;
        }
    }
    if hits.len() == 1 {
        hits.pop()
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// SshMuxNodeProvider (zero-install ControlMaster)
// ---------------------------------------------------------------------------

pub struct SshMuxNodeProvider {
    host_id: HostId,
    default_display_name: String,
    last_display_name: Mutex<String>,
    ownership: NotifyOwnership,
    include_shell_panes: bool,
    push_watch: bool,
    auto_suspend_idle_mins: Option<u64>,
    auto_restore_on_reboot: bool,
    #[allow(dead_code)]
    tmux: Tmux,
    transport: Arc<SshExec>,
    conduit_pool: Arc<SshConduitPool>,
    tmux_bin: String,
    tmux_socket: Option<String>,
    zellij_enabled: bool,
    zellij_bin: String,
    zellij: ZellijMux,
    claude_bin: String,
    codex_bin: String,
    agy_bin: String,
    dsh_bin: String,
    mirror: Arc<RemoteTranscriptMirror>,
    transcript_index: Arc<TranscriptIndexCache>,
    /// Bounds background SSH channels and >64 KiB one-shot `stage_input_files` uploads.
    io_sem: Arc<Semaphore>,
    /// Dedicated interactive SSH lane guard (`dispatch_interactive`, `spawn_session`, `focus_pane`, `close_pane`, `probe_now`).
    interactive_sem: Arc<Semaphore>,
    circuit: Arc<Mutex<HostCircuitBreaker>>,
    discovery: Arc<Mutex<SshDiscoveryState>>,
    staged_cache: Mutex<StagedFileCache>,
    last_sync_ms: AtomicU64,
    last_ping_ms: AtomicU64,
    warm_in_flight: Arc<AtomicBool>,
    sse_activity: Option<SseActivityHandle>,
}

fn is_retryable_conduit_err(err: &TmuxError) -> bool {
    match err {
        TmuxError::Parse(msg) => msg.contains("unexpected EOF"),
        TmuxError::Io { source, .. } => matches!(
            source.kind(),
            std::io::ErrorKind::BrokenPipe
                | std::io::ErrorKind::UnexpectedEof
                | std::io::ErrorKind::ConnectionReset
        ),
        TmuxError::Command {
            code: Some(255),
            stderr,
            ..
        } => {
            let lower = stderr.to_ascii_lowercase();
            lower.contains("broken pipe")
                || lower.contains("controlsocket")
                || lower.contains("control socket")
                || lower.contains("mux_client")
                || lower.contains("unexpected eof")
        }
        _ => false,
    }
}

/// Adaptive fast-ack settle & post-check timing for `SshMuxNodeProvider::dispatch_interactive`.
///
/// Short single-line prompts (`<= 160` chars, no `\n`) use a fast `30 ms` paste settle and
/// `50 ms` post-check (cutting LAN dispatch from ~600 ms to ~90 ms), while longer or multi-line
/// prompts retain full adaptive paste-burst settling (`120 ms` post-check + stuck-paste retry).
pub(crate) fn fast_ssh_dispatch_timings(configured_settle_ms: u64, text: &str) -> (u64, u64) {
    let is_short_single_line =
        !text.contains('\n') && text.chars().count() <= 80 && text.len() <= 160;
    if configured_settle_ms == 0 {
        return (0, 50);
    }
    if is_short_single_line {
        (configured_settle_ms.min(30), 50)
    } else {
        (adaptive_paste_settle_ms(configured_settle_ms, text), 120)
    }
}

impl SshMuxNodeProvider {
    pub fn new(cfg: &NodeConfig, ssh_dir: &Path) -> Self {
        let state_dir = ssh_dir.parent().unwrap_or(ssh_dir).to_path_buf();
        Self::with_shared_caches(
            cfg,
            &state_dir,
            Arc::new(RemoteTranscriptMirror::new(state_dir.clone())),
            Arc::new(TranscriptIndexCache::default()),
        )
    }

    pub fn with_shared_caches(
        cfg: &NodeConfig,
        state_dir: &Path,
        mirror: Arc<RemoteTranscriptMirror>,
        transcript_index: Arc<TranscriptIndexCache>,
    ) -> Self {
        let host_id = HostId::new(cfg.id.trim());
        let display = cfg
            .display_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(host_id.as_str())
            .to_string();
        let ssh_dir = state_dir.join("ssh-cm");
        let control_path =
            ssh_dir.join(format!("cm-{}.sock", sanitize_sock_name(host_id.as_str())));
        let ssh_exec = SshExec::new(cfg.ssh_target.trim(), control_path)
            .with_ssh_bin(cfg.ssh_bin_override())
            .with_connect_timeout_secs(cfg.effective_connect_timeout_secs())
            .with_compression(cfg.compression)
            .with_extra_args(cfg.ssh_args.clone());
        let conduit_pool = Arc::new(SshConduitPool::new(ssh_exec.clone()));
        let transport = Arc::new(ssh_exec);
        let tmux_bin = if cfg.tmux_bin.trim().is_empty() {
            "tmux".to_string()
        } else {
            cfg.tmux_bin.trim().to_string()
        };
        let tmux_socket = {
            let s = cfg.tmux_socket.trim();
            (!s.is_empty()).then(|| s.to_string())
        };
        let tmux = Tmux::with_transport(
            PathBuf::from(&tmux_bin),
            tmux_socket.clone(),
            transport.clone(),
        );
        let zellij_bin = {
            let z = cfg.zellij_bin.trim();
            if z.is_empty() {
                "zellij".to_string()
            } else {
                z.to_string()
            }
        };
        let zellij = ZellijMux::with_transport(PathBuf::from(&zellij_bin), transport.clone());
        Self {
            circuit: Arc::new(Mutex::new(HostCircuitBreaker::new(host_id.as_str()))),
            host_id,
            last_display_name: Mutex::new(display.clone()),
            default_display_name: display,
            ownership: cfg.effective_ownership(),
            include_shell_panes: cfg.include_shell_panes,
            push_watch: cfg.push_watch,
            auto_suspend_idle_mins: cfg.auto_suspend_idle_mins.filter(|&m| m > 0),
            auto_restore_on_reboot: cfg.auto_restore_on_reboot,
            tmux,
            transport,
            conduit_pool,
            tmux_bin,
            tmux_socket,
            zellij_enabled: cfg.zellij_enabled,
            zellij_bin,
            zellij,
            claude_bin: cfg.agent_bin(AgentKind::Claude),
            codex_bin: cfg.agent_bin(AgentKind::Codex),
            agy_bin: cfg.agent_bin(AgentKind::Agy),
            dsh_bin: cfg.agent_bin(AgentKind::Dsh),
            mirror,
            transcript_index,
            io_sem: Arc::new(Semaphore::new(SSH_BG_MAX_CONCURRENT)),
            interactive_sem: Arc::new(Semaphore::new(SSH_INTERACTIVE_MAX_CONCURRENT)),
            discovery: Arc::new(Mutex::new(SshDiscoveryState::default())),
            staged_cache: Mutex::new(StagedFileCache::default()),
            last_sync_ms: AtomicU64::new(RTT_UNSET),
            last_ping_ms: AtomicU64::new(0),
            warm_in_flight: Arc::new(AtomicBool::new(false)),
            sse_activity: None,
        }
    }

    pub(crate) fn with_sse_activity(mut self, sse_activity: Option<SseActivityHandle>) -> Self {
        self.sse_activity = sse_activity;
        self
    }

    pub fn conduit_pool(&self) -> &Arc<SshConduitPool> {
        &self.conduit_pool
    }

    #[cfg(test)]
    fn with_zellij_transport(mut self, transport: Arc<dyn ExecTransport>) -> Self {
        self.zellij = ZellijMux::with_transport(PathBuf::from(&self.zellij_bin), transport);
        self
    }

    #[cfg(test)]
    fn with_tmux_transport(mut self, transport: Arc<dyn ExecTransport>) -> Self {
        self.tmux = Tmux::with_transport(
            PathBuf::from(&self.tmux_bin),
            self.tmux_socket.clone(),
            transport,
        );
        self
    }

    async fn exec_conduit_idempotent(
        &self,
        lane: ConduitLane,
        script: &str,
        stdin: Option<&[u8]>,
        timeout: Duration,
    ) -> Result<starfane_tmux::ExecBytesOutput, TmuxError> {
        match self
            .conduit_pool
            .exec_bytes(lane, script, stdin, timeout)
            .await
        {
            Ok(out) => Ok(out),
            Err(err) if is_retryable_conduit_err(&err) => {
                self.conduit_pool
                    .exec_bytes(lane, script, stdin, timeout)
                    .await
            }
            Err(err) => Err(err),
        }
    }

    async fn maybe_refresh_rtt(&self, force: bool) {
        let now_ms = id::now_ms();
        if !force && self.transport.rtt_ms().is_some() {
            let last = self.last_ping_ms.load(Ordering::Acquire);
            if now_ms.saturating_sub(last) < SSH_PING_INTERVAL_MS {
                return;
            }
        }
        match self.conduit_pool.ping(SSH_PING_TIMEOUT).await {
            Ok(_) => {
                self.last_ping_ms.store(id::now_ms(), Ordering::Release);
            }
            Err(e) => {
                log::debug!("ssh {} conduit ping skipped/failed: {e}", self.host_id);
            }
        }
    }

    fn extra_agent_bin_names(&self) -> String {
        let mut names = Vec::new();
        for raw in [
            &self.claude_bin,
            &self.codex_bin,
            &self.agy_bin,
            &self.dsh_bin,
        ] {
            let base = Path::new(raw)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(raw)
                .trim()
                .to_ascii_lowercase();
            if !base.is_empty()
                && !matches!(base.as_str(), "claude" | "codex" | "agy" | "dsh" | "sh")
                && base
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
                && !names.contains(&base)
            {
                names.push(base);
            }
        }
        names.join(" ")
    }

    fn tmux_cmd_prefix(&self) -> String {
        match &self.tmux_socket {
            Some(s) => format!(
                "{} -L {}",
                shell_single_quote(&self.tmux_bin),
                shell_single_quote(s)
            ),
            None => shell_single_quote(&self.tmux_bin),
        }
    }

    fn agent_bin(&self, agent: AgentKind) -> &str {
        match agent {
            AgentKind::Claude => &self.claude_bin,
            AgentKind::Codex => &self.codex_bin,
            AgentKind::Agy => &self.agy_bin,
            AgentKind::Dsh => &self.dsh_bin,
            AgentKind::Shell => "sh",
        }
    }

    fn ensure_zellij_enabled(&self) -> Result<(), ApiError> {
        if self.zellij_enabled {
            Ok(())
        } else {
            Err(ApiError::bad_request(format!(
                "zellij is disabled on ssh node {}",
                self.host_id
            )))
        }
    }

    fn map_zellij_error(&self, op: &str, err: TmuxError) -> ApiError {
        match err {
            TmuxError::InvalidRequest(m) | TmuxError::InvalidText(m) => ApiError::bad_request(m),
            TmuxError::Command {
                code, ref stderr, ..
            } if code != Some(255) && stderr_means_zellij_not_found(stderr) => ApiError::not_found(
                format!("ssh {} zellij {op}: {}", self.host_id, stderr.trim()),
            ),
            other => ApiError::new(
                ErrorCode::Unavailable,
                format!("ssh {} zellij {op}: {other}", self.host_id),
            ),
        }
    }

    async fn run_zellij_blocking<T, F>(
        &self,
        sem: &Arc<Semaphore>,
        op: &str,
        check_circuit: bool,
        f: F,
    ) -> Result<T, ApiError>
    where
        T: Send + 'static,
        F: FnOnce(ZellijMux) -> Result<T, TmuxError> + Send + 'static,
    {
        self.ensure_zellij_enabled()?;
        if check_circuit {
            let cb = self.circuit.lock().unwrap_or_else(|p| p.into_inner());
            cb.fast_fail_if_offline(&self.host_id, id::now_ms())?;
        }
        let _permit = sem
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| ApiError::internal("ssh semaphore closed"))?;
        let zj = self.zellij.clone();
        let res = tokio::task::spawn_blocking(move || f(zj))
            .await
            .map_err(|e| ApiError::internal(format!("ssh zellij {op} join: {e}")))?;
        match res {
            Ok(val) => {
                self.circuit
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .record_success();
                Ok(val)
            }
            Err(err) => {
                if is_ssh_transport_tmux_error(&err) {
                    self.circuit
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .record_failure(id::now_ms(), err.to_string());
                }
                Err(self.map_zellij_error(op, err))
            }
        }
    }

    /// Build the ultra-lean single-RTT POSIX `/bin/sh` v3 compound discovery script
    /// (`360ms / 322KB -> ~35–55ms / <6KB`):
    /// 1. Single-pass wrap-safe fixed-point `awk` process-tree filter seeded with tmux pane PIDs
    ///    (handling OS PID wrap-around where `child_pid < parent_pid`), emitting ONLY pane
    ///    descendants + agent processes plus `AGENT_PANES`, `AGY_PIDS`, and `CX_RESUMES`.
    /// 2. Skips `tmux capture-pane` for non-agent shell panes when `include_shell_panes == false`,
    ///    and skips unchanged cached panes with zero synchronized `TAIL_CACHE_MAX_TICKS` cliff.
    /// 3. Single batched OS-native `stat` (`SF_STAT_MODE`: `stat -f` on BSD/macOS, `stat -c` on GNU).
    /// 4. Skips macOS `lsof -p` for already-resolved `(pid, birth_s)` AGY processes.
    /// 5. Appends inline `<= 64 KiB` hot transcript deltas (`__SF_HOT_DELTA__`) for up to 3 active
    ///    sessions in `__SF_SEC_HOT_DELTAS__` (0 extra SSH round-trips during live streaming).
    #[allow(clippy::too_many_arguments)]
    fn compound_discover_script_v3(
        &self,
        cached_tail_fps: &[String],
        prev_agy_db_sig: Option<&str>,
        prev_codex_db_sig: Option<&str>,
        known_tr_paths: &[String],
        resolved_agy_pids: &[(u32, u64)],
        force_capture_panes: &[String],
        hot_cursors: &[(String, u64, u64)],
    ) -> String {
        build_compound_discover_script_v3(
            &self.tmux_cmd_prefix(),
            self.include_shell_panes,
            self.zellij_enabled,
            &self.zellij_bin,
            &self.extra_agent_bin_names(),
            cached_tail_fps,
            prev_agy_db_sig,
            prev_codex_db_sig,
            known_tr_paths,
            resolved_agy_pids,
            force_capture_panes,
            hot_cursors,
        )
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn build_compound_discover_script_v3(
    tmux_cmd: &str,
    include_shell_panes: bool,
    zellij_enabled: bool,
    zellij_bin: &str,
    extra_agent_bin_names: &str,
    cached_tail_fps: &[String],
    prev_agy_db_sig: Option<&str>,
    prev_codex_db_sig: Option<&str>,
    known_tr_paths: &[String],
    resolved_agy_pids: &[(u32, u64)],
    force_capture_panes: &[String],
    hot_cursors: &[(String, u64, u64)],
) -> String {
    {
        let pane_fmt = shell_single_quote(starfane_tmux::PANE_FORMAT);
        let prev_agy = shell_single_quote(prev_agy_db_sig.unwrap_or(""));
        let prev_cx = shell_single_quote(prev_codex_db_sig.unwrap_or(""));
        let include_shells_flag = if include_shell_panes { "1" } else { "0" };
        let zj_enabled_flag = if zellij_enabled { "1" } else { "0" };
        let zj_bin_q = shell_single_quote(zellij_bin);
        let extra_bins_q = shell_single_quote(extra_agent_bin_names);

        let skip_agy_str = resolved_agy_pids
            .iter()
            .map(|(pid, birth_s)| format!("{pid}:{birth_s}"))
            .collect::<Vec<_>>()
            .join(" ");
        let skip_agy_q = shell_single_quote(&skip_agy_str);

        let force_panes_str = force_capture_panes
            .iter()
            .filter(|p| {
                (p.starts_with('%') && p[1..].bytes().all(|b| b.is_ascii_digit()))
                    || (is_zellij_pane_id(p)
                        && !p.chars().any(|c| c.is_whitespace() || c.is_control()))
            })
            .cloned()
            .collect::<Vec<_>>()
            .join(" ");
        let force_panes_q = shell_single_quote(&force_panes_str);

        let mut fp_cases = String::new();
        for fp in cached_tail_fps {
            fp_cases.push_str(&format!("    {}) return 0 ;;\n", shell_single_quote(fp)));
        }

        let mut known_tr_lines = String::new();
        for p in known_tr_paths {
            if !p.contains('\n') && !p.contains('\r') {
                known_tr_lines.push_str(&format!("sf_add_tr_stat {}\n", shell_single_quote(p)));
            }
        }

        let mut hot_delta_lines = String::new();
        for (path, ino, off) in hot_cursors.iter().take(SSH_HOT_CURSOR_MAX) {
            if !path.contains('\n') && !path.contains('\r') {
                hot_delta_lines.push_str(&format!(
                    "sf_hot_delta {} {} {}\n",
                    shell_single_quote(path),
                    ino,
                    off
                ));
            }
        }

        format!(
            r#"{bootstrap}{sf_stat}
SF_TAB=$(printf '\t')
SF_US=$(printf '\037')
SF_INCLUDE_SHELLS={include_shells}
ZJ_ENABLED={zj_enabled}
ZJ_BIN={zj_bin}
SF_FORCE_PANES={force_panes}
SF_SKIP_AGY={skip_agy}
SF_EXTRA_BINS={extra_bins}
SF_TR_PATHS=""
sf_add_tr_stat() {{
  [ -n "$1" ] || return 0
  case "
$SF_TR_PATHS
" in
    *"
$1
"*) return 0 ;;
  esac
  if [ -z "$SF_TR_PATHS" ]; then
    SF_TR_PATHS="$1"
  else
    SF_TR_PATHS="$SF_TR_PATHS
$1"
  fi
}}
sf_tail_cached() {{
  case "$1" in
{fp_cases}    *) return 1 ;;
  esac
}}
sf_hot_delta() {{
  _hp="$1"; _hino="$2"; _hoff="$3"
  [ -f "$_hp" ] && [ ! -L "$_hp" ] || return 0
  set -- $(sf_stat "$_hp")
  _cino="$1"; _csz="$2"; _cmt="$3"
  [ -n "$_csz" ] && [ "$_csz" -ge 0 ] 2>/dev/null || return 0
  if [ "$_hino" -ne 0 ] && [ "$_cino" -ne "$_hino" ]; then return 0; fi
  _dlen=$((_csz - _hoff))
  if [ "$_dlen" -gt 0 ] && [ "$_dlen" -le {max_inline} ]; then
    _b64=$(tail -c +"$((_hoff + 1))" "$_hp" 2>/dev/null | head -c "$_dlen" | base64 2>/dev/null | tr -d '\r\n')
    if [ -n "$_b64" ]; then
      printf '__SF_HOT_DELTA__ %s %s %s %s %s %s\n%s\n' "$_cino" "$_csz" "$_cmt" "$_hoff" "$_dlen" "$_hp" "$_b64"
    fi
  fi
}}

REMOTE_NOW_S=$(date +%s)
printf '{sec_meta}\n'
printf 'REMOTE_NOW_S=%s\n' "$REMOTE_NOW_S"
printf 'REMOTE_HOME=%s\n' "$HOME"
_sf_avail=""
for _ag in claude codex agy dsh; do
  if command -v "$_ag" >/dev/null 2>&1 || [ "$_ag" = "dsh" -a -x "/Applications/DeepSeek Harness.app/Contents/Resources/runtime/cli/bin/dsh" ]; then
    _sf_avail="${{_sf_avail}}${{_sf_avail:+,}}$_ag"
  fi
done
printf 'AVAIL_AGENTS=%s\n' "$_sf_avail"

printf '\n{sec_panes}\n'
PANES_OUT=$({tmux} list-panes -a -F {pane_fmt} 2>/dev/null || true)
[ -n "$PANES_OUT" ] && printf '%s\n' "$PANES_OUT"

_agent_panes=""
_agy_pids=""
_cx_resumes=""
AWK_OUT=$(
  {{
    [ -n "$PANES_OUT" ] && printf '%s\n' "$PANES_OUT"
    printf '__SF_AWK_PS__\n'
    LC_ALL=C ps -eo pid=,ppid=,etime=,args= 2>/dev/null || true
  }} | LC_ALL=C awk -v NOW_S="$REMOTE_NOW_S" -v SKIP_AGY="$SF_SKIP_AGY" -v EXTRA_BINS="$SF_EXTRA_BINS" '
  function etime_secs(s,    d, parts, n, rest) {{
    d = 0
    rest = s
    if (index(rest, "-") > 0) {{
      n = split(rest, parts, "-")
      d = parts[1] + 0
      rest = parts[2]
    }}
    n = split(rest, parts, ":")
    if (n == 2) return d * 86400 + (parts[1] + 0) * 60 + (parts[2] + 0)
    if (n == 3) return d * 86400 + (parts[1] + 0) * 3600 + (parts[2] + 0) * 60 + (parts[3] + 0)
    return -1
  }}
  BEGIN {{
    mode = 0
    ns = split(SKIP_AGY, sa, /[ \t]+/)
    for (i = 1; i <= ns; i++) {{
      if (split(sa[i], kv, ":") == 2) {{
        sp = kv[1] + 0
        if (sp > 0) {{
          has_skip_agy[sp] = 1
          skip_agy_birth[sp] = kv[2] + 0
        }}
      }}
    }}
    ne = split(EXTRA_BINS, eb, /[ \t]+/)
    for (i = 1; i <= ne; i++) {{
      if (eb[i] != "") extra_bin[tolower(eb[i])] = 1
    }}
  }}
  $0 == "__SF_AWK_PS__" {{ mode = 1; next }}
  mode == 0 {{
    if ($0 == "") next
    n = split($0, f, "\t")
    if (n < 7) n = split($0, f, "\037")
    if (n < 7) {{
      s = $0
      gsub(/\\037/, "\t", s)
      n = split(s, f, "\t")
    }}
    if (n >= 7 && substr(f[1], 1, 1) == "%") {{
      pid = f[6] + 0
      if (pid > 0) {{
        pane_root[pid] = f[1]
        pane_cmd[f[1]] = f[7]
        in_tree[pid] = 1
        owner[pid] = f[1]
      }}
    }}
    next
  }}
  {{
    line = $0
    sub(/^[ \t]+/, "", line)
    if (line == "") next
    p = $1 + 0
    pp = $2 + 0
    if (p <= 0) next
    pids[++cnt] = p
    ppid[p] = pp
    etime_raw[p] = $3
    cmd[p] = $4
    raw[p] = line
  }}
  END {{
    changed = 1
    while (changed) {{
      changed = 0
      for (i = 1; i <= cnt; i++) {{
        p = pids[i]
        if (!in_tree[p] && in_tree[ppid[p]]) {{
          in_tree[p] = 1
          owner[p] = owner[ppid[p]]
          changed = 1
        }}
      }}
    }}
    for (i = 1; i <= cnt; i++) {{
      p = pids[i]
      line = raw[p]
      b = cmd[p]
      sub(/^.*\//, "", b)
      bl = tolower(b)
      ll = tolower(line)
      is_agent = 0
      is_agy = 0
      if (bl != "starfane" && bl != "baton" && index(ll, "starfane mcp") == 0 && index(ll, "baton mcp") == 0) {{
        if (bl == "claude" || bl == "codex" || bl == "agy" || bl == "dsh" || (bl in extra_bin) || bl ~ /^[0-9]+\.[0-9]+\.[0-9]+$/) {{
          is_agent = 1
          if (bl == "agy") is_agy = 1
        }} else if (bl == "node" || bl == "sh" || bl == "bash" || bl == "zsh" || bl == "dash" || bl == "python" || bl == "python3" || bl == "bun" || bl == "deno") {{
          if (ll ~ /(^|[ \t\/])claude([ \t]|$)/ || ll ~ /(^|[ \t\/])codex([ \t]|$)/ || ll ~ /(^|[ \t\/])dsh([ \t]|$)/ || index(ll, "dsh-bridge") > 0 || index(ll, "dsh-session") > 0) {{
            is_agent = 1
          }}
          if (ll ~ /(^|[ \t\/])agy([ \t]|$)/) {{
            is_agent = 1
            is_agy = 1
          }}
        }}
      }}
      if (in_tree[p] || is_agent) {{
        print "PS\t" line
      }}
      if (in_tree[p] && is_agent && owner[p] != "") {{
        agent_panes[owner[p]] = 1
      }}
      if (is_agy) {{
        skip = 0
        if (has_skip_agy[p] && NOW_S > 0) {{
          es = etime_secs(etime_raw[p])
          if (es >= 0) {{
            est_b = NOW_S - es
            diff = est_b - skip_agy_birth[p]
            if (diff < 0) diff = -diff
            if (diff <= 5) skip = 1
          }}
        }}
        if (!skip) agy_pids[p] = 1
      }}
      if (index(line, "codex") > 0 && index(line, "resume ") > 0) {{
        nt = split(line, toks, /[ \t]+/)
        for (k = 1; k < nt; k++) {{
          if (toks[k] == "resume") {{
            u = toks[k + 1]
            gsub(/["\047]/, "", u)
            if (length(u) >= 16 && u ~ /^[0-9A-Fa-f-]+$/) {{
              cx_res[u] = 1
            }}
          }}
        }}
      }}
    }}
    for (rpid in pane_root) {{
      pid_str = pane_root[rpid]
      pc = tolower(pane_cmd[pid_str])
      sub(/^.*\//, "", pc)
      if (pc == "claude" || pc == "codex" || pc == "agy" || pc == "dsh" || (pc in extra_bin) || pc ~ /^[0-9]+\.[0-9]+\.[0-9]+$/) {{
        agent_panes[pid_str] = 1
      }}
    }}
    ap = ""
    for (pid_str in agent_panes) ap = (ap == "" ? pid_str : ap " " pid_str)
    print "AGENT_PANES\t" ap
    ag = ""
    for (p in agy_pids) ag = (ag == "" ? p : ag " " p)
    print "AGY_PIDS\t" ag
    cx = ""
    for (u in cx_res) cx = (cx == "" ? u : cx " " u)
    print "CX_RESUMES\t" cx
  }}
  '
)

printf '\n{sec_ps}\n'
if [ -n "$AWK_OUT" ]; then
  while IFS="$SF_TAB" read -r _tag _rest; do
    case "$_tag" in
      PS) printf '%s\n' "$_rest" ;;
      AGENT_PANES) _agent_panes="$_rest" ;;
      AGY_PIDS) _agy_pids="$_rest" ;;
      CX_RESUMES) _cx_resumes="$_rest" ;;
    esac
  done <<__SF_AWK_EOF__
$AWK_OUT
__SF_AWK_EOF__
fi

printf '\n{sec_tails}\n'
if [ -n "$PANES_OUT" ]; then
  _want_panes=" $_agent_panes $SF_FORCE_PANES "
  PANES_US=$(printf '%s\n' "$PANES_OUT" | LC_ALL=C tr '\t' '\037')
  while IFS="$SF_US" read -r _p_id _s_n _w_i _w_x _p_x _p_p _p_cmd _p_cwd _p_a _w_a _s_a _p_mode _p_dead _p_syn _p_alt _p_cx _p_cy _p_wn _p_sg _p_hs _p_ph; do
    case "$_p_id" in %*) ;; *) continue ;; esac
    [ "$_p_dead" = "1" ] && continue
    [ "$_p_mode" = "1" ] && continue
    if [ "$SF_INCLUDE_SHELLS" = "0" ]; then
      case "$_want_panes" in
        *" $_p_id "*) ;;
        *) continue ;;
      esac
    fi
    _fp="${{_p_id}}|${{_p_hs}}|${{_p_cx}}|${{_p_cy}}|${{_p_mode}}|${{_p_cmd}}"
    if sf_tail_cached "$_fp"; then
      continue
    fi
    printf '__SF_TAIL_BEGIN__ %s\n' "$_p_id"
    {tmux} capture-pane -p -J -t "$_p_id" -S -64 2>/dev/null || true
    printf '\n__SF_TAIL_END__ %s\n' "$_p_id"
  done <<__SF_PANES_EOF__
$PANES_US
__SF_PANES_EOF__
fi

printf '\n{sec_resolve}\n'
# 1. Claude: live-PID (~/.claude/sessions/<pid>.json) + transcript stats
if [ -d "$HOME/.claude/sessions" ]; then
  for _cf in "$HOME"/.claude/sessions/*.json; do
    [ -f "$_cf" ] && [ ! -L "$_cf" ] || continue
    _base=${{_cf##*/}}
    _pid=${{_base%.json}}
    case "$_pid" in ''|*[!0-9]*) continue ;; esac
    kill -0 "$_pid" 2>/dev/null || continue
    _cjson=$(head -c 2048 "$_cf" 2>/dev/null | tr '\n\r' '  ')
    printf 'CLAUDE_SESS %s %s\n%s\n' "$_pid" "$(sf_stat "$_cf")" "$_cjson"
    _sid=$(printf '%s' "$_cjson" | sed -n 's/.*"sessionId"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' | head -n 1)
    case "$_sid" in
      ''|*/*|*..*) ;;
      *)
        for _tp in "$HOME"/.claude/projects/*/"$_sid.jsonl"; do
          [ -f "$_tp" ] && [ ! -L "$_tp" ] && sf_add_tr_stat "$_tp"
        done
        ;;
    esac
  done
fi

# 2. AGY: Linux /proc/$pid/fd fast-path (macOS lsof fallback, skipped for already-resolved PIDs) + optional sqlite3
if [ -n "$_agy_pids" ]; then
  if [ -d /proc ]; then
    for _ap in $_agy_pids; do
      [ -d "/proc/$_ap/fd" ] || continue
      for _fd in "/proc/$_ap/fd"/*; do
        _tgt=$(readlink "$_fd" 2>/dev/null || ls -l "$_fd" 2>/dev/null | sed 's/.* -> //')
        case "$_tgt" in
          *"/presence/"*.lock)
            printf 'AGY_LOCK %s %s\n' "$_ap" "$_tgt"
            _ab=${{_tgt##*/}}
            _acid=${{_ab%.lock}}
            case "$_acid" in
              ''|*/*|*..*) ;;
              *)
                _atr="$HOME/.gemini/antigravity-cli/brain/$_acid/.system_generated/logs/transcript.jsonl"
                [ -f "$_atr" ] && [ ! -L "$_atr" ] && sf_add_tr_stat "$_atr"
                _aftr="$HOME/.gemini/antigravity-cli/brain/$_acid/.system_generated/logs/transcript_full.jsonl"
                [ -f "$_aftr" ] && [ ! -L "$_aftr" ] && sf_add_tr_stat "$_aftr"
                ;;
            esac
            ;;
        esac
      done
    done
  elif command -v lsof >/dev/null 2>&1; then
    _csv=$(printf '%s' "$_agy_pids" | tr ' ' ',' | sed 's/^,//;s/,$//;s/,,*/,/g')
    if [ -n "$_csv" ]; then
      _lsof_out=$(lsof -n -P -Fpn -p "$_csv" 2>/dev/null || true)
      if [ -n "$_lsof_out" ]; then
        printf 'AGY_LSOF_BEGIN\n%s\nAGY_LSOF_END\n' "$_lsof_out"
        while IFS= read -r _ll; do
          case "$_ll" in
            n*"/presence/"*.lock)
              _ab=${{_ll##*/}}
              _acid=${{_ab%.lock}}
              case "$_acid" in
                ''|*/*|*..*) ;;
                *)
                  _atr="$HOME/.gemini/antigravity-cli/brain/$_acid/.system_generated/logs/transcript.jsonl"
                  [ -f "$_atr" ] && [ ! -L "$_atr" ] && sf_add_tr_stat "$_atr"
                  _aftr="$HOME/.gemini/antigravity-cli/brain/$_acid/.system_generated/logs/transcript_full.jsonl"
                  [ -f "$_aftr" ] && [ ! -L "$_aftr" ] && sf_add_tr_stat "$_aftr"
                  ;;
              esac
              ;;
          esac
        done <<__SF_LSOF_EOF__
$_lsof_out
__SF_LSOF_EOF__
      fi
    fi
  fi
fi

_agy_db="$HOME/.gemini/antigravity-cli/conversation_summaries.db"
if [ -f "$_agy_db" ] && [ ! -L "$_agy_db" ]; then
  _agy_sig="$(sf_stat "$_agy_db")|$(sf_stat "${{_agy_db}}-wal")"
  printf 'AGY_DB_SIG %s\n' "$_agy_sig"
  if [ "$_agy_sig" != {prev_agy} ] && command -v sqlite3 >/dev/null 2>&1; then
    _agy_sql="SELECT conversation_id, REPLACE(REPLACE(COALESCE(workspace_uris,''),char(10),' '),char(13),' '), COALESCE(status,''), COALESCE(last_modified_time,''), COALESCE(last_user_input_time,''), COALESCE(step_count,0) FROM conversation_summaries WHERE nesting_depth = 0 AND COALESCE(killed,0) = 0 ORDER BY last_modified_time DESC LIMIT 120;"
    _agy_roots=$(sqlite3 -readonly -separator "$SF_US" "$_agy_db" "$_agy_sql" 2>/dev/null || sqlite3 -separator "$SF_US" "file:${{_agy_db}}?immutable=1" "$_agy_sql" 2>/dev/null || true)
    printf 'AGY_DB_ROOTS_BEGIN\n%s\nAGY_DB_ROOTS_END\n' "$_agy_roots"
    _agy_cols=$(sqlite3 -readonly "$_agy_db" "PRAGMA table_info(conversation_summaries);" 2>/dev/null || sqlite3 "file:${{_agy_db}}?immutable=1" "PRAGMA table_info(conversation_summaries);" 2>/dev/null || true)
    _agy_nfi_expr="0"
    case "$_agy_cols" in
      *"|not_fully_idle|"*) _agy_nfi_expr="COALESCE(not_fully_idle,0)" ;;
    esac
    _agy_csql="SELECT conversation_id, COALESCE(parent_conversation_id,''), REPLACE(REPLACE(COALESCE(agent_name,''),char(10),' '),char(13),' '), COALESCE(status,''), COALESCE(killed,0), COALESCE(last_modified_time,''), ${{_agy_nfi_expr}} FROM conversation_summaries WHERE nesting_depth >= 1 AND parent_conversation_id != '' ORDER BY last_modified_time DESC LIMIT 500;"
    _agy_kids=$(sqlite3 -readonly -separator "$SF_US" "$_agy_db" "$_agy_csql" 2>/dev/null || sqlite3 -separator "$SF_US" "file:${{_agy_db}}?immutable=1" "$_agy_csql" 2>/dev/null || true)
    printf 'AGY_DB_CHILDREN_BEGIN\n%s\nAGY_DB_CHILDREN_END\n' "$_agy_kids"
    _rcnt=0
    while IFS="$SF_US" read -r _rcid _rrest; do
      case "$_rcid" in ''|*/*|*..*) continue ;; esac
      _rcnt=$((_rcnt + 1))
      [ "$_rcnt" -gt 30 ] && break
      _atr="$HOME/.gemini/antigravity-cli/brain/$_rcid/.system_generated/logs/transcript.jsonl"
      [ -f "$_atr" ] && [ ! -L "$_atr" ] && sf_add_tr_stat "$_atr"
    done <<__SF_AGY_R_EOF__
$_agy_roots
__SF_AGY_R_EOF__
    _kcnt=0
    while IFS="$SF_US" read -r _kcid _krest; do
      case "$_kcid" in ''|*/*|*..*) continue ;; esac
      _kcnt=$((_kcnt + 1))
      [ "$_kcnt" -gt 30 ] && break
      _ktr="$HOME/.gemini/antigravity-cli/brain/$_kcid/.system_generated/logs/transcript.jsonl"
      [ -f "$_ktr" ] && [ ! -L "$_ktr" ] && sf_add_tr_stat "$_ktr"
    done <<__SF_AGY_K_EOF__
$_agy_kids
__SF_AGY_K_EOF__
  fi
fi

# 3. Codex: exact resume UUID + optional sqlite3 state_5.sqlite + pure-POSIX zero-sqlite3 fallback
for _ru in $_cx_resumes; do
  for _rf in "$HOME"/.codex/sessions/*/*/*/*"$_ru".jsonl; do
    [ -f "$_rf" ] && [ ! -L "$_rf" ] || continue
    printf 'CODEX_RESUME %s %s\n' "$_ru" "$_rf"
    sf_add_tr_stat "$_rf"
  done
done

_cx_db="$HOME/.codex/state_5.sqlite"
_cx_used_sql=0
if [ -f "$_cx_db" ] && [ ! -L "$_cx_db" ] && command -v sqlite3 >/dev/null 2>&1; then
  _cx_sig="$(sf_stat "$_cx_db")|$(sf_stat "${{_cx_db}}-wal")"
  printf 'CODEX_DB_SIG %s\n' "$_cx_sig"
  _cx_used_sql=1
  if [ "$_cx_sig" != {prev_cx} ]; then
    _cx_sql="SELECT id, COALESCE(rollout_path,''), COALESCE(cwd,''), REPLACE(REPLACE(COALESCE(name,''),char(10),' '),char(13),' '), COALESCE(created_at,0), COALESCE(updated_at,0) FROM threads WHERE rollout_path IS NOT NULL AND rollout_path != '' ORDER BY COALESCE(archived,0) ASC, updated_at DESC LIMIT 500;"
    _cx_rows=$(sqlite3 -readonly -separator "$SF_US" "$_cx_db" "$_cx_sql" 2>/dev/null || sqlite3 -separator "$SF_US" "file:${{_cx_db}}?immutable=1" "$_cx_sql" 2>/dev/null || true)
    printf 'CODEX_DB_BEGIN\n%s\nCODEX_DB_END\n' "$_cx_rows"
    _ccnt=0
    while IFS="$SF_US" read -r _cid _crp _crest; do
      [ -n "$_crp" ] || continue
      _ccnt=$((_ccnt + 1))
      [ "$_ccnt" -gt 30 ] && break
      [ -f "$_crp" ] && [ ! -L "$_crp" ] && sf_add_tr_stat "$_crp"
    done <<__SF_CX_R_EOF__
$_cx_rows
__SF_CX_R_EOF__
  fi
fi

if [ "$_cx_used_sql" = "0" ] && [ -d "$HOME/.codex/sessions" ]; then
  _day_dirs=$(for _d in "$HOME"/.codex/sessions/*/*/*; do [ -d "$_d" ] && printf '%s\n' "$_d"; done | LC_ALL=C sort -r | head -n 2)
  _rcnt=0
  if [ -n "$_day_dirs" ]; then
    while IFS= read -r _dd; do
      [ -d "$_dd" ] || continue
      _rfiles=$(ls -1t "$_dd"/*.jsonl 2>/dev/null | head -n 20 || true)
      [ -n "$_rfiles" ] || continue
      while IFS= read -r _rf; do
        [ -f "$_rf" ] && [ ! -L "$_rf" ] || continue
        _rcnt=$((_rcnt + 1))
        [ "$_rcnt" -gt 20 ] && break
        _rst=$(sf_stat "$_rf")
        _rhdr=$(head -n 1 "$_rf" 2>/dev/null | head -c 2048 | tr '\n\r' '  ')
        printf 'CODEX_ROLLOUT %s %s\n%s\n' "$_rst" "$_rf" "$_rhdr"
        sf_add_tr_stat "$_rf"
      done <<__SF_CX_F_EOF__
$_rfiles
__SF_CX_F_EOF__
      [ "$_rcnt" -gt 20 ] && break
    done <<__SF_CX_D_EOF__
$_day_dirs
__SF_CX_D_EOF__
  fi
fi

# 4. DeepSeek Harness (DSH): recent $HOME/.dsh/sessions/*/*/session.v4.jsonl.zstd
if [ -d "$HOME/.dsh/sessions" ]; then
  _dsh_files=$(ls -1t "$HOME"/.dsh/sessions/*/*/session.v4.jsonl.zstd 2>/dev/null | head -n 40 || true)
  if [ -n "$_dsh_files" ]; then
    while IFS= read -r _df; do
      [ -f "$_df" ] && [ ! -L "$_df" ] || continue
      printf 'DSH_ZSTD %s\n' "$_df"
      sf_add_tr_stat "$_df"
    done <<__SF_DSH_F_EOF__
$_dsh_files
__SF_DSH_F_EOF__
  fi
fi

{known_tr_lines}
printf '\n{sec_tr_stats}\n'
if [ -n "$SF_TR_PATHS" ]; then
  _valid_tr=""
  while IFS= read -r _tp; do
    [ -n "$_tp" ] && [ -f "$_tp" ] && [ ! -L "$_tp" ] || continue
    if [ -z "$_valid_tr" ]; then
      _valid_tr="$_tp"
    else
      _valid_tr="$_valid_tr
$_tp"
    fi
  done <<__SF_TR_EOF__
$SF_TR_PATHS
__SF_TR_EOF__
  if [ -n "$_valid_tr" ]; then
    _old_ifs="$IFS"
    IFS='
'
    set -f
    set -- $_valid_tr
    set +f
    IFS="$_old_ifs"
    sf_batch_stat "$@"
  fi
fi

printf '\n{sec_hot_deltas}\n'
{hot_delta_lines}
printf '\n{sec_zellij}\n'
if [ "$ZJ_ENABLED" = "1" ] && command -v "$ZJ_BIN" >/dev/null 2>&1; then
  sf_zj_run() {{
    if command -v timeout >/dev/null 2>&1; then
      timeout 2 "$ZJ_BIN" "$@" 2>/dev/null
    else
      "$ZJ_BIN" "$@" 2>/dev/null
    fi
  }}
  _zj_ls=$(sf_zj_run list-sessions -n || true)
  if [ -n "$_zj_ls" ]; then
    printf '%s\n' "$_zj_ls" | while IFS= read -r _zj_line; do
      case "$_zj_line" in
        ""|*EXITED*|"No active zellij"*|"No sessions"*) continue ;;
      esac
      set -f
      set -- $_zj_line
      set +f
      _zj_sess="$1"
      case "$_zj_sess" in
        ""|-*|*/*|*:*|*\\*) continue ;;
      esac
      printf 'ZJ_SESS:%s\n' "$_zj_sess"
      _zj_tabs=$(sf_zj_run -s "$_zj_sess" action list-tabs --all --json | tr '\r\n' '  ' || true)
      [ -n "$_zj_tabs" ] && printf 'ZJ_TABS:%s\t%s\n' "$_zj_sess" "$_zj_tabs"
      _zj_panes=$(sf_zj_run -s "$_zj_sess" action list-panes --all --json | tr '\r\n' '  ' || true)
      [ -n "$_zj_panes" ] && printf 'ZJ_PANES:%s\t%s\n' "$_zj_sess" "$_zj_panes"
      _zj_cli_b64=$(sf_zj_run -s "$_zj_sess" action list-clients | base64 2>/dev/null | tr -d '\r\n' || true)
      [ -n "$_zj_cli_b64" ] && printf 'ZJ_CLIENTS:%s\t%s\n' "$_zj_sess" "$_zj_cli_b64"
      if [ -n "$_zj_panes" ]; then
        _zj_want_ids=$(printf '%s\n' "$_zj_panes" | LC_ALL=C awk -v INC="$SF_INCLUDE_SHELLS" -v EXTRA="$SF_EXTRA_BINS" -v FORCE="$SF_FORCE_PANES" -v SESS="$_zj_sess" '
        BEGIN {{
          ne = split(EXTRA, eb, /[ \t]+/)
          for (i = 1; i <= ne; i++) if (eb[i] != "") extra[tolower(eb[i])] = 1
        }}
        function check_obj(obj,    pid, sub_id, ll, k) {{
          if (obj ~ /"is_plugin"[ \t]*:[ \t]*true/) return
          if (obj ~ /"exited"[ \t]*:[ \t]*true/) return
          if (!match(obj, /[{{, \t]"id"[ \t]*:[ \t]*[0-9]+/)) return
          sub_id = substr(obj, RSTART, RLENGTH)
          sub(/^.*:[ \t]*/, "", sub_id)
          pid = sub_id
          if (INC == "1" || index(FORCE, " zj:" SESS "/" pid " ") > 0) {{
            print pid
            return
          }}
          ll = tolower(obj)
          if (ll ~ /claude|codex|agy|node/ || obj ~ /"[0-9]+\.[0-9]+\.[0-9]+([ \t"]|$)/ || obj ~ /\/[0-9]+\.[0-9]+\.[0-9]+([ \t"]|$)/) {{
            print pid
            return
          }}
          for (k in extra) {{
            if (index(ll, k) > 0) {{ print pid; return }}
          }}
        }}
        {{
          s = $0; n = length(s); depth = 0; in_str = 0; esc = 0; start = 0;
          for (i = 1; i <= n; i++) {{
            c = substr(s, i, 1)
            if (in_str) {{
              if (esc) {{ esc = 0 }}
              else if (c == "\\") {{ esc = 1 }}
              else if (c == "\"") {{ in_str = 0 }}
              continue
            }}
            if (c == "\"") {{ in_str = 1; continue }}
            if (c == "{{") {{ if (depth == 0) start = i; depth++ }}
            else if (c == "}}") {{
              depth--
              if (depth == 0 && start > 0) {{ check_obj(substr(s, start, i - start + 1)); start = 0 }}
            }}
          }}
        }}')
        for _zj_pid in $_zj_want_ids; do
          case "$_zj_pid" in ''|*[!0-9]*) continue ;; esac
          _zj_tail_b64=$(sf_zj_run -s "$_zj_sess" action dump-screen --pane-id "terminal_${{_zj_pid}}" | tail -n 200 | tail -c 262144 | base64 2>/dev/null | tr -d '\r\n' || true)
          if [ -n "$_zj_tail_b64" ]; then
            printf 'ZJ_TAIL:zj:%s/%s\t%s\n' "$_zj_sess" "$_zj_pid" "$_zj_tail_b64"
          fi
        done
      fi
    done
  fi
fi"#,
            bootstrap = REMOTE_PATH_BOOTSTRAP,
            sf_stat = REMOTE_SF_STAT_FN,
            include_shells = include_shells_flag,
            zj_enabled = zj_enabled_flag,
            zj_bin = zj_bin_q,
            force_panes = force_panes_q,
            skip_agy = skip_agy_q,
            extra_bins = extra_bins_q,
            fp_cases = fp_cases,
            max_inline = MAX_INLINE_DELTA_BYTES,
            sec_meta = SEC_META,
            sec_panes = SEC_PANES,
            sec_ps = SEC_PS,
            sec_tails = SEC_TAILS,
            sec_resolve = SEC_RESOLVE,
            sec_tr_stats = SEC_TR_STATS,
            sec_hot_deltas = SEC_HOT_DELTAS,
            sec_zellij = SEC_ZELLIJ,
            tmux = tmux_cmd,
            pane_fmt = pane_fmt,
            prev_agy = prev_agy,
            prev_cx = prev_cx,
            known_tr_lines = known_tr_lines,
            hot_delta_lines = hot_delta_lines,
        )
    }
}

const CODEX_APP_SERVER_RPC_PY: &str = r#"import json, select, subprocess, sys, time

cbin = sys.argv[1]
req = json.loads(sys.argv[2])
p = subprocess.Popen(
    [cbin, 'app-server', '--stdio'],
    stdin=subprocess.PIPE,
    stdout=subprocess.PIPE,
    stderr=subprocess.PIPE,
    text=True,
    bufsize=1,
)
dl = time.time() + 15.0

def emit(obj):
    print('__SF_CODEX_RPC_JSON__' + json.dumps(obj, ensure_ascii=False))

def rpc(rid, method, params):
    msg = {'jsonrpc': '2.0', 'id': rid, 'method': method, 'params': params}
    p.stdin.write(json.dumps(msg) + '\n')
    p.stdin.flush()
    while time.time() < dl:
        rem = max(0.02, min(0.2, dl - time.time()))
        r, _, _ = select.select([p.stdout], [], [], rem)
        if not r:
            if p.poll() is not None:
                break
            continue
        ln = p.stdout.readline()
        if not ln:
            break
        s = ln.strip()
        if not s:
            continue
        try:
            obj = json.loads(s)
        except Exception:
            continue
        if obj.get('id') == rid:
            if 'error' in obj:
                err = obj['error']
                em = err.get('message') if isinstance(err, dict) else str(err)
                raise RuntimeError(f"{method}: {em}")
            return obj.get('result') or {}
    raise RuntimeError(f"{method}: timed out or process exited")

try:
    rpc(1, 'initialize', {'clientInfo': {'name': 'starfane', 'version': '0.1.0'}, 'capabilities': None})
    op = req.get('op')
    tid = req.get('threadId')
    if op == 'list_turns':
        turns = []
        cursor = None
        rid = 2
        for _ in range(25):
            res = rpc(rid, 'thread/turns/list', {
                'threadId': tid,
                'cursor': cursor,
                'limit': 100,
                'sortDirection': 'asc',
                'itemsView': 'summary',
            })
            rid += 1
            turns.extend(res.get('data') or [])
            nxt = res.get('nextCursor')
            if not nxt or nxt == cursor:
                break
            cursor = nxt
        emit({'ok': True, 'turns': turns})
    elif op == 'revert':
        rpc(2, 'thread/resume', {'threadId': tid})
        res = rpc(3, 'thread/revert', {'threadId': tid, 'beforeTurnId': req.get('beforeTurnId')})
        emit({'ok': True, 'result': res})
    else:
        raise RuntimeError(f"unknown op: {op}")
except Exception as e:
    emit({'ok': False, 'error': str(e)})
finally:
    try:
        p.terminate()
        p.communicate(timeout=2)
    except Exception:
        try:
            p.kill()
            p.communicate()
        except Exception:
            pass
"#;

impl SshMuxNodeProvider {
    /// Run a structured request against remote `codex app-server --stdio` over the interactive conduit.
    async fn run_codex_app_server_rpc(&self, payload: &Value) -> Result<Value, ApiError> {
        let raw_bin = self.agent_bin(AgentKind::Codex).trim();
        let bin = if raw_bin.is_empty() { "codex" } else { raw_bin };
        let bin_q = shell_single_quote(bin);
        let payload_json = serde_json::to_string(payload)
            .map_err(|e| ApiError::internal(format!("serialize codex rpc payload: {e}")))?;
        let payload_q = shell_single_quote(&payload_json);
        let script = format!(
            r##"{bootstrap}_bin={bin_q}
if [ ! -x "$_bin" ] && ! command -v "$_bin" >/dev/null 2>&1; then
  echo 'codex binary not found' >&2
  exit 127
fi
if ! command -v python3 >/dev/null 2>&1; then
  echo 'python3 required for remote codex app-server RPC' >&2
  exit 127
fi
python3 - "$_bin" {payload_q} <<'__SFCODEX_PY_EOF__'
{py}__SFCODEX_PY_EOF__
"##,
            bootstrap = REMOTE_PATH_BOOTSTRAP,
            bin_q = bin_q,
            payload_q = payload_q,
            py = CODEX_APP_SERVER_RPC_PY,
        );
        let out = self
            .conduit_pool
            .exec_bytes(
                ConduitLane::Background,
                &script,
                None,
                Duration::from_secs(20),
            )
            .await
            .map_err(|e| ApiError::new(ErrorCode::Unavailable, format!("ssh codex rpc: {e}")))?
            .into_utf8_lossy();
        let json_line = out
            .stdout
            .lines()
            .rev()
            .find_map(|ln| ln.trim().strip_prefix("__SF_CODEX_RPC_JSON__"));
        let Some(raw) = json_line else {
            let err = out.stderr.trim();
            return Err(ApiError::new(
                ErrorCode::Unavailable,
                if err.is_empty() {
                    format!("ssh codex rpc returned no JSON (exit {:?})", out.code)
                } else {
                    format!("ssh codex rpc failed: {err}")
                },
            ));
        };
        let parsed: Value = serde_json::from_str(raw)
            .map_err(|e| ApiError::internal(format!("parse remote codex rpc JSON: {e}")))?;
        if parsed.get("ok").and_then(|v| v.as_bool()) == Some(true) {
            Ok(parsed)
        } else {
            let err_msg = parsed
                .get("error")
                .and_then(|v| v.as_str())
                .unwrap_or("codex app-server RPC failed");
            Err(ApiError::bad_request(err_msg.to_string()))
        }
    }

    /// Build the targeted ~18ms single-RTT script for `sync_dirty_panes`:
    /// captures ONLY the specified dirty panes' metadata + 20-line tails + optional inline `<= 64 KiB`
    /// hot transcript deltas (skipping full `ps`/`sqlite3`/`lsof`).
    fn build_dirty_panes_script(&self, targets: &[DirtyPaneTarget]) -> String {
        let tmux_cmd = self.tmux_cmd_prefix();
        let mut pane_cmds = String::new();
        let mut delta_cmds = String::new();
        for target in targets {
            let pq = shell_single_quote(target.pane.as_str());
            pane_cmds.push_str(&format!(
                r##"P={pq}
M=$({tmux} display-message -p -t "$P" "#{{pane_dead}}${{SF_TAB}}#{{pane_in_mode}}${{SF_TAB}}#{{history_size}}${{SF_TAB}}#{{cursor_x}}${{SF_TAB}}#{{cursor_y}}${{SF_TAB}}#{{pane_current_command}}" 2>/dev/null)
if [ $? -ne 0 ] || [ -z "$M" ]; then
  printf '__SF_DIRTY_MISSING__ %s\n' "$P"
else
  printf '__SF_DIRTY_META__ %s\t%s\n' "$P" "$M"
  printf '__SF_TAIL_BEGIN__ %s\n' "$P"
  {tmux} capture-pane -p -J -t "$P" -S -64 2>/dev/null || true
  printf '\n__SF_TAIL_END__ %s\n' "$P"
fi
"##,
                pq = pq,
                tmux = tmux_cmd,
            ));
            if let Some(ref hot) = target.hot {
                if !hot.path.contains('\n') && !hot.path.contains('\r') {
                    delta_cmds.push_str(&format!(
                        "sf_hot_delta {} {} {}\n",
                        shell_single_quote(&hot.path),
                        hot.ino,
                        hot.offset
                    ));
                }
            }
        }
        format!(
            r#"{bootstrap}{sf_stat}
SF_TAB=$(printf '\t')
sf_hot_delta() {{
  _hp="$1"; _hino="$2"; _hoff="$3"
  [ -f "$_hp" ] && [ ! -L "$_hp" ] || return 0
  set -- $(sf_stat "$_hp")
  _cino="$1"; _csz="$2"; _cmt="$3"
  [ -n "$_csz" ] && [ "$_csz" -ge 0 ] 2>/dev/null || return 0
  printf '__SF_DIRTY_STAT__ %s %s %s %s\n' "$_cino" "$_csz" "$_cmt" "$_hp"
  if [ "$_hino" -ne 0 ] && [ "$_cino" -ne "$_hino" ]; then return 0; fi
  _dlen=$((_csz - _hoff))
  if [ "$_dlen" -gt 0 ] && [ "$_dlen" -le {max_inline} ]; then
    _b64=$(tail -c +"$((_hoff + 1))" "$_hp" 2>/dev/null | head -c "$_dlen" | base64 2>/dev/null | tr -d '\r\n')
    if [ -n "$_b64" ]; then
      printf '__SF_HOT_DELTA__ %s %s %s %s %s %s\n%s\n' "$_cino" "$_csz" "$_cmt" "$_hoff" "$_dlen" "$_hp" "$_b64"
    fi
  fi
}}
{pane_cmds}
printf '\n{sec_hot_deltas}\n'
{delta_cmds}"#,
            bootstrap = REMOTE_PATH_BOOTSTRAP,
            sf_stat = REMOTE_SF_STAT_FN,
            max_inline = MAX_INLINE_DELTA_BYTES,
            pane_cmds = pane_cmds,
            sec_hot_deltas = SEC_HOT_DELTAS,
            delta_cmds = delta_cmds,
        )
    }

    fn build_spawn_preflight_script(
        &self,
        agent: AgentKind,
        raw_cwd: &str,
        tmux_session: &str,
        create_dir: bool,
    ) -> String {
        let tmux_cmd = self.tmux_cmd_prefix();
        let agent_bin = shell_single_quote(self.agent_bin(agent));
        let raw_cwd_q = shell_single_quote(raw_cwd);
        let sess_q = shell_single_quote(tmux_session);
        let missing_dir_block = if create_dir {
            r#"if [ -e "$TARGET" ] && [ ! -d "$TARGET" ]; then
  printf 'ERR:NOT_A_DIR:%s\n' "$TARGET"
  exit 0
fi
if [ ! -d "$TARGET" ]; then
  mkdir -p "$TARGET" 2>/dev/null || { printf 'ERR:MKDIR_FAIL:%s\n' "$TARGET"; exit 0; }
fi"#
        } else {
            r#"if [ ! -d "$TARGET" ]; then
  printf 'ERR:BAD_CWD:%s\n' "$TARGET"
  exit 0
fi"#
        };
        // Never read or touch `~/.claude.json` for Claude.
        let agent_cfg_cmd = match agent {
            AgentKind::Codex => {
                r#"[ -f "$HOME/.codex/config.toml" ] && head -c 65536 "$HOME/.codex/config.toml" 2>/dev/null || true"#
            }
            AgentKind::Agy => {
                r#"[ -f "$HOME/.gemini/antigravity-cli/settings.json" ] && head -c 65536 "$HOME/.gemini/antigravity-cli/settings.json" 2>/dev/null || true"#
            }
            AgentKind::Claude | AgentKind::Dsh | AgentKind::Shell => "true",
        };
        let dsh_bridge_rel = dsh_bridge_rel_path();
        let dsh_fallback = if agent == AgentKind::Dsh {
            format!(
                r#"if [ -z "$RESOLVED_BIN" ] && [ -x "/Applications/DeepSeek Harness.app/Contents/Resources/runtime/cli/bin/dsh" ]; then
  RESOLVED_BIN="/Applications/DeepSeek Harness.app/Contents/Resources/runtime/cli/bin/dsh"
fi
DSH_LAUNCHER=""
DSH_BRIDGE_READY=0
_NODE_BIN=$(command -v node 2>/dev/null || true)
if [ -z "$_NODE_BIN" ] && [ -n "$RESOLVED_BIN" ]; then
  _DSH_DIR=$(dirname "$RESOLVED_BIN")
  for _cand in \
    "$_DSH_DIR/../../primary-runtime/dependencies/node/bin/node" \
    "/Applications/DeepSeek Harness.app/Contents/Resources/runtime/primary-runtime/dependencies/node/bin/node"; do
    if [ -x "$_cand" ]; then
      _NODE_BIN="$_cand"
      break
    fi
  done
fi
if [ -n "$_NODE_BIN" ]; then
  DSH_LAUNCHER="node:$_NODE_BIN"
  if [ -f "$HOME/{bridge_rel}" ]; then
    DSH_BRIDGE_READY=1
  fi
elif command -v starfane >/dev/null 2>&1; then
  DSH_LAUNCHER="starfane"
else
  printf 'ERR:MISSING_BIN:node\n'
  exit 0
fi"#,
                bridge_rel = dsh_bridge_rel,
            )
        } else {
            String::new()
        };
        format!(
            r#"{bootstrap}
RAW_CWD={raw_cwd_q}
DEFAULT_DIR="$HOME/.agent_session"
if [ -z "$RAW_CWD" ] || [ "$RAW_CWD" = "~/.agent_session" ] || [ "$RAW_CWD" = "$DEFAULT_DIR" ]; then
  TARGET="$DEFAULT_DIR"
  mkdir -p "$TARGET" 2>/dev/null || {{ printf 'ERR:BAD_CWD:%s\n' "$TARGET"; exit 0; }}
elif [ "$RAW_CWD" = "~" ]; then
  TARGET="$HOME"
else
  case "$RAW_CWD" in
    "~/"*) TARGET="$HOME/${{RAW_CWD#~/}}" ;;
    *) TARGET="$RAW_CWD" ;;
  esac
fi
{missing_dir_block}
LEX_CWD="$TARGET"
CANON_CWD=$(cd "$TARGET" 2>/dev/null && pwd -P) || {{ printf 'ERR:BAD_CWD:%s\n' "$TARGET"; exit 0; }}
GIT_ROOT=""
_g="$CANON_CWD"
while :; do
  if [ -e "$_g/.git" ]; then
    GIT_ROOT="$_g"
    break
  fi
  [ "$_g" = "/" ] || [ -z "$_g" ] && break
  _parent=${{_g%/*}}
  [ -z "$_parent" ] && _parent="/"
  [ "$_parent" = "$_g" ] && break
  _g="$_parent"
done
AGENT_BIN={agent_bin}
RESOLVED_BIN=$(command -v "$AGENT_BIN" 2>/dev/null || true)
{dsh_fallback}
if [ -z "$RESOLVED_BIN" ]; then
  printf 'ERR:MISSING_BIN:%s\n' "$AGENT_BIN"
  exit 0
fi
printf '{pf_meta}\n'
printf 'REMOTE_HOME=%s\n' "$HOME"
printf 'LEX_CWD=%s\n' "$LEX_CWD"
printf 'CANON_CWD=%s\n' "$CANON_CWD"
printf 'GIT_ROOT=%s\n' "$GIT_ROOT"
printf 'RESOLVED_BIN=%s\n' "$RESOLVED_BIN"
[ -n "${{DSH_LAUNCHER:-}}" ] && printf 'DSH_LAUNCHER=%s\n' "$DSH_LAUNCHER"
[ "${{DSH_BRIDGE_READY:-0}}" = "1" ] && printf 'DSH_BRIDGE_READY=1\n'
printf '\n{pf_win}\n'
{tmux} list-windows -t "="{sess_q} -F '#{{window_name}}' 2>/dev/null || true
printf '\n{pf_team}\n'
_team_root="$CANON_CWD"
[ -n "$GIT_ROOT" ] && _team_root="$GIT_ROOT"
[ -f "$_team_root/.starfane/team.toml" ] && head -c 65536 "$_team_root/.starfane/team.toml" 2>/dev/null || true
printf '\n{pf_cfg}\n'
{agent_cfg_cmd}
"#,
            bootstrap = REMOTE_PATH_BOOTSTRAP,
            raw_cwd_q = raw_cwd_q,
            agent_bin = agent_bin,
            dsh_fallback = dsh_fallback,
            pf_meta = PF_META,
            pf_win = PF_WINDOWS,
            pf_team = PF_TEAM_TOML,
            pf_cfg = PF_AGENT_CFG,
            tmux = tmux_cmd,
            sess_q = sess_q,
            agent_cfg_cmd = agent_cfg_cmd,
        )
    }

    async fn stage_remote_dsh_bridge(&self, bridge_abs: &str) -> Result<(), ApiError> {
        let dst_q = shell_single_quote(bridge_abs);
        let script = format!(
            "DST={dst_q}\nmkdir -p \"$(dirname \"$DST\")\" && TMP=\"${{DST}}.tmp.$$\" && cat > \"$TMP\" && chmod 755 \"$TMP\" && mv -f \"$TMP\" \"$DST\"\n",
        );
        let out = self
            .conduit_pool
            .exec_bytes(
                ConduitLane::Interactive,
                &script,
                Some(DSH_BRIDGE_SCRIPT.as_bytes()),
                self.transport.timeout(),
            )
            .await
            .map_err(|e| {
                ApiError::new(
                    ErrorCode::Unavailable,
                    format!("ssh stage dsh-bridge failed on {}: {e}", self.host_id),
                )
            })?
            .into_utf8_lossy();
        if !out.success {
            return Err(ApiError::new(
                ErrorCode::Unavailable,
                format!(
                    "ssh stage dsh-bridge failed on {}: {}",
                    self.host_id,
                    out.stderr.trim()
                ),
            ));
        }
        Ok(())
    }

    async fn maybe_rewrite_remote_dsh_waiter(
        &self,
        waiter_script: &str,
    ) -> Result<String, ApiError> {
        let rel = dsh_bridge_rel_path();
        let probe = format!(
            r#"{bootstrap}_NODE_BIN=$(command -v node 2>/dev/null || true)
if [ -z "$_NODE_BIN" ] && [ -x "/Applications/DeepSeek Harness.app/Contents/Resources/runtime/primary-runtime/dependencies/node/bin/node" ]; then
  _NODE_BIN="/Applications/DeepSeek Harness.app/Contents/Resources/runtime/primary-runtime/dependencies/node/bin/node"
fi
if [ -n "$_NODE_BIN" ]; then
  printf 'LAUNCHER=node:%s\nHOME=%s\nREADY=%s\n' "$_NODE_BIN" "$HOME" "$([ -f "$HOME/{rel}" ] && echo 1 || echo 0)"
elif command -v starfane >/dev/null 2>&1; then
  printf 'LAUNCHER=starfane\n'
fi
"#,
            bootstrap = REMOTE_PATH_BOOTSTRAP,
            rel = rel,
        );
        let out = self
            .conduit_pool
            .exec_bytes(
                ConduitLane::ControlFast,
                &probe,
                None,
                self.transport.timeout(),
            )
            .await
            .map_err(|e| {
                ApiError::new(
                    ErrorCode::Unavailable,
                    format!("ssh dsh launcher probe failed on {}: {e}", self.host_id),
                )
            })?
            .into_utf8_lossy();
        if !out.success {
            return Ok(waiter_script.to_string());
        }
        let mut launcher = String::new();
        let mut rhome = String::new();
        let mut ready = false;
        for line in out.stdout.lines() {
            if let Some(v) = line.strip_prefix("LAUNCHER=") {
                launcher = v.trim().to_string();
            } else if let Some(v) = line.strip_prefix("HOME=") {
                rhome = v.trim().to_string();
            } else if line.trim() == "READY=1" {
                ready = true;
            }
        }
        if let Some(node_bin) = launcher
            .strip_prefix("node:")
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if !rhome.is_empty() {
                let bridge_abs = format!("{}/{}", rhome.trim_end_matches('/'), rel);
                if !ready {
                    self.stage_remote_dsh_bridge(&bridge_abs).await?;
                }
                return Ok(rewrite_dsh_waiter_for_node_bridge(
                    waiter_script,
                    node_bin,
                    &bridge_abs,
                ));
            }
        }
        Ok(waiter_script.to_string())
    }

    fn build_atomic_spawn_script(
        &self,
        tmux_session: &str,
        win_label: &str,
        cwd: &str,
        argv: &[String],
    ) -> String {
        let tmux_cmd = self.tmux_cmd_prefix();
        let sess_q = shell_single_quote(tmux_session);
        let win_q = shell_single_quote(win_label);
        let cwd_q = shell_single_quote(cwd);
        let argv_q = argv
            .iter()
            .map(|a| shell_single_quote(a))
            .collect::<Vec<_>>()
            .join(" ");
        format!(
            r##"{bootstrap}{env_sync}REMOTE_NOW_S=$(date +%s)
REMOTE_SPAWN_MS=$((REMOTE_NOW_S * 1000))
SF_TAB=$(printf '\t')
FMT="#{{pane_id}}${{SF_TAB}}#{{session_name}}:#{{window_index}}.#{{pane_index}}${{SF_TAB}}#{{session_name}}-#{{window_name}}"
SESS={sess_q}
WIN={win_q}
CWD={cwd_q}
sf_sync_tmux_agent_env "$SESS" {tmux}
if {tmux} has-session -t "=$SESS" 2>/dev/null; then
  OUT=$({tmux} new-window -d -P -F "$FMT" -n "$WIN" -c "$CWD" -e "STARFANE_SPAWNED_AT_MS=$REMOTE_SPAWN_MS" -t "=$SESS:" -- {argv_q} 2>&1) || {{ printf '%s\n' "$OUT" >&2; exit 11; }}
else
  OUT=$({tmux} new-session -d -x 140 -y 40 -P -F "$FMT" -s "$SESS" -n "$WIN" -c "$CWD" -e "STARFANE_SPAWNED_AT_MS=$REMOTE_SPAWN_MS" -- {argv_q} 2>&1)
  _rc=$?
  if [ "$_rc" -ne 0 ]; then
    case "$OUT" in
      *"duplicate session"*)
        OUT=$({tmux} new-window -d -P -F "$FMT" -n "$WIN" -c "$CWD" -e "STARFANE_SPAWNED_AT_MS=$REMOTE_SPAWN_MS" -t "=$SESS:" -- {argv_q} 2>&1) || {{ printf '%s\n' "$OUT" >&2; exit 11; }}
        ;;
      *)
        printf '%s\n' "$OUT" >&2
        exit 12
        ;;
    esac
  fi
fi
PANE_ID=$(printf '%s' "$OUT" | cut -d "$SF_TAB" -f 1)
if _rmeta=$({tmux} display-message -p -t "$PANE_ID" "#{{session_attached}}:#{{window_panes}}:#{{pane_width}}" 2>/dev/null); then
  case "$_rmeta" in
    0:1:*)
      _pw="${{_rmeta##*:}}"
      [ "${{_pw:-0}}" -gt 0 ] && [ "$_pw" -le 80 ] && {tmux} resize-window -t "$PANE_ID" -x 140 -y 40 2>/dev/null || true
      ;;
  esac
fi
if ! _roe=$({tmux} set-option -p -t "$PANE_ID" remain-on-exit failed 2>&1); then
  case "$_roe" in
    *"no such pane"*|*"can't find pane"*)
      printf 'command exited immediately; pane %s is gone\n' "$PANE_ID" >&2
      exit 13
      ;;
  esac
fi
printf 'SPAWN_MS=%s\n' "$REMOTE_SPAWN_MS"
printf 'SPAWN_OUT=%s\n' "$OUT"
"##,
            bootstrap = REMOTE_PATH_BOOTSTRAP,
            env_sync = REMOTE_TMUX_AGENT_ENV_SYNC_FN,
            sess_q = sess_q,
            win_q = win_q,
            cwd_q = cwd_q,
            tmux = tmux_cmd,
            argv_q = argv_q,
        )
    }

    fn build_capture_pane_script(&self, local_pane: &PaneId, req: &CaptureRequest) -> String {
        let tmux_cmd = self.tmux_cmd_prefix();
        let pane_q = shell_single_quote(local_pane.as_str());
        if let Some(before) = req.before_line {
            let limit = req.lines.clamp(1, MAX_FULL_CAPTURE_LINES);
            format!(
                r##"{bootstrap}
SF_TAB=$(printf '\t')
SF_US=$(printf '\037')
PANE={pane_q}
META=$({tmux} display-message -p -t "$PANE" "#{{history_size}}${{SF_TAB}}#{{pane_height}}${{SF_TAB}}#{{pane_in_mode}}${{SF_TAB}}#{{pane_dead}}${{SF_TAB}}#{{pane_width}}${{SF_TAB}}#{{window_panes}}${{SF_TAB}}#{{session_attached}}" 2>&1) || {{ printf 'ERR:TMUX:%s\n' "$META"; exit 0; }}
printf 'META:%s\n' "$META"
META_US=$(printf '%s\n' "$META" | LC_ALL=C tr '\t' '\037')
IFS="$SF_US" read -r HS PH IM PD PW WP SA <<__SF_META_EOF__
$META_US
__SF_META_EOF__
TOT=$((HS + PH))
END_EXCL={before}
[ "$END_EXCL" -gt "$TOT" ] && END_EXCL=$TOT
if [ "$END_EXCL" -le 0 ]; then
  printf 'EMPTY:1\n'
  exit 0
fi
START_IDX=$((END_EXCL - {limit}))
[ "$START_IDX" -lt 0 ] && START_IDX=0
TMUX_S=$((START_IDX - HS))
TMUX_E=$((END_EXCL - 1 - HS))
printf 'START_IDX:%s\n' "$START_IDX"
printf '__SF_CAP_BODY__\n'
{tmux} capture-pane -p -t "$PANE" -S "$TMUX_S" -E "$TMUX_E" || exit 3
"##,
                bootstrap = REMOTE_PATH_BOOTSTRAP,
                pane_q = pane_q,
                tmux = tmux_cmd,
                before = before,
                limit = limit,
            )
        } else {
            let limit = if req.all {
                if req.lines == 0 {
                    MAX_FULL_CAPTURE_LINES
                } else {
                    req.lines.clamp(1, MAX_FULL_CAPTURE_LINES)
                }
            } else {
                req.lines.clamp(1, MAX_FULL_CAPTURE_LINES)
            };
            format!(
                r##"{bootstrap}
SF_TAB=$(printf '\t')
SF_US=$(printf '\037')
PANE={pane_q}
META=$({tmux} display-message -p -t "$PANE" "#{{history_size}}${{SF_TAB}}#{{pane_height}}${{SF_TAB}}#{{pane_in_mode}}${{SF_TAB}}#{{pane_dead}}${{SF_TAB}}#{{pane_width}}${{SF_TAB}}#{{window_panes}}${{SF_TAB}}#{{session_attached}}" 2>&1) || {{ printf 'ERR:TMUX:%s\n' "$META"; exit 0; }}
printf 'META:%s\n' "$META"
META_US=$(printf '%s\n' "$META" | LC_ALL=C tr '\t' '\037')
IFS="$SF_US" read -r HS PH IM PD PW WP SA <<__SF_META_EOF__
$META_US
__SF_META_EOF__
TOT=$((HS + PH))
if [ "$TOT" -le {limit} ]; then
  START_IDX=0
  S_ARG="-"
else
  START_IDX=$((TOT - {limit}))
  S_ARG=$((START_IDX - HS))
fi
printf 'START_IDX:%s\n' "$START_IDX"
printf '__SF_CAP_BODY__\n'
{tmux} capture-pane -p -t "$PANE" -S "$S_ARG" || exit 3
"##,
                bootstrap = REMOTE_PATH_BOOTSTRAP,
                pane_q = pane_q,
                tmux = tmux_cmd,
                limit = limit,
            )
        }
    }

    fn build_dispatch_script(
        &self,
        local_pane: &PaneId,
        agent: Option<AgentKind>,
        effective_settle_ms: u64,
        post_check_ms: u64,
    ) -> String {
        let tmux_cmd = self.tmux_cmd_prefix();
        let pane_q = shell_single_quote(local_pane.as_str());
        let settle_cmd = if effective_settle_ms == 0 {
            "true".to_string()
        } else {
            format!(
                "sleep {:.3} 2>/dev/null || sleep 1",
                effective_settle_ms as f64 / 1000.0
            )
        };
        let post_sleep_cmd = if post_check_ms == 0 {
            "true".to_string()
        } else {
            format!(
                "sleep {:.3} </dev/null 2>/dev/null || true",
                post_check_ms as f64 / 1000.0
            )
        };
        let modal_block_snippet = match agent {
            Some(AgentKind::Shell) => String::new(),
            Some(AgentKind::Codex) => r#"_pre_lc=$(printf '%s' "$PRE" | tr 'A-Z' 'a-z')
_has_chat=0
case "$_pre_lc" in
  *"? for shortcuts"*|*"esc to interrupt"*|*"ctrl+c to interrupt"*|*"context left"*|*"ask codex to do anything"*) _has_chat=1 ;;
esac
if [ "$_has_chat" = "0" ]; then
  case "$_pre_lc" in
    *"trust this folder?"*|*"do you trust the contents of this directory?"*|*"do you trust the contents of this folder?"*|*"folder access"*|*"trust and continue"*|*"update available"*|*"sign in with chatgpt"*|*"enter this one-time code"*)
      printf 'STATUS:MODAL_BLOCK\n__SF_PRE__\n%s\n__SF_PRE_END__\n' "$PRE"
      exit 0
      ;;
  esac
fi"#
                .to_string(),
            Some(AgentKind::Claude) => r#"_pre_lc=$(printf '%s' "$PRE" | tr 'A-Z' 'a-z')
_has_chat=0
case "$_pre_lc" in
  *"? for shortcuts"*|*"esc to interrupt"*|*"ctrl+c to interrupt"*|*"context left"*) _has_chat=1 ;;
esac
if [ "$_has_chat" = "0" ]; then
  case "$_pre_lc" in
    *"do you trust the files in this folder?"*|*"is this a project you created or one you trust?"*|*"quick safety check"*|*"yes, i trust this folder"*|*"paste code here if prompted"*|*"select login method"*)
      printf 'STATUS:MODAL_BLOCK\n__SF_PRE__\n%s\n__SF_PRE_END__\n' "$PRE"
      exit 0
      ;;
  esac
fi"#
                .to_string(),
            Some(AgentKind::Agy) => r#"_pre_lc=$(printf '%s' "$PRE" | tr 'A-Z' 'a-z')
_has_chat=0
case "$_pre_lc" in
  *"? for shortcuts"*|*"esc to interrupt"*|*"ctrl+c to interrupt"*|*"context left"*) _has_chat=1 ;;
esac
if [ "$_has_chat" = "0" ]; then
  case "$_pre_lc" in
    *"do you trust the contents of this project?"*|*"trust this workspace"*|*"trust this folder"*|*"yes, i trust this folder"*|*"enter the authorization code"*|*"paste the authorization code"*|*"select login method:"*|*"token exchange failed"*|*"malformed auth code"*)
      printf 'STATUS:MODAL_BLOCK\n__SF_PRE__\n%s\n__SF_PRE_END__\n' "$PRE"
      exit 0
      ;;
  esac
fi"#
                .to_string(),
            Some(AgentKind::Dsh) | None => String::new(),
        };

        format!(
            r##"{bootstrap}
SF_TAB=$(printf '\t')
SF_US=$(printf '\037')
PANE={pane_q}
META=$({tmux} display-message -p -t "$PANE" "#{{pane_dead}}${{SF_TAB}}#{{pane_in_mode}}${{SF_TAB}}#{{pane_mode}}${{SF_TAB}}#{{pane_synchronized}}${{SF_TAB}}#{{cursor_y}}${{SF_TAB}}#{{pane_current_command}}" </dev/null 2>&1)
if [ $? -ne 0 ]; then
  printf 'STATUS:MISSING:%s\n' "$META"
  exit 0
fi
META_US=$(printf '%s\n' "$META" | LC_ALL=C tr '\t' '\037')
IFS="$SF_US" read -r P_DEAD P_INMODE P_MODE P_SYNC P_CY P_CMD <<__SF_DM_EOF__
$META_US
__SF_DM_EOF__
if [ "$P_DEAD" = "1" ]; then
  printf 'STATUS:GATE_FAILED:dead\n'
  exit 0
fi
if [ "$P_SYNC" = "1" ]; then
  printf 'STATUS:GATE_FAILED:synchronized\n'
  exit 0
fi
EXITED_COPY=0
if [ "$P_INMODE" = "1" ]; then
  case "$P_MODE" in
    ""|"copy-mode"|"view-mode")
      {tmux} send-keys -t "$PANE" -X cancel </dev/null 2>/dev/null || true
      sleep 0.04 </dev/null 2>/dev/null || true
      P_INMODE=$({tmux} display-message -p -t "$PANE" '#{{pane_in_mode}}' </dev/null 2>/dev/null || printf '1')
      if [ "$P_INMODE" = "1" ]; then
        printf 'STATUS:GATE_FAILED:mode\n'
        exit 0
      fi
      EXITED_COPY=1
      ;;
    *)
      printf 'STATUS:GATE_FAILED:mode\n'
      exit 0
      ;;
  esac
fi
PRE=$({tmux} capture-pane -p -t "$PANE" </dev/null 2>/dev/null; printf x)
PRE=${{PRE%x}}
{modal_block}
BUF="sf_$$_$(date +%s)"
if ! {tmux} load-buffer -b "$BUF" - ; then
  printf 'STATUS:LOAD_ERR\n'
  exit 0
fi
if ! {tmux} paste-buffer -d -p -b "$BUF" -t "$PANE" </dev/null ; then
  {tmux} delete-buffer -b "$BUF" </dev/null 2>/dev/null || true
  printf 'STATUS:PASTE_ERR\n'
  exit 0
fi
{settle_cmd}
if ! {tmux} send-keys -t "$PANE" C-m </dev/null ; then
  printf 'STATUS:ENTER_ERR\n'
  exit 0
fi
{post_sleep_cmd}
POST_META=$({tmux} display-message -p -t "$PANE" "#{{pane_dead}}${{SF_TAB}}#{{pane_in_mode}}${{SF_TAB}}#{{cursor_y}}" </dev/null 2>/dev/null || printf 'MISSING')
POST=$({tmux} capture-pane -p -t "$PANE" </dev/null 2>/dev/null; printf x)
POST=${{POST%x}}
printf 'STATUS:OK:%s:%s\nPOST_META:%s\n__SF_PRE__\n%s\n__SF_PRE_END__\n__SF_POST__\n%s\n__SF_POST_END__\n' "$EXITED_COPY" "$P_CMD" "$POST_META" "$PRE" "$POST"
"##,
            bootstrap = REMOTE_PATH_BOOTSTRAP,
            pane_q = pane_q,
            tmux = tmux_cmd,
            modal_block = modal_block_snippet,
            settle_cmd = settle_cmd,
            post_sleep_cmd = post_sleep_cmd,
        )
    }

    fn build_post_observe_only_script(&self, local_pane: &PaneId, observe_sec: &str) -> String {
        let tmux_cmd = self.tmux_cmd_prefix();
        let pane_q = shell_single_quote(local_pane.as_str());
        format!(
            r##"{bootstrap}
SF_TAB=$(printf '\t')
PANE={pane_q}
sleep {observe_sec} 2>/dev/null || true
POST_META=$({tmux} display-message -p -t "$PANE" "#{{pane_dead}}${{SF_TAB}}#{{pane_in_mode}}${{SF_TAB}}#{{cursor_y}}" 2>/dev/null || printf 'MISSING')
POST=$({tmux} capture-pane -p -t "$PANE" 2>/dev/null; printf x)
POST=${{POST%x}}
printf 'POST_META:%s\n__SF_POST__\n%s\n__SF_POST_END__\n' "$POST_META" "$POST"
"##,
            bootstrap = REMOTE_PATH_BOOTSTRAP,
            pane_q = pane_q,
            observe_sec = observe_sec,
            tmux = tmux_cmd,
        )
    }

    fn build_enter_retry_script(
        &self,
        local_pane: &PaneId,
        settle_sec: &str,
        observe_sec: &str,
    ) -> String {
        let tmux_cmd = self.tmux_cmd_prefix();
        let pane_q = shell_single_quote(local_pane.as_str());
        format!(
            r##"{bootstrap}
SF_TAB=$(printf '\t')
PANE={pane_q}
sleep {settle_sec} 2>/dev/null || true
{tmux} send-keys -t "$PANE" C-m || {{ printf 'POST_META:MISSING\n'; exit 0; }}
sleep {observe_sec} 2>/dev/null || true
POST_META=$({tmux} display-message -p -t "$PANE" "#{{pane_dead}}${{SF_TAB}}#{{pane_in_mode}}${{SF_TAB}}#{{cursor_y}}" 2>/dev/null || printf 'MISSING')
POST=$({tmux} capture-pane -p -t "$PANE" 2>/dev/null; printf x)
POST=${{POST%x}}
printf 'POST_META:%s\n__SF_POST__\n%s\n__SF_POST_END__\n' "$POST_META" "$POST"
"##,
            bootstrap = REMOTE_PATH_BOOTSTRAP,
            pane_q = pane_q,
            settle_sec = settle_sec,
            observe_sec = observe_sec,
            tmux = tmux_cmd,
        )
    }

    async fn run_sync_inner(
        &self,
        display_name: &str,
        claimed_external_ids: &HashSet<String>,
        bypass_backoff: bool,
    ) -> Result<NodeSnapshot, String> {
        *self
            .last_display_name
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = display_name.to_string();

        let now_before = id::now_ms();
        if !bypass_backoff {
            let cb = self.circuit.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(until) = cb.active_backoff_until(now_before) {
                let rem = until.saturating_sub(now_before).div_ceil(1_000);
                return Err(cb
                    .last_error()
                    .map(|e| format!("{e} (backoff {rem}s)"))
                    .unwrap_or_else(|| format!("host {} in backoff ({rem}s)", self.host_id)));
            }
        }

        let _permit = if bypass_backoff {
            self.interactive_sem
                .clone()
                .acquire_owned()
                .await
                .map_err(|_| "ssh semaphore closed".to_string())?
        } else {
            self.io_sem
                .clone()
                .acquire_owned()
                .await
                .map_err(|_| "ssh semaphore closed".to_string())?
        };

        // Pure transport RTT measurement:
        // - Cold connect / explicit probe: ping FIRST on `lane_interactive` (warms ControlMaster
        //   without concurrent race and populates `rtt_ms`).
        // - Warm periodic 15s refresh: run concurrently with discovery below (0ms added latency).
        let is_cold_or_probe = bypass_backoff || self.transport.rtt_ms().is_none();
        let periodic_ping_due = !is_cold_or_probe
            && now_before.saturating_sub(self.last_ping_ms.load(Ordering::Acquire))
                >= SSH_PING_INTERVAL_MS;
        if is_cold_or_probe {
            self.maybe_refresh_rtt(true).await;
        }

        let sync_started = Instant::now();
        let (
            tick,
            cached_fps,
            prev_agy_sig,
            prev_cx_sig,
            known_tr_paths,
            resolved_agy_pids,
            force_panes,
            hot_cursors,
        ) = {
            let mut ds = self.discovery.lock().unwrap_or_else(|p| p.into_inner());
            ds.discover_tick = ds.discover_tick.saturating_add(1);
            let tick = ds.discover_tick;
            (
                tick,
                ds.cached_tail_fingerprints(tick),
                ds.agy_db_sig.clone(),
                ds.codex_db_sig.clone(),
                ds.known_transcript_paths(),
                ds.resolved_agy_pid_births(),
                ds.force_capture_panes(now_before),
                ds.hot_transcript_cursors(&self.host_id, &self.mirror),
            )
        };

        let script = self.compound_discover_script_v3(
            &cached_fps,
            prev_agy_sig.as_deref(),
            prev_cx_sig.as_deref(),
            &known_tr_paths,
            &resolved_agy_pids,
            &force_panes,
            &hot_cursors,
        );
        let lane = if bypass_backoff {
            ConduitLane::Interactive
        } else {
            ConduitLane::Background
        };
        let timeout = self.transport.timeout();
        let exec_res = if periodic_ping_due {
            let (res, _) = tokio::join!(
                self.exec_conduit_idempotent(lane, &script, None, timeout),
                self.maybe_refresh_rtt(false),
            );
            res
        } else {
            self.exec_conduit_idempotent(lane, &script, None, timeout)
                .await
        };

        let now_hub = id::now_ms();
        let out = match exec_res {
            Ok(o) if o.success() => o.into_utf8_lossy(),
            Ok(o) => {
                let msg = format!(
                    "ssh {} failed (exit {:?}): {}",
                    self.host_id,
                    o.exit_code,
                    o.stderr.trim()
                );
                self.circuit
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .record_failure(now_hub, msg.clone());
                return Err(msg);
            }
            Err(e) => {
                let msg = e.to_string();
                self.circuit
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .record_failure(now_hub, msg.clone());
                return Err(msg);
            }
        };

        let mut parsed = match parse_ssh_compound_v3_output(&out.stdout, now_hub) {
            Ok(p) => p,
            Err(msg) => {
                self.circuit
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .record_failure(now_hub, msg.clone());
                return Err(msg);
            }
        };
        let hot_deltas = std::mem::take(&mut parsed.hot_deltas);
        let avail_agents = std::mem::take(&mut parsed.available_agents);
        let dsh_zstd_paths = std::mem::take(&mut parsed.dsh_zstd_paths);

        self.circuit
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .record_success();

        let zj_discovered = if self.zellij_enabled && !parsed.zellij_sessions.is_empty() {
            let (zj_panes, zj_clients) = parse_zellij_sessions_into_panes_and_clients(
                &parsed.zellij_sessions,
                parsed.remote_now_ms / 1_000,
            );
            parsed.zellij_panes = zj_panes;
            parsed.zellij_clients = zj_clients;
            self.zellij.discover_panes_from(
                &parsed.zellij_panes,
                DiscoverOptions {
                    include_shell_panes: self.include_shell_panes,
                },
            )
        } else {
            parsed.zellij_sessions.clear();
            parsed.zellij_panes.clear();
            parsed.zellij_clients.clear();
            Vec::new()
        };

        let (
            mut sessions,
            live_pane_ids,
            events,
            mut need_mirror,
            unmatched_dsh,
            remote_home,
            tail_map,
        ) = {
            let mut ds = self.discovery.lock().unwrap_or_else(|p| p.into_inner());
            let rec = reconcile_ssh_discovery_inner(
                &mut ds,
                &self.host_id,
                display_name,
                parsed,
                zj_discovered,
                self.include_shell_panes,
                claimed_external_ids,
                now_hub,
            );
            let rh = ds.remote_home.clone().unwrap_or_default();
            let tails: HashMap<PaneId, String> = ds
                .tail_cache
                .iter()
                .map(|(p, e)| (p.clone(), e.tail.clone()))
                .collect();
            (
                rec.sessions,
                rec.live_pane_ids,
                rec.events,
                rec.need_mirror,
                rec.unmatched_dsh,
                rh,
                tails,
            )
        };

        // 1-shot lookup for unmatched remote DSH panes:
        // 1. `@starfane_dsh_session` tmux pane option (survives >2000-line scrollback & restarts),
        // 2. full tmux scrollback grep for `[deepseek-harness] session=<uuid>`,
        // 3. unique-in-cwd newest `$HOME/.dsh/sessions/<slug>/*/session.v4.jsonl.zstd` fallback.
        // Whenever (2) or (3) resolves an ID, we stamp `@starfane_dsh_session` onto the pane so
        // future daemon restarts recover instantaneously via (1).
        if !unmatched_dsh.is_empty() && !remote_home.is_empty() {
            let valid_panes: Vec<(PaneId, String)> = unmatched_dsh
                .into_iter()
                .filter(|(p, _)| validate_tmux_pane_id(p).is_ok())
                .collect();
            if !valid_panes.is_empty() {
                let mut dsh_cwd_counts: HashMap<String, usize> = HashMap::new();
                for s in &sessions {
                    if s.agent == AgentKind::Dsh
                        && !matches!(s.state, SessionState::Ended | SessionState::Suspended)
                    {
                        if let Some(c) = s.cwd.as_deref() {
                            *dsh_cwd_counts
                                .entry(c.trim_end_matches('/').to_string())
                                .or_insert(0) += 1;
                        }
                    }
                }
                let tmux_q = shell_single_quote(&self.tmux_bin);
                let mut probe_script = String::from(REMOTE_PATH_BOOTSTRAP);
                for (pane, cwd) in &valid_panes {
                    let pq = shell_single_quote(pane.as_str());
                    let unique = dsh_cwd_counts
                        .get(cwd.trim_end_matches('/'))
                        .copied()
                        .unwrap_or(0)
                        == 1;
                    let slug = crate::core::transcript::encode_dsh_workspace_dir(cwd);
                    let slug_q = shell_single_quote(&slug);
                    let unique_flag = if unique
                        && !slug.is_empty()
                        && !slug.contains('/')
                        && !slug.contains("..")
                    {
                        "1"
                    } else {
                        "0"
                    };
                    probe_script.push_str(&format!(
                        "_opt=$({tmux_q} display-message -p -t {pq} '#{{@starfane_dsh_session}}' 2>/dev/null || true)\n\
                         if [ -n \"$_opt\" ]; then\n\
                           printf 'OPT\\t%s\\t%s\\n' {pq} \"$_opt\"\n\
                         else\n\
                           _ln=$({tmux_q} capture-pane -p -t {pq} -S - 2>/dev/null | grep -m1 '\\[deepseek-harness\\] session=' || true)\n\
                           if [ -n \"$_ln\" ]; then\n\
                             printf 'BANNER\\t%s\\t%s\\n' {pq} \"$_ln\"\n\
                           elif [ {unique_flag} = 1 ] && [ -d \"$HOME/.dsh/sessions/\"{slug_q} ]; then\n\
                             ls -1t \"$HOME/.dsh/sessions/\"{slug_q}/*/session.v4.jsonl.zstd 2>/dev/null | head -n 5 | while IFS= read -r _f; do\n\
                               [ -f \"$_f\" ] && printf 'CAND\\t%s\\t%s\\n' {pq} \"$_f\"\n\
                             done\n\
                           fi\n\
                         fi\n"
                    ));
                }
                if let Ok(probe_out) = self
                    .exec_conduit_idempotent(lane, &probe_script, None, Duration::from_secs(5))
                    .await
                {
                    if probe_out.success() {
                        let cwd_by_pane: HashMap<PaneId, String> =
                            valid_panes.into_iter().collect();
                        let existing_owners: HashSet<String> = {
                            let ds = self.discovery.lock().unwrap_or_else(|p| p.into_inner());
                            ds.resolved_by_pane
                                .values()
                                .filter_map(|r| r.external_id.clone())
                                .collect()
                        };
                        let stdout = String::from_utf8_lossy(&probe_out.stdout);
                        let mut resolved_map: HashMap<PaneId, (String, String, bool)> =
                            HashMap::new();
                        let mut cand_by_pane: HashMap<PaneId, Vec<String>> = HashMap::new();
                        for line in stdout.lines() {
                            let mut parts = line.splitn(3, '\t');
                            let Some(kind) = parts.next() else {
                                continue;
                            };
                            let Some(pane_raw) = parts.next() else {
                                continue;
                            };
                            let Some(val) = parts.next() else {
                                continue;
                            };
                            let pane = PaneId::new(pane_raw.trim());
                            let Some(cwd) = cwd_by_pane.get(&pane) else {
                                continue;
                            };
                            match kind {
                                "OPT" => {
                                    let rid = val.trim();
                                    if is_safe_dsh_session_id(rid) {
                                        if let Some(path) =
                                            remote_dsh_transcript_path(&remote_home, cwd, rid)
                                        {
                                            resolved_map
                                                .insert(pane, (rid.to_string(), path, false));
                                        }
                                    }
                                }
                                "BANNER" => {
                                    if let Some(rid) = extract_dsh_banner_session_id(val) {
                                        if let Some(path) =
                                            remote_dsh_transcript_path(&remote_home, cwd, &rid)
                                        {
                                            resolved_map.insert(pane, (rid, path, true));
                                        }
                                    }
                                }
                                "CAND" => {
                                    if let Some(rid) = extract_dsh_session_id_from_path(val) {
                                        cand_by_pane.entry(pane).or_default().push(rid);
                                    }
                                }
                                _ => {}
                            }
                        }
                        let mut used_ids: HashSet<String> = existing_owners;
                        for (rid, _, _) in resolved_map.values() {
                            used_ids.insert(rid.clone());
                        }
                        for (pane, cands) in cand_by_pane {
                            if resolved_map.contains_key(&pane) {
                                continue;
                            }
                            let Some(cwd) = cwd_by_pane.get(&pane) else {
                                continue;
                            };
                            if let Some(rid) = cands.into_iter().find(|id| !used_ids.contains(id)) {
                                if let Some(path) =
                                    remote_dsh_transcript_path(&remote_home, cwd, &rid)
                                {
                                    used_ids.insert(rid.clone());
                                    resolved_map.insert(pane, (rid, path, true));
                                }
                            }
                        }
                        if !resolved_map.is_empty() {
                            let mut to_stamp: Vec<(PaneId, String)> = Vec::new();
                            {
                                let mut ds =
                                    self.discovery.lock().unwrap_or_else(|p| p.into_inner());
                                for (pane, (rid, path, should_stamp)) in resolved_map {
                                    if should_stamp {
                                        to_stamp.push((pane.clone(), rid.clone()));
                                    }
                                    upsert_resolved_transcript(
                                        &mut ds,
                                        &pane,
                                        path.clone(),
                                        Some(rid.clone()),
                                        true,
                                        None,
                                    );
                                    let local_sid = legacy_session_id(&pane);
                                    let qualified_sid =
                                        qualify_host_session(&self.host_id, &local_sid);
                                    let stat_opt = ds.latest_tr_stats.get(&path).copied();
                                    ds.session_lookup.insert(
                                        local_sid,
                                        RemoteSessionLookup {
                                            agent: AgentKind::Dsh,
                                            remote_path: path.clone(),
                                            latest_stat: stat_opt,
                                            metrics: None,
                                        },
                                    );
                                    if let Some(rec) =
                                        sessions.iter_mut().find(|s| s.session_id == qualified_sid)
                                    {
                                        rec.transcript_path = Some(path.clone());
                                        if rec.resume_id.is_none() {
                                            rec.resume_id = Some(rid);
                                        }
                                    }
                                    need_mirror.push((pane, AgentKind::Dsh, path, stat_opt));
                                }
                            }
                            if !to_stamp.is_empty() {
                                let mut stamp_script = String::from(REMOTE_PATH_BOOTSTRAP);
                                for (pane, rid) in to_stamp {
                                    stamp_script.push_str(&format!(
                                        "{tmux_q} set-option -p -t {} @starfane_dsh_session {} 2>/dev/null || true\n",
                                        shell_single_quote(pane.as_str()),
                                        shell_single_quote(&rid),
                                    ));
                                }
                                let _ = self
                                    .exec_conduit_idempotent(
                                        lane,
                                        &stamp_script,
                                        None,
                                        Duration::from_secs(3),
                                    )
                                    .await;
                            }
                        }
                    }
                }
            }
        }

        let mut output_deltas: Vec<DaemonEvent> = Vec::new();
        let mut emitted_sids: HashSet<SessionId> = HashSet::new();

        // Step 1: Ingest inline `<= 64 KiB` hot deltas (0 extra SSH round-trips!) and fall back
        // to persistent conduit mirroring (`ConduitLane::Background`) for any remaining updates.
        if !need_mirror.is_empty() && !remote_home.is_empty() {
            let mut remaining_mirror = Vec::new();
            let mut inline_synced = Vec::new();

            for (pane, agent, remote_path, stat_opt) in need_mirror {
                if RemoteTranscriptMirror::validate_remote_transcript_path(
                    &remote_home,
                    &remote_path,
                )
                .is_err()
                {
                    continue;
                }
                if let (Some(stat), Some(hd)) = (stat_opt, hot_deltas.get(&remote_path)) {
                    if hd.stat.ino == stat.ino && hd.stat.size == stat.size {
                        match self.mirror.ingest_inline_delta(
                            self.host_id.as_str(),
                            &remote_home,
                            agent,
                            &remote_path,
                            hd.stat,
                            hd.base_offset,
                            &hd.bytes,
                        ) {
                            Ok(sync_res) => {
                                let (metrics, model, effort) = self
                                    .transcript_index
                                    .sync_and_telemetry(agent, &sync_res.local_path, now_hub);
                                inline_synced.push((
                                    pane,
                                    agent,
                                    remote_path,
                                    Some(stat),
                                    sync_res.local_path,
                                    metrics,
                                    model,
                                    effort,
                                ));
                                continue;
                            }
                            Err(e) => {
                                log::debug!(
                                    "ssh {} inline delta fallback for {}: {e}",
                                    self.host_id,
                                    remote_path
                                );
                            }
                        }
                    }
                }
                remaining_mirror.push((pane, agent, remote_path, stat_opt));
            }

            // Throttle multi-MB full-file `.zstd` downloads while a DSH pane is actively `Working`
            // so `ConduitLane` does not block real-time `live_tail` `[thought]` updates every 1.5s
            // pumping 4-8 MB of base64. As soon as cooldown expires or the pane transitions out of
            // `Working` (`Idle` / `NeedsPermission` / `Error`), `r.last_stat` is still behind and
            // triggers an immediate full `.zstd` mirror sync.
            if !remaining_mirror.is_empty() {
                let ds = self.discovery.lock().unwrap_or_else(|p| p.into_inner());
                remaining_mirror.retain(|(pane, agent, remote_path, stat_opt)| {
                    let is_zstd = remote_path.ends_with(".zstd") || remote_path.ends_with(".zst");
                    if !is_zstd {
                        return true;
                    }
                    let is_working = ds
                        .pane_watch
                        .get(pane)
                        .is_some_and(|w| w.state == SessionState::Working);
                    if !is_working {
                        return true;
                    }
                    let sz = stat_opt.map(|s| s.size).unwrap_or(0);
                    let cooldown_ms: u64 = if sz < 256 * 1024 {
                        0
                    } else if sz < 1024 * 1024 {
                        3_500
                    } else {
                        7_000
                    };
                    if cooldown_ms == 0 {
                        return true;
                    }
                    let Some(&last_ms) = ds.last_zstd_mirror_ms.get(remote_path) else {
                        return true;
                    };
                    if now_hub.saturating_sub(last_ms) < cooldown_ms
                        && self
                            .mirror
                            .cached_remote_stat(self.host_id.as_str(), *agent, remote_path)
                            .is_some()
                    {
                        return false;
                    }
                    true
                });
            }

            // Cap synchronous per-sync cold/delta mirror pulls at top-8 active sessions;
            // older dormant sessions still mirror on-demand via `fetch_transcript`.
            if remaining_mirror.len() > SSH_WARM_TOP_N {
                let ds = self.discovery.lock().unwrap_or_else(|p| p.into_inner());
                remaining_mirror.sort_by(|a, b| {
                    let rank = |p: &PaneId| -> (u8, u64) {
                        match ds.pane_watch.get(p) {
                            Some(w) if w.state == SessionState::Working => (2, w.last_event_ms),
                            Some(w) => (1, w.last_event_ms),
                            None => (0, 0),
                        }
                    };
                    rank(&b.0).cmp(&rank(&a.0))
                });
                remaining_mirror.truncate(SSH_WARM_TOP_N);
            }

            let mut conduit_synced = Vec::with_capacity(remaining_mirror.len());
            for (pane, agent, remote_path, stat_opt) in remaining_mirror {
                match self
                    .mirror
                    .sync_telemetry_conduit(
                        &self.conduit_pool,
                        lane,
                        &self.transcript_index,
                        self.host_id.as_str(),
                        &remote_home,
                        agent,
                        &remote_path,
                        stat_opt,
                        now_hub,
                    )
                    .await
                {
                    Ok((metrics, model, effort, sync_res)) => {
                        if remote_path.ends_with(".zstd") || remote_path.ends_with(".zst") {
                            self.discovery
                                .lock()
                                .unwrap_or_else(|p| p.into_inner())
                                .last_zstd_mirror_ms
                                .insert(remote_path.clone(), now_hub);
                        }
                        let resolved_stat = stat_opt.or_else(|| {
                            self.mirror.cached_remote_stat(
                                self.host_id.as_str(),
                                agent,
                                &remote_path,
                            )
                        });
                        conduit_synced.push((
                            pane,
                            agent,
                            remote_path,
                            resolved_stat,
                            sync_res.local_path,
                            metrics,
                            model,
                            effort,
                        ));
                    }
                    Err(e) => {
                        log::debug!(
                            "ssh {} conduit transcript mirror failed for {}: {e}",
                            self.host_id,
                            remote_path
                        );
                    }
                }
            }

            inline_synced.extend(conduit_synced);
            if !inline_synced.is_empty() {
                let cached_models: HashMap<PaneId, String> = {
                    let ds = self.discovery.lock().unwrap_or_else(|p| p.into_inner());
                    ds.resolved_by_pane
                        .iter()
                        .filter_map(|(p, r)| r.model.as_ref().map(|m| (p.clone(), m.clone())))
                        .collect()
                };
                for (pane, agent, remote_path, _, _, tr_metrics, tr_model, _) in &mut inline_synced
                {
                    if *agent != AgentKind::Agy {
                        continue;
                    }
                    let Some(conv_id) = extract_session_id_from_transcript_path(
                        AgentKind::Agy,
                        Path::new(remote_path),
                    ) else {
                        continue;
                    };
                    let timings = self
                        .fetch_remote_agy_step_timings(lane, &remote_home, &conv_id)
                        .await;
                    if !timings.is_empty() {
                        let model_hint = tr_model
                            .as_deref()
                            .or_else(|| cached_models.get(pane).map(String::as_str));
                        if let Some(enriched) = agy_step_timings_to_metrics(
                            &timings,
                            model_hint,
                            tr_metrics.clone(),
                            now_hub,
                        ) {
                            *tr_metrics = Some(enriched);
                        }
                    }
                }
                let mut ds = self.discovery.lock().unwrap_or_else(|p| p.into_inner());
                for (
                    pane,
                    agent,
                    remote_path,
                    stat_opt,
                    local_path,
                    tr_metrics,
                    tr_model,
                    tr_effort,
                ) in inline_synced
                {
                    let valid_model = tr_model
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| crate::core::metrics::is_usable_transcript_model(agent, s))
                        .map(str::to_string);
                    let valid_effort = tr_effort.or_else(|| {
                        (agent == AgentKind::Agy)
                            .then(|| {
                                valid_model
                                    .as_deref()
                                    .and_then(extract_agy_effort_from_model)
                            })
                            .flatten()
                    });
                    if let Some(st) = stat_opt {
                        ds.latest_tr_stats.insert(remote_path.clone(), st);
                    }
                    if let Some(entry) = ds.resolved_by_pane.get_mut(&pane) {
                        if entry.path == remote_path {
                            if let Some(st) = stat_opt {
                                entry.last_stat = Some(st);
                            }
                            entry.metrics = tr_metrics.clone();
                            if valid_model.is_some() {
                                entry.model = valid_model.clone();
                            }
                            if valid_effort.is_some() {
                                entry.effort = valid_effort.clone();
                            }
                        }
                    }
                    let local_sid = legacy_session_id(&pane);
                    let qualified_sid = qualify_host_session(&self.host_id, &local_sid);
                    let mut final_metrics = tr_metrics.clone();
                    if let Some(rec) = sessions.iter_mut().find(|s| s.session_id == qualified_sid) {
                        if let Some(ref m) = valid_model {
                            rec.model = Some(m.clone());
                        }
                        if let Some(ref e) = valid_effort {
                            rec.effort = Some(e.clone());
                        }
                        let st_metrics = rec
                            .metrics
                            .as_ref()
                            .filter(|m| m.source == "status_line")
                            .cloned();
                        let merged = merge_metrics(tr_metrics.clone(), st_metrics);
                        if merged.is_some() {
                            rec.metrics = merged.clone();
                            final_metrics = merged;
                        }
                        if let Some(lk) = ds.session_lookup.get_mut(&local_sid) {
                            if let Some(st) = stat_opt {
                                lk.latest_stat = Some(st);
                            }
                            lk.metrics = rec.metrics.clone();
                        }
                    }
                    let live_tail = tail_map.get(&pane).cloned();
                    if let Some(ev) = self.build_transcript_output_delta(
                        &mut ds,
                        &qualified_sid,
                        agent,
                        &local_path,
                        tick > 1,
                        live_tail,
                        final_metrics,
                        now_hub,
                    ) {
                        emitted_sids.insert(qualified_sid);
                        output_deltas.push(ev);
                    }
                }
            }
        }

        // Step 1b: Mirror recent remote `$HOME/.dsh/sessions/*/*/session.v4.jsonl.zstd` archives
        // (including Desktop sessions and dead/closed tmux panes), surface unclaimed archives as
        // resumable `Suspended` sessions, and expose their full mirrored `.zstd` for exact per-day
        // token accounting under `remote:<host>:dsh:<session_id>`.
        if !dsh_zstd_paths.is_empty() && !remote_home.is_empty() {
            const MAX_DSH_ZSTD_PULLS_PER_TICK: usize = 8;
            let mut claimed_dsh_ids: HashSet<String> = HashSet::new();
            let mut claimed_dsh_paths: HashSet<String> = HashSet::new();
            for s in &sessions {
                if s.agent == AgentKind::Dsh && s.state != SessionState::Ended {
                    if let Some(ref rid) = s.resume_id {
                        claimed_dsh_ids.insert(rid.clone());
                    }
                    if let Some(ref tp) = s.transcript_path {
                        claimed_dsh_paths.insert(tp.clone());
                        if let Some(rid) = extract_dsh_session_id_from_path(tp) {
                            claimed_dsh_ids.insert(rid);
                        }
                    }
                }
            }

            let stats_snapshot: HashMap<String, RemoteFileStat> = {
                let ds = self.discovery.lock().unwrap_or_else(|p| p.into_inner());
                dsh_zstd_paths
                    .iter()
                    .filter_map(|p| ds.latest_tr_stats.get(p).copied().map(|st| (p.clone(), st)))
                    .collect()
            };

            let mut pulls_this_tick = 0usize;
            let mut seen_zstd_paths: HashSet<String> = HashSet::new();
            let mut unclaimed_candidates: Vec<(String, String, Option<RemoteFileStat>)> =
                Vec::new();
            for remote_path in dsh_zstd_paths {
                if RemoteTranscriptMirror::validate_remote_transcript_path(
                    &remote_home,
                    &remote_path,
                )
                .is_err()
                {
                    continue;
                }
                let Some(dsh_sid) = extract_dsh_session_id_from_path(&remote_path)
                    .filter(|id| is_safe_dsh_session_id(id))
                else {
                    continue;
                };
                seen_zstd_paths.insert(remote_path.clone());
                if claimed_dsh_ids.contains(&dsh_sid) || claimed_dsh_paths.contains(&remote_path) {
                    continue;
                }
                let stat_opt = stats_snapshot.get(&remote_path).copied();
                let mirror_fresh = self
                    .mirror
                    .full_mirror_file_info(self.host_id.as_str(), AgentKind::Dsh, &remote_path)
                    .is_some()
                    && match stat_opt {
                        Some(st) => {
                            self.mirror.cached_remote_stat(
                                self.host_id.as_str(),
                                AgentKind::Dsh,
                                &remote_path,
                            ) == Some(st)
                        }
                        None => true,
                    };
                if !mirror_fresh && pulls_this_tick < MAX_DSH_ZSTD_PULLS_PER_TICK {
                    pulls_this_tick += 1;
                    if let Err(e) = self
                        .mirror
                        .sync_telemetry_conduit(
                            &self.conduit_pool,
                            lane,
                            &self.transcript_index,
                            self.host_id.as_str(),
                            &remote_home,
                            AgentKind::Dsh,
                            &remote_path,
                            stat_opt,
                            now_hub,
                        )
                        .await
                    {
                        log::debug!(
                            "ssh {} remote dsh archive mirror failed for {}: {e}",
                            self.host_id,
                            remote_path
                        );
                    }
                }
                unclaimed_candidates.push((dsh_sid, remote_path, stat_opt));
            }

            let mut resolved_archives: Vec<ResolvedRemoteDshArchive> = Vec::new();
            for (dsh_sid, remote_path, stat_opt) in unclaimed_candidates {
                let Some((local_mirror, _, mtime_ns_u128)) = self.mirror.full_mirror_file_info(
                    self.host_id.as_str(),
                    AgentKind::Dsh,
                    &remote_path,
                ) else {
                    continue;
                };
                let effective_stat = stat_opt.or_else(|| {
                    self.mirror.cached_remote_stat(
                        self.host_id.as_str(),
                        AgentKind::Dsh,
                        &remote_path,
                    )
                });
                let cached_meta = if let Some(st) = effective_stat {
                    let ds = self.discovery.lock().unwrap_or_else(|p| p.into_inner());
                    ds.dsh_desktop_cache
                        .get(&remote_path)
                        .and_then(|(prev_st, meta_opt)| (*prev_st == st).then(|| meta_opt.clone()))
                } else {
                    None
                };
                let meta_opt = match cached_meta {
                    Some(hit) => hit,
                    None => {
                        let mtime_ns_u64 = mtime_ns_u128.min(u128::from(u64::MAX)) as u64;
                        let parsed_meta = tokio::task::spawn_blocking(move || {
                            crate::core::discover::parse_dsh_desktop_meta(
                                &local_mirror,
                                mtime_ns_u64,
                                now_hub,
                            )
                        })
                        .await
                        .ok()
                        .flatten();
                        if let Some(st) = effective_stat {
                            let mut ds = self.discovery.lock().unwrap_or_else(|p| p.into_inner());
                            ds.dsh_desktop_cache
                                .insert(remote_path.clone(), (st, parsed_meta.clone()));
                        }
                        parsed_meta
                    }
                };
                if let Some(meta) = meta_opt {
                    resolved_archives.push(ResolvedRemoteDshArchive {
                        dsh_sid,
                        remote_path,
                        stat_opt: effective_stat,
                        meta,
                    });
                }
            }

            {
                let mut ds = self.discovery.lock().unwrap_or_else(|p| p.into_inner());
                ds.dsh_desktop_cache
                    .retain(|path, _| seen_zstd_paths.contains(path));
                for ResolvedRemoteDshArchive {
                    dsh_sid,
                    remote_path,
                    stat_opt,
                    meta,
                } in resolved_archives
                {
                    if meta.title.is_none() && meta.last_message.is_none() {
                        continue;
                    }
                    let local_sid = SessionId::new(&dsh_sid);
                    let qualified_sid = qualify_host_session(&self.host_id, &local_sid);
                    if sessions.iter().any(|s| s.session_id == qualified_sid) {
                        continue;
                    }
                    ds.session_lookup.insert(
                        local_sid,
                        RemoteSessionLookup {
                            agent: AgentKind::Dsh,
                            remote_path: remote_path.clone(),
                            latest_stat: stat_opt,
                            metrics: meta.metrics.clone(),
                        },
                    );
                    let short: String = dsh_sid
                        .strip_prefix("session-")
                        .unwrap_or(&dsh_sid)
                        .chars()
                        .take(8)
                        .collect();
                    let default_lbl = format!("dsh-{short}");
                    let ts_ms = if meta.updated_ms > 0 {
                        meta.updated_ms.max(meta.created_ms)
                    } else {
                        now_hub
                    };
                    sessions.push(SessionRecord {
                        session_id: qualified_sid,
                        agent: AgentKind::Dsh,
                        custom_agent: None,
                        pane: None,
                        pane_resolution: PaneResolution::Unknown,
                        cwd: meta.cwd,
                        git_root: None,
                        model: meta.model,
                        effort: meta.effort,
                        state: SessionState::Suspended,
                        state_since_ms: ts_ms,
                        last_event_id: None,
                        last_event_ms: ts_ms,
                        last_message: meta.last_message,
                        last_error: None,
                        parent_session_id: None,
                        is_subagent: false,
                        subagent_count: 0,
                        active_subagents: 0,
                        stage: None,
                        unread_inbox: 0,
                        confidence: Confidence::Heuristic,
                        tmux_target: None,
                        tmux_label: Some(meta.title.unwrap_or(default_lbl)),
                        discovered_only: true,
                        transcript_path: Some(remote_path),
                        metrics: meta.metrics,
                        host_id: Some(self.host_id.clone()),
                        host_display_name: Some(display_name.to_string()),
                        mux_kind: None,
                        resume_id: Some(dsh_sid),
                        suspended_at_ms: None,
                        recovery: None,
                        service_tier: None,
                        agy_orchestrator: None,
                        rollover_from: None,
                        rollover_to: None,
                    });
                }
            }
        }

        // Emit `live_tail` `DaemonEvent::Output` for active panes whose terminal tail changed
        // without already emitting a transcript delta above.
        {
            let mut ds = self.discovery.lock().unwrap_or_else(|p| p.into_inner());
            for rec in &sessions {
                if rec.is_subagent || rec.state == SessionState::Ended {
                    continue;
                }
                if emitted_sids.contains(&rec.session_id) {
                    continue;
                }
                let Some(local_pane) = rec.pane.as_ref().map(|p| {
                    let (_, raw) = starfane_tmux::split_host_prefix(p.as_str());
                    PaneId::new(raw)
                }) else {
                    continue;
                };
                let Some(tail) = tail_map.get(&local_pane) else {
                    continue;
                };
                let h = hash_tail(tail);
                let prev_h = ds.last_emitted_tail_hash.insert(local_pane, h);
                if tick > 1 && prev_h.is_some_and(|ph| ph != h) {
                    output_deltas.push(DaemonEvent::Output {
                        seq: 0,
                        session_id: rec.session_id.clone(),
                        start_seq: None,
                        total_messages: None,
                        appended_messages: Vec::new(),
                        live_tail: Some(tail.clone()),
                        metrics: rec.metrics.clone(),
                        dirty: false,
                    });
                }
            }
            let live_sids: HashSet<&SessionId> = sessions
                .iter()
                .filter(|s| s.state != SessionState::Ended)
                .map(|s| &s.session_id)
                .collect();
            ds.last_emitted_watermarks
                .retain(|sid, _| live_sids.contains(sid));
            ds.last_sessions = sessions.clone();
            ds.available_agents = avail_agents.clone();
        }

        // Proactively pre-warm Hub RAM `TranscriptIndexCache` (`tail(60)`) for top 8 active
        // transcripts in the background so first click in browser hits RAM in <1ms.
        self.spawn_warm_top_transcripts(&sessions, &remote_home, now_hub);

        let elapsed_sync_ms = sync_started
            .elapsed()
            .as_millis()
            .min((RTT_UNSET - 1) as u128) as u64;
        self.last_sync_ms.store(elapsed_sync_ms, Ordering::Release);

        let count = sessions
            .iter()
            .filter(|s| !s.is_subagent && s.state != SessionState::Ended)
            .count();
        Ok(NodeSnapshot {
            host: HostRecord {
                id: self.host_id.clone(),
                display_name: display_name.to_string(),
                kind: HostKind::Ssh,
                status: HostStatus::Online,
                active_endpoint: Some(self.transport.target().to_string()),
                last_seen_ms: Some(now_hub),
                error: None,
                session_count: count,
                rtt_ms: self.transport.rtt_ms(),
                sync_ms: Some(elapsed_sync_ms),
                next_retry_ms: None,
                retry_paused: false,
                has_ssh_target: true,
                auto_suspend_idle_mins: self.auto_suspend_idle_mins,
                available_agents: avail_agents,
            },
            sessions,
            live_pane_ids,
            events,
            output_deltas,
            handoff_statuses: BTreeMap::new(),
        })
    }

    async fn fetch_remote_agy_step_timings(
        &self,
        lane: ConduitLane,
        remote_home: &str,
        conv_id: &str,
    ) -> Vec<AgyStepTiming> {
        let rh = remote_home.trim_end_matches('/');
        if rh.is_empty()
            || conv_id.is_empty()
            || conv_id.contains('/')
            || conv_id.contains("..")
            || !conv_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return Vec::new();
        }
        let db_path = format!("{rh}/.gemini/antigravity-cli/conversations/{conv_id}.db");
        let db_q = shell_single_quote(&db_path);
        let script = format!(
            r#"{bootstrap}_db={db_q}
if [ -f "$_db" ] && [ ! -L "$_db" ] && command -v sqlite3 >/dev/null 2>&1; then
  _tab=$(printf '\t')
  _sql='SELECT idx, hex(metadata) FROM steps WHERE step_type=15 AND status=3 AND metadata IS NOT NULL ORDER BY idx DESC LIMIT 20;'
  sqlite3 -readonly -separator "$_tab" "$_db" "$_sql" 2>/dev/null || sqlite3 -separator "$_tab" "file:${{_db}}?immutable=1" "$_sql" 2>/dev/null || true
fi
"#,
            bootstrap = REMOTE_PATH_BOOTSTRAP,
            db_q = db_q,
        );
        let Ok(out) = self
            .exec_conduit_idempotent(lane, &script, None, self.transport.timeout())
            .await
        else {
            return Vec::new();
        };
        if !out.success() {
            return Vec::new();
        }
        let stdout = out.into_utf8_lossy().stdout;
        parse_agy_step_timing_tsv(&stdout)
    }

    #[allow(clippy::too_many_arguments)]
    fn build_transcript_output_delta(
        &self,
        ds: &mut SshDiscoveryState,
        qualified_sid: &SessionId,
        agent: AgentKind,
        local_path: &Path,
        allow_emit: bool,
        live_tail: Option<String>,
        metrics: Option<SessionMetrics>,
        now_ms: u64,
    ) -> Option<DaemonEvent> {
        let prev_opt = ds.last_emitted_watermarks.get(qualified_sid).copied();
        let snap = self.transcript_index.sync_output_delta_snapshot(
            agent,
            local_path,
            prev_opt,
            allow_emit,
            true,
            SSH_INLINE_OUTPUT_MAX_TURNS,
            now_ms,
        )?;
        ds.last_emitted_watermarks
            .insert(qualified_sid.clone(), snap.watermark);
        let d = snap.delta?;
        if d.dirty || d.appended_messages.is_empty() {
            return Some(DaemonEvent::Output {
                seq: 0,
                session_id: qualified_sid.clone(),
                start_seq: d.start_seq,
                total_messages: d.total_messages,
                appended_messages: Vec::new(),
                live_tail,
                metrics,
                dirty: true,
            });
        }
        if let Some(values) = Self::serialize_inline_output_messages(
            &d.appended_messages,
            SSH_INLINE_OUTPUT_MAX_BYTES,
        ) {
            return Some(DaemonEvent::Output {
                seq: 0,
                session_id: qualified_sid.clone(),
                start_seq: d.start_seq,
                total_messages: d.total_messages,
                appended_messages: values,
                live_tail,
                metrics,
                dirty: false,
            });
        }
        Some(DaemonEvent::Output {
            seq: 0,
            session_id: qualified_sid.clone(),
            start_seq: d.start_seq,
            total_messages: d.total_messages,
            appended_messages: Vec::new(),
            live_tail,
            metrics,
            dirty: true,
        })
    }

    fn serialize_inline_output_messages(
        messages: &[TranscriptMessage],
        max_bytes: usize,
    ) -> Option<Vec<serde_json::Value>> {
        if messages.is_empty() {
            return None;
        }
        let mut values = Vec::with_capacity(messages.len());
        let mut total_bytes = 0usize;
        for m in messages {
            let v = serde_json::to_value(m).ok()?;
            total_bytes = total_bytes.saturating_add(v.to_string().len());
            if total_bytes > max_bytes {
                return None;
            }
            values.push(v);
        }
        (!values.is_empty()).then_some(values)
    }

    fn spawn_warm_top_transcripts(
        &self,
        sessions: &[SessionRecord],
        remote_home: &str,
        now_ms: u64,
    ) {
        if remote_home.is_empty()
            || self
                .warm_in_flight
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
        {
            return;
        }
        let mut candidates: Vec<(u8, u64, AgentKind, String, Option<RemoteFileStat>)> = {
            let ds = self.discovery.lock().unwrap_or_else(|p| p.into_inner());
            sessions
                .iter()
                .filter(|s| !s.is_subagent && s.state != SessionState::Ended && !s.agent.is_shell())
                .filter_map(|s| {
                    let path = s.transcript_path.as_ref()?.clone();
                    let stat = ds.latest_tr_stats.get(&path).copied();
                    let prio = match s.state {
                        SessionState::Working => 3,
                        SessionState::Starting
                        | SessionState::NeedsPermission
                        | SessionState::NeedsInput => 2,
                        _ => 1,
                    };
                    Some((prio, s.last_event_ms, s.agent, path, stat))
                })
                .collect()
        };
        if candidates.is_empty() {
            self.warm_in_flight.store(false, Ordering::Release);
            return;
        }
        candidates.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
        candidates.truncate(SSH_WARM_TOP_N);

        let pool = self.conduit_pool.clone();
        let mirror = self.mirror.clone();
        let tr_cache = self.transcript_index.clone();
        let host_id = self.host_id.clone();
        let rhome = remote_home.to_string();
        let flag = self.warm_in_flight.clone();

        tokio::spawn(async move {
            for (_, _, agent, remote_path, stat) in candidates {
                if RemoteTranscriptMirror::validate_remote_transcript_path(&rhome, &remote_path)
                    .is_err()
                {
                    continue;
                }
                if let Ok(sync_res) = mirror
                    .ensure_fresh_conduit(
                        &pool,
                        ConduitLane::Background,
                        host_id.as_str(),
                        &rhome,
                        agent,
                        &remote_path,
                        stat,
                        false,
                    )
                    .await
                {
                    let _ = tr_cache.get_page_or_sync(
                        agent,
                        &sync_res.local_path,
                        TranscriptQuery::tail(60),
                        None,
                        now_ms,
                    );
                }
            }
            flag.store(false, Ordering::Release);
        });
    }

    /// Fast targeted sync (~18ms single-RTT on `ConduitLane::Interactive`) for dirty panes signaled
    /// by `SshTmuxControlWatcher`, skipping full `ps`/`sqlite3`/`lsof` unless pane topology changed.
    async fn run_sync_dirty_panes_inner(
        &self,
        display_name: &str,
        dirty_panes: &[PaneId],
        claimed_external_ids: &HashSet<String>,
    ) -> Result<NodeSnapshot, String> {
        if dirty_panes.is_empty() {
            return self
                .run_sync_inner(display_name, claimed_external_ids, false)
                .await;
        }

        let (
            remote_home,
            has_baseline,
            unknown_pane,
            targets,
            cached_sessions,
            cached_avail_agents,
        ) = {
            let ds = self.discovery.lock().unwrap_or_else(|p| p.into_inner());
            let rh = ds.remote_home.clone().unwrap_or_default();
            let has_base = !rh.is_empty() && !ds.last_sessions.is_empty();
            let mut seen = HashSet::new();
            let mut unknown = false;
            let mut tgts: Vec<DirtyPaneTarget> = Vec::new();
            for p in dirty_panes {
                if is_zellij_pane_id(p.as_str()) {
                    // Zellij dirty refresh uses full single-RTT discovery.
                    unknown = true;
                    break;
                }
                if validate_tmux_pane_id(p).is_err() || !seen.insert(p.clone()) {
                    continue;
                }
                let Some(&agent) = ds.pane_agent.get(p) else {
                    // Unknown pane -> topology may have changed, trigger full sync!
                    unknown = true;
                    break;
                };
                if agent.is_shell() && !self.include_shell_panes {
                    continue;
                }
                let hot = ds.resolved_by_pane.get(p).map(|res| {
                    let (ino, offset) = if res.path.ends_with(".zstd") || res.path.ends_with(".zst")
                    {
                        (0, 0)
                    } else {
                        self.mirror
                            .cached_sync_cursor(self.host_id.as_str(), agent, &res.path)
                            .unwrap_or((0, 0))
                    };
                    HotCursorSpec {
                        path: res.path.clone(),
                        ino,
                        offset,
                    }
                });
                tgts.push(DirtyPaneTarget {
                    pane: p.clone(),
                    agent,
                    hot,
                });
            }
            let cached = if !unknown && has_base && tgts.is_empty() {
                Some(ds.last_sessions.clone())
            } else {
                None
            };
            (
                rh,
                has_base,
                unknown,
                tgts,
                cached,
                ds.available_agents.clone(),
            )
        };

        if unknown_pane || !has_baseline {
            return self
                .run_sync_inner(display_name, claimed_external_ids, false)
                .await;
        }
        if targets.is_empty() {
            let sessions = cached_sessions.unwrap_or_default();
            let count = sessions
                .iter()
                .filter(|s| !s.is_subagent && s.state != SessionState::Ended)
                .count();
            return Ok(NodeSnapshot {
                host: HostRecord {
                    id: self.host_id.clone(),
                    display_name: display_name.to_string(),
                    kind: HostKind::Ssh,
                    status: HostStatus::Online,
                    active_endpoint: Some(self.transport.target().to_string()),
                    last_seen_ms: Some(id::now_ms()),
                    error: None,
                    session_count: count,
                    rtt_ms: self.transport.rtt_ms(),
                    sync_ms: self.sync_ms(),
                    next_retry_ms: None,
                    retry_paused: false,
                    has_ssh_target: true,
                    auto_suspend_idle_mins: self.auto_suspend_idle_mins,
                    available_agents: cached_avail_agents,
                },
                sessions,
                live_pane_ids: HashSet::new(),
                events: Vec::new(),
                output_deltas: Vec::new(),
                handoff_statuses: BTreeMap::new(),
            });
        }

        let script = self.build_dirty_panes_script(&targets);
        let started = Instant::now();
        let out = match self
            .exec_conduit_idempotent(
                ConduitLane::Interactive,
                &script,
                None,
                self.transport.timeout(),
            )
            .await
        {
            Ok(o) if o.success() => o.into_utf8_lossy(),
            Ok(o) => {
                let msg = format!(
                    "ssh {} dirty sync failed (exit {:?}): {}",
                    self.host_id,
                    o.exit_code,
                    o.stderr.trim()
                );
                self.circuit
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .record_failure(id::now_ms(), msg.clone());
                return Err(msg);
            }
            Err(e) => {
                let msg = e.to_string();
                self.circuit
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .record_failure(id::now_ms(), msg.clone());
                return Err(msg);
            }
        };

        let parsed = parse_dirty_panes_output(&out.stdout);
        // If any dirty pane disappeared, died, switched foreground command, or is a Codex pane
        // whose live status-bar thread title changed (`/resume` or `/new`), fall back to full sync.
        let need_full_fallback = !parsed.missing_panes.is_empty() || {
            let ds = self.discovery.lock().unwrap_or_else(|p| p.into_inner());
            let meta_changed = parsed.pane_metas.iter().any(|(pane, meta)| {
                meta.dead
                    || ds
                        .tail_cache
                        .get(pane)
                        .is_some_and(|e| e.current_command != meta.current_command)
            });
            let codex_title_changed = targets.iter().any(|t| {
                if t.agent != AgentKind::Codex {
                    return false;
                }
                let Some(new_tail) = parsed.captured_tails.get(&t.pane) else {
                    return false;
                };
                let new_title = extract_codex_status_title(new_tail);
                let prev_title = ds
                    .resolved_by_pane
                    .get(&t.pane)
                    .and_then(|r| r.title_hint.as_deref())
                    .map(str::to_string)
                    .or_else(|| {
                        ds.tail_cache
                            .get(&t.pane)
                            .and_then(|e| extract_codex_status_title(&e.tail))
                    });
                new_title != prev_title
                    || (new_title.is_some() && !ds.resolved_by_pane.contains_key(&t.pane))
            });
            let dsh_newly_resolved = targets.iter().any(|t| {
                t.agent == AgentKind::Dsh
                    && !ds.resolved_by_pane.contains_key(&t.pane)
                    && parsed
                        .captured_tails
                        .get(&t.pane)
                        .is_some_and(|tail| extract_dsh_banner_session_id(tail).is_some())
            });
            meta_changed || codex_title_changed || dsh_newly_resolved
        };
        if need_full_fallback {
            return self
                .run_sync_inner(display_name, claimed_external_ids, false)
                .await;
        }

        let now_hub = id::now_ms();
        self.circuit
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .record_success();

        // Offload inline delta mirror writes & JSONL indexing onto blocking pool so async runtime
        // never stalls on sync file I/O.
        let mut inline_jobs = Vec::new();
        let mut fallback_targets = Vec::new();
        for target in &targets {
            let pane = &target.pane;
            let agent = target.agent;
            let Some(ref hot) = target.hot else {
                continue;
            };
            let remote_path = &hot.path;
            let Some(&stat) = parsed.tr_stats.get(remote_path) else {
                continue;
            };
            let prev_stat = {
                let ds = self.discovery.lock().unwrap_or_else(|p| p.into_inner());
                ds.resolved_by_pane.get(pane).and_then(|r| r.last_stat)
            };
            if prev_stat.is_some_and(|ps| {
                ps.ino == stat.ino && ps.size == stat.size && ps.mtime_s == stat.mtime_s
            }) {
                continue;
            }
            if RemoteTranscriptMirror::validate_remote_transcript_path(&remote_home, remote_path)
                .is_err()
            {
                continue;
            }
            if let Some(hd) = parsed.hot_deltas.get(remote_path) {
                if hd.stat.ino == stat.ino && hd.stat.size == stat.size {
                    inline_jobs.push((
                        pane.clone(),
                        agent,
                        remote_path.clone(),
                        stat,
                        hd.stat,
                        hd.base_offset,
                        hd.bytes.clone(),
                    ));
                    continue;
                }
            }
            fallback_targets.push((pane.clone(), agent, remote_path.clone(), stat));
        }
        let mut mirror_updates: Vec<DirtyMirrorUpdate> = Vec::new();
        if !inline_jobs.is_empty() {
            let mirror = self.mirror.clone();
            let tr_index = self.transcript_index.clone();
            let host_id = self.host_id.clone();
            let rhome = remote_home.clone();
            let (done_updates, failed_jobs) = tokio::task::spawn_blocking(move || {
                let mut ok_updates = Vec::new();
                let mut err_fallbacks = Vec::new();
                for (pane, agent, remote_path, stat, hd_stat, base_offset, bytes) in inline_jobs {
                    if let Ok(sync_res) = mirror.ingest_inline_delta(
                        host_id.as_str(),
                        &rhome,
                        agent,
                        &remote_path,
                        hd_stat,
                        base_offset,
                        &bytes,
                    ) {
                        let (metrics, model, effort) =
                            tr_index.sync_and_telemetry(agent, &sync_res.local_path, now_hub);
                        ok_updates.push(DirtyMirrorUpdate {
                            pane,
                            agent,
                            remote_path,
                            stat,
                            local_path: sync_res.local_path,
                            metrics,
                            model,
                            effort,
                        });
                    } else {
                        err_fallbacks.push((pane, agent, remote_path, stat));
                    }
                }
                (ok_updates, err_fallbacks)
            })
            .await
            .unwrap_or_default();
            mirror_updates.extend(done_updates);
            fallback_targets.extend(failed_jobs);
        }
        for (pane, agent, remote_path, stat) in fallback_targets {
            if let Ok((metrics, model, effort, sync_res)) = self
                .mirror
                .sync_telemetry_conduit(
                    &self.conduit_pool,
                    ConduitLane::Interactive,
                    &self.transcript_index,
                    self.host_id.as_str(),
                    &remote_home,
                    agent,
                    &remote_path,
                    Some(stat),
                    now_hub,
                )
                .await
            {
                mirror_updates.push(DirtyMirrorUpdate {
                    pane,
                    agent,
                    remote_path,
                    stat,
                    local_path: sync_res.local_path,
                    metrics,
                    model,
                    effort,
                });
            }
        }

        if !mirror_updates.is_empty() && !remote_home.is_empty() {
            let cached_models: HashMap<PaneId, String> = {
                let ds = self.discovery.lock().unwrap_or_else(|p| p.into_inner());
                ds.resolved_by_pane
                    .iter()
                    .filter_map(|(p, r)| r.model.as_ref().map(|m| (p.clone(), m.clone())))
                    .collect()
            };
            for upd in &mut mirror_updates {
                if upd.agent != AgentKind::Agy {
                    continue;
                }
                let Some(conv_id) = extract_session_id_from_transcript_path(
                    AgentKind::Agy,
                    Path::new(&upd.remote_path),
                ) else {
                    continue;
                };
                let timings = self
                    .fetch_remote_agy_step_timings(ConduitLane::Interactive, &remote_home, &conv_id)
                    .await;
                if !timings.is_empty() {
                    let model_hint = upd
                        .model
                        .as_deref()
                        .or_else(|| cached_models.get(&upd.pane).map(String::as_str));
                    if let Some(enriched) = agy_step_timings_to_metrics(
                        &timings,
                        model_hint,
                        upd.metrics.clone(),
                        now_hub,
                    ) {
                        upd.metrics = Some(enriched);
                    }
                }
            }
        }

        let mut events = Vec::new();
        let mut output_deltas = Vec::new();
        let mut emitted_sids = HashSet::new();

        let (sessions, avail_agents_dirty) = {
            let mut ds = self.discovery.lock().unwrap_or_else(|p| p.into_inner());
            let mut sessions = ds.last_sessions.clone();
            for (path, stat) in &parsed.tr_stats {
                ds.latest_tr_stats.insert(path.clone(), *stat);
            }

            // Apply updated pane tails & heuristic state watch.
            for target in &targets {
                let pane = &target.pane;
                let agent = target.agent;
                let local_sid = legacy_session_id(pane);
                let qualified_sid = qualify_host_session(&self.host_id, &local_sid);
                let qualified_pane = qualify_host_pane(&self.host_id, pane);
                let agent_pid = ds.pane_agent_pid.get(pane).copied();
                if let (Some(meta), Some(tail)) =
                    (parsed.pane_metas.get(pane), parsed.captured_tails.get(pane))
                {
                    ds.tail_cache.insert(
                        pane.clone(),
                        SshTailCacheEntry {
                            history_size: meta.history_size,
                            cursor_x: meta.cursor_x,
                            cursor_y: meta.cursor_y,
                            in_mode: meta.in_mode,
                            current_command: meta.current_command.clone(),
                            agent_pid,
                            tail: tail.clone(),
                        },
                    );
                    if let Some(rec) = sessions.iter_mut().find(|s| s.session_id == qualified_sid) {
                        let (st, st_since, last_ev_ms, last_err, hev) = apply_ssh_pane_tail_watch(
                            &mut ds.pane_watch,
                            pane,
                            &qualified_sid,
                            &qualified_pane,
                            agent,
                            rec.cwd.as_deref(),
                            rec.model.as_deref(),
                            tail,
                            rec.state,
                            now_hub,
                        );
                        rec.state = st;
                        rec.state_since_ms = st_since;
                        rec.last_event_ms = last_ev_ms;
                        rec.last_error = last_err;
                        if let Some(ev) = hev {
                            events.push(ev);
                        }
                        if let Some(st_m) = parse_status_line_metrics(agent, tail, now_hub) {
                            let tr_m = ds
                                .resolved_by_pane
                                .get(pane)
                                .and_then(|r| r.metrics.clone());
                            rec.metrics = merge_metrics(tr_m, Some(st_m));
                        }
                        if matches!(agent, AgentKind::Codex | AgentKind::Agy)
                            && (rec.model.is_none() || rec.effort.is_none())
                        {
                            let (st_model, st_effort) = match agent {
                                AgentKind::Codex => parse_codex_status_line_model_effort(tail),
                                AgentKind::Agy => {
                                    crate::core::metrics::parse_agy_status_line_model_effort(tail)
                                }
                                _ => (None, None),
                            };
                            if rec.model.is_none() {
                                rec.model = st_model;
                            }
                            if rec.effort.is_none() {
                                rec.effort = st_effort;
                            }
                        }
                    }
                }
            }

            // Apply transcript delta updates & emit `DaemonEvent::Output`.
            for DirtyMirrorUpdate {
                pane,
                agent,
                remote_path,
                stat,
                local_path,
                metrics: tr_metrics,
                model: tr_model,
                effort: tr_effort,
            } in mirror_updates
            {
                let valid_model = tr_model
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| crate::core::metrics::is_usable_transcript_model(agent, s))
                    .map(str::to_string);
                let valid_effort = tr_effort.or_else(|| {
                    (agent == AgentKind::Agy)
                        .then(|| {
                            valid_model
                                .as_deref()
                                .and_then(extract_agy_effort_from_model)
                        })
                        .flatten()
                });
                if let Some(entry) = ds.resolved_by_pane.get_mut(&pane) {
                    if entry.path == remote_path {
                        entry.last_stat = Some(stat);
                        entry.metrics = tr_metrics.clone();
                        if valid_model.is_some() {
                            entry.model = valid_model.clone();
                        }
                        if valid_effort.is_some() {
                            entry.effort = valid_effort.clone();
                        }
                    }
                }
                let local_sid = legacy_session_id(&pane);
                let qualified_sid = qualify_host_session(&self.host_id, &local_sid);
                let mut final_metrics = tr_metrics.clone();
                if let Some(rec) = sessions.iter_mut().find(|s| s.session_id == qualified_sid) {
                    if let Some(ref m) = valid_model {
                        rec.model = Some(m.clone());
                    }
                    if let Some(ref e) = valid_effort {
                        rec.effort = Some(e.clone());
                    }
                    let st_metrics = rec
                        .metrics
                        .as_ref()
                        .filter(|m| m.source == "status_line")
                        .cloned();
                    let merged = merge_metrics(tr_metrics.clone(), st_metrics);
                    if merged.is_some() {
                        rec.metrics = merged.clone();
                        final_metrics = merged;
                    }
                    if let Some(lk) = ds.session_lookup.get_mut(&local_sid) {
                        lk.latest_stat = Some(stat);
                        lk.metrics = rec.metrics.clone();
                    }
                }
                let live_tail = parsed.captured_tails.get(&pane).cloned();
                if let Some(ev) = self.build_transcript_output_delta(
                    &mut ds,
                    &qualified_sid,
                    agent,
                    &local_path,
                    true,
                    live_tail,
                    final_metrics,
                    now_hub,
                ) {
                    emitted_sids.insert(qualified_sid);
                    output_deltas.push(ev);
                }
            }

            // Emit `live_tail` `DaemonEvent::Output` for dirty panes whose tail changed.
            for target in &targets {
                let pane = &target.pane;
                let qualified_sid = qualify_host_session(&self.host_id, &legacy_session_id(pane));
                if emitted_sids.contains(&qualified_sid) {
                    continue;
                }
                let Some(tail) = parsed.captured_tails.get(pane) else {
                    continue;
                };
                let h = hash_tail(tail);
                let prev_h = ds.last_emitted_tail_hash.insert(pane.clone(), h);
                if prev_h.is_none_or(|ph| ph != h) {
                    let metrics = sessions
                        .iter()
                        .find(|s| s.session_id == qualified_sid)
                        .and_then(|s| s.metrics.clone());
                    output_deltas.push(DaemonEvent::Output {
                        seq: 0,
                        session_id: qualified_sid,
                        start_seq: None,
                        total_messages: None,
                        appended_messages: Vec::new(),
                        live_tail: Some(tail.clone()),
                        metrics,
                        dirty: false,
                    });
                }
            }

            ds.last_sessions = sessions.clone();
            (sessions, ds.available_agents.clone())
        };

        let elapsed_ms = started.elapsed().as_millis().min((RTT_UNSET - 1) as u128) as u64;
        self.last_sync_ms.store(elapsed_ms, Ordering::Release);
        let live_pane_ids: HashSet<PaneId> = sessions
            .iter()
            .filter(|s| s.state != SessionState::Ended)
            .filter_map(|s| s.pane.clone())
            .collect();
        let count = sessions
            .iter()
            .filter(|s| !s.is_subagent && s.state != SessionState::Ended)
            .count();
        let dirty_panes_set: HashSet<PaneId> = targets.iter().map(|t| t.pane.clone()).collect();
        let mut dirty_sids: HashSet<SessionId> = sessions
            .iter()
            .filter(|s| s.pane.as_ref().is_some_and(|p| dirty_panes_set.contains(p)))
            .map(|s| s.session_id.clone())
            .collect();
        for ev in &events {
            dirty_sids.insert(ev.session_id.clone());
        }
        for delta in &output_deltas {
            if let DaemonEvent::Output { session_id, .. } = delta {
                dirty_sids.insert(session_id.clone());
            }
        }
        let partial_sessions: Vec<SessionRecord> = sessions
            .into_iter()
            .filter(|s| {
                dirty_sids.contains(&s.session_id)
                    || s.parent_session_id
                        .as_ref()
                        .is_some_and(|pid| dirty_sids.contains(pid))
            })
            .collect();
        Ok(NodeSnapshot {
            host: HostRecord {
                id: self.host_id.clone(),
                display_name: display_name.to_string(),
                kind: HostKind::Ssh,
                status: HostStatus::Online,
                active_endpoint: Some(self.transport.target().to_string()),
                last_seen_ms: Some(now_hub),
                error: None,
                session_count: count,
                rtt_ms: self.transport.rtt_ms(),
                sync_ms: Some(elapsed_ms),
                next_retry_ms: None,
                retry_paused: false,
                has_ssh_target: true,
                auto_suspend_idle_mins: self.auto_suspend_idle_mins,
                available_agents: avail_agents_dirty,
            },
            sessions: partial_sessions,
            live_pane_ids,
            events,
            output_deltas,
            handoff_statuses: BTreeMap::new(),
        })
    }
}

#[derive(Debug, Clone)]
struct HotCursorSpec {
    path: String,
    ino: u64,
    offset: u64,
}

#[derive(Debug, Clone)]
struct DirtyPaneTarget {
    pane: PaneId,
    agent: AgentKind,
    hot: Option<HotCursorSpec>,
}

struct DirtyMirrorUpdate {
    pane: PaneId,
    agent: AgentKind,
    remote_path: String,
    stat: RemoteFileStat,
    local_path: PathBuf,
    metrics: Option<SessionMetrics>,
    model: Option<String>,
    effort: Option<String>,
}

#[derive(Debug, Clone)]
struct DirtyPaneMeta {
    dead: bool,
    in_mode: bool,
    history_size: u32,
    cursor_x: u32,
    cursor_y: u32,
    current_command: String,
}

#[derive(Debug, Default)]
struct ParsedDirtyPanes {
    missing_panes: Vec<PaneId>,
    pane_metas: HashMap<PaneId, DirtyPaneMeta>,
    captured_tails: HashMap<PaneId, String>,
    tr_stats: HashMap<String, RemoteFileStat>,
    hot_deltas: HashMap<String, InlineHotDelta>,
}

fn parse_dirty_panes_output(stdout: &str) -> ParsedDirtyPanes {
    let clean = stdout.replace("\r\n", "\n");
    let (panes_part, deltas_part) = match split_marker_line_last(&clean, SEC_HOT_DELTAS) {
        Some((p, d)) => (p, d),
        None => (clean.as_str(), ""),
    };
    let mut out = ParsedDirtyPanes::default();
    let mut cur_pane: Option<PaneId> = None;
    let mut cur_buf = String::new();
    for line in panes_part.lines() {
        if let Some(pid_raw) = line.strip_prefix("__SF_DIRTY_MISSING__ ") {
            out.missing_panes.push(PaneId::new(pid_raw.trim()));
        } else if let Some(rest) = line.strip_prefix("__SF_DIRTY_META__ ") {
            let fields = starfane_tmux::split_tmux_fields(rest);
            if fields.len() >= 7 {
                let pane = PaneId::new(fields[0].trim());
                out.pane_metas.insert(
                    pane,
                    DirtyPaneMeta {
                        dead: fields[1].trim() == "1",
                        in_mode: fields[2].trim() == "1",
                        history_size: fields[3].trim().parse::<u32>().unwrap_or(0),
                        cursor_x: fields[4].trim().parse::<u32>().unwrap_or(0),
                        cursor_y: fields[5].trim().parse::<u32>().unwrap_or(0),
                        current_command: fields[6].trim().to_string(),
                    },
                );
            }
        } else if let Some(pid_raw) = line.strip_prefix("__SF_TAIL_BEGIN__ ") {
            cur_pane = Some(PaneId::new(pid_raw.trim()));
            cur_buf.clear();
        } else if let Some(pid_raw) = line.strip_prefix("__SF_TAIL_END__ ") {
            if let Some(p) = cur_pane.take() {
                if p.as_str() == pid_raw.trim() {
                    out.captured_tails
                        .insert(p, trim_and_cap_tail(&cur_buf, 64, MAX_CAPTURE_BYTES));
                }
            }
            cur_buf.clear();
        } else if cur_pane.is_some() {
            if !cur_buf.is_empty() {
                cur_buf.push('\n');
            }
            cur_buf.push_str(line);
        }
    }
    for line in deltas_part.lines() {
        if let Some(rest) = line.strip_prefix("__SF_DIRTY_STAT__ ") {
            if let Some((stat, path)) = parse_stat_and_path(rest) {
                out.tr_stats.insert(path, stat);
            }
        }
    }
    parse_hot_deltas_section(deltas_part, &mut out.hot_deltas);
    out
}

// ---------------------------------------------------------------------------
// Zero-Install `SshTmuxControlWatcher` (`tmux -C` + Multi-Session Digest)
// ---------------------------------------------------------------------------

/// Parsed control-mode notification/framing line from `tmux -C`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TmuxControlEvent {
    Output(PaneId),
    ExtendedOutput(PaneId),
    Pause(PaneId),
    Continue(PaneId),
    TopologyChanged { pane: Option<PaneId> },
    Begin { cmd_num: u64 },
    End { cmd_num: u64 },
    Error { cmd_num: u64 },
    Exit(String),
}

/// Parse a single line emitted by `tmux -C` control mode.
pub fn parse_tmux_control_line(line: &str) -> Option<TmuxControlEvent> {
    let trimmed = line.trim_end_matches(['\r', '\n']);
    if !trimmed.starts_with('%') {
        return None;
    }
    let mut parts = trimmed.split_whitespace();
    let tag = parts.next()?;
    let parse_pane_tok = |tok: Option<&str>| -> Option<PaneId> {
        let s = tok?;
        if s.len() > 1 && s.starts_with('%') && s[1..].bytes().all(|b| b.is_ascii_digit()) {
            Some(PaneId::new(s))
        } else {
            None
        }
    };
    match tag {
        "%output" => Some(TmuxControlEvent::Output(parse_pane_tok(parts.next())?)),
        "%extended-output" => Some(TmuxControlEvent::ExtendedOutput(parse_pane_tok(
            parts.next(),
        )?)),
        "%pause" => Some(TmuxControlEvent::Pause(parse_pane_tok(parts.next())?)),
        "%continue" => Some(TmuxControlEvent::Continue(parse_pane_tok(parts.next())?)),
        "%pane-mode-changed" => Some(TmuxControlEvent::TopologyChanged {
            pane: parse_pane_tok(parts.next()),
        }),
        "%window-add"
        | "%window-close"
        | "%window-renamed"
        | "%unlinked-window-add"
        | "%unlinked-window-close"
        | "%unlinked-window-renamed"
        | "%layout-change"
        | "%sessions-changed"
        | "%session-changed"
        | "%session-renamed" => Some(TmuxControlEvent::TopologyChanged { pane: None }),
        "%begin" => {
            let _ts = parts.next();
            let cmd_num = parts
                .next()
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0);
            Some(TmuxControlEvent::Begin { cmd_num })
        }
        "%end" => {
            let _ts = parts.next();
            let cmd_num = parts
                .next()
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0);
            Some(TmuxControlEvent::End { cmd_num })
        }
        "%error" => {
            let _ts = parts.next();
            let cmd_num = parts
                .next()
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0);
            Some(TmuxControlEvent::Error { cmd_num })
        }
        "%exit" => {
            let reason = trimmed
                .strip_prefix("%exit")
                .unwrap_or("")
                .trim()
                .to_string();
            Some(TmuxControlEvent::Exit(reason))
        }
        _ => None,
    }
}

/// Compact per-pane state digest emitted by zero-fork in-control `tmux list-panes -a -F`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaneDigest {
    pub pane_id: PaneId,
    pub history_size: u32,
    pub cursor_x: u32,
    pub cursor_y: u32,
    pub in_mode: bool,
    pub dead: bool,
    pub current_command: String,
}

/// Parse one pipe-delimited line from `list-panes -a -F '#{pane_id}|#{history_size}|#{cursor_x}|#{cursor_y}|#{pane_in_mode}|#{pane_dead}|#{pane_current_command}'`.
pub fn parse_pane_digest_line(line: &str) -> Option<PaneDigest> {
    let trimmed = line.trim();
    if !trimmed.starts_with('%') {
        return None;
    }
    let mut parts = trimmed.splitn(7, '|');
    let pane_raw = parts.next()?;
    if pane_raw.len() <= 1 || !pane_raw[1..].bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let history_size = parts.next()?.parse::<u32>().ok()?;
    let cursor_x = parts.next()?.parse::<u32>().ok()?;
    let cursor_y = parts.next()?.parse::<u32>().ok()?;
    let in_mode = parts.next()? == "1";
    let dead = parts.next()? == "1";
    let current_command = parts.next()?.to_string();
    Some(PaneDigest {
        pane_id: PaneId::new(pane_raw),
        history_size,
        cursor_x,
        cursor_y,
        in_mode,
        dead,
        current_command,
    })
}

/// Result of comparing two consecutive multi-session `list-panes -a` digests.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct DigestDiff {
    pub topology_changed: bool,
    pub dirty_panes: Vec<PaneId>,
}

/// Compare `cur` against `prev`, classifying added/removed/dead/command-changed panes as
/// `topology_changed` (`FullSync`) and cursor/history/mode changes as targeted `dirty_panes`.
pub fn diff_pane_digests(prev: &HashMap<PaneId, PaneDigest>, cur: &[PaneDigest]) -> DigestDiff {
    let mut diff = DigestDiff::default();
    if prev.is_empty() {
        return diff;
    }
    let mut seen = HashSet::with_capacity(cur.len());
    for d in cur {
        seen.insert(&d.pane_id);
        match prev.get(&d.pane_id) {
            None => {
                diff.topology_changed = true;
            }
            Some(old) => {
                if old.dead != d.dead || old.current_command != d.current_command {
                    diff.topology_changed = true;
                } else if old.history_size != d.history_size
                    || old.cursor_x != d.cursor_x
                    || old.cursor_y != d.cursor_y
                    || old.in_mode != d.in_mode
                {
                    diff.dirty_panes.push(d.pane_id.clone());
                }
            }
        }
    }
    if prev.keys().any(|k| !seen.contains(k)) {
        diff.topology_changed = true;
    }
    diff
}

/// Read up to `max_keep` bytes of the next `\n`-terminated line and drain any trailing bytes
/// beyond `max_keep` without allocating unbounded memory (defends against giant `%output` floods).
async fn read_control_line_prefix<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    max_keep: usize,
) -> std::io::Result<Option<String>> {
    let mut buf = Vec::with_capacity(256);
    let mut saw_any = false;
    loop {
        let avail = reader.fill_buf().await?;
        if avail.is_empty() {
            return if saw_any {
                Ok(Some(String::from_utf8_lossy(&buf).into_owned()))
            } else {
                Ok(None)
            };
        }
        saw_any = true;
        if let Some(pos) = avail.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            let keep = max_keep.saturating_sub(buf.len()).min(pos);
            if keep > 0 {
                buf.extend_from_slice(&avail[..keep]);
            }
            reader.consume(take);
            if buf.ends_with(b"\r") {
                buf.pop();
            }
            return Ok(Some(String::from_utf8_lossy(&buf).into_owned()));
        }
        let n = avail.len();
        let keep = max_keep.saturating_sub(buf.len()).min(n);
        if keep > 0 {
            buf.extend_from_slice(&avail[..keep]);
        }
        reader.consume(n);
    }
}

struct SshTmuxControlWatcher {
    host_id: HostId,
    ssh: Arc<SshExec>,
    tmux_cmd: String,
    include_shell_panes: bool,
    circuit: Arc<Mutex<HostCircuitBreaker>>,
    discovery: Arc<Mutex<SshDiscoveryState>>,
    sse_activity: Option<SseActivityHandle>,
}

impl SshTmuxControlWatcher {
    fn sse_active(&self) -> bool {
        match self.sse_activity {
            None => true,
            Some((ref cnt, _)) => cnt.load(Ordering::Acquire) > 0,
        }
    }

    fn debounce_ms(&self) -> u64 {
        if self.sse_active() {
            WATCH_DEBOUNCE_MS
        } else {
            WATCH_DEBOUNCE_IDLE_MS
        }
    }
}

async fn shutdown_control_watch_child(
    mut child: tokio::process::Child,
    stdin: Option<tokio::process::ChildStdin>,
) {
    drop(stdin);
    if tokio::time::timeout(Duration::from_millis(120), child.wait())
        .await
        .is_ok()
    {
        return;
    }
    let _ = child.kill().await;
    let _ = tokio::time::timeout(Duration::from_millis(200), child.wait()).await;
}

impl SshTmuxControlWatcher {
    fn pane_is_interesting(&self, pane: &PaneId) -> bool {
        if self.include_shell_panes {
            return true;
        }
        let ds = self.discovery.lock().unwrap_or_else(|p| p.into_inner());
        if ds.pane_agent.is_empty() {
            return true;
        }
        ds.pane_agent
            .get(pane)
            .is_some_and(|agent| !agent.is_shell())
    }

    fn digest_interval(&self) -> Duration {
        let active = self
            .discovery
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .has_active_session();
        if active {
            Duration::from_millis(WATCH_DIGEST_ACTIVE_MS)
        } else {
            Duration::from_millis(WATCH_DIGEST_IDLE_MS)
        }
    }

    async fn run(self, tx: tokio::sync::mpsc::UnboundedSender<HostPushSignal>) {
        const BACKOFF_SECS: &[u64] = &[1, 2, 5, 15];
        let mut backoff_idx = 0usize;
        let mut ever_connected = false;

        while !tx.is_closed() {
            // Respect paused or open offline circuit breaker instead of hammering unreachable hosts.
            let (paused, wait_offline) = {
                let cb = self.circuit.lock().unwrap_or_else(|p| p.into_inner());
                let paused = cb.is_retry_paused();
                let wait = if !paused && cb.status() == HostStatus::Offline {
                    let now = id::now_ms();
                    cb.active_backoff_until(now).map(|until| {
                        Duration::from_millis(until.saturating_sub(now).clamp(500, 15_000))
                    })
                } else {
                    None
                };
                (paused, wait)
            };
            if paused {
                return;
            }
            if let Some(dur) = wait_offline {
                tokio::select! {
                    _ = tokio::time::sleep(dur) => continue,
                    _ = tx.closed() => return,
                }
            }

            let session_start = Instant::now();
            let connected = self.run_once(&tx, ever_connected).await;
            if tx.is_closed() {
                return;
            }
            if connected {
                ever_connected = true;
                if session_start.elapsed() >= Duration::from_secs(10) {
                    backoff_idx = 0;
                }
            }
            let delay = Duration::from_secs(BACKOFF_SECS.get(backoff_idx).copied().unwrap_or(15));
            if backoff_idx + 1 < BACKOFF_SECS.len() {
                backoff_idx += 1;
            }
            tokio::select! {
                _ = tokio::time::sleep(delay) => {}
                _ = tx.closed() => return,
            }
        }
    }

    async fn run_once(
        &self,
        tx: &tokio::sync::mpsc::UnboundedSender<HostPushSignal>,
        was_connected: bool,
    ) -> bool {
        let watch_script = format!(
            "{bootstrap}SESS=$({tmux} list-sessions -F '#{{session_name}}' 2>/dev/null | head -n 1)\n\
             [ -n \"$SESS\" ] || exit 75\n\
             exec {tmux} -C attach-session -t \"=$SESS\"\n",
            bootstrap = REMOTE_PATH_BOOTSTRAP,
            tmux = self.tmux_cmd,
        );
        let mut args = self.ssh.build_ssh_base_args();
        args.push("-T".to_string());
        args.push(self.ssh.target().to_string());
        args.push("--".to_string());
        args.push(format!(
            "/bin/sh -c {}",
            starfane_tmux::ssh_universal_quote(&watch_script)
        ));

        let mut cmd = tokio::process::Command::new(self.ssh.ssh_bin());
        cmd.args(&args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);

        let Ok(mut child) = cmd.spawn() else {
            return false;
        };
        let (Some(mut stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            let _ = child.kill().await;
            return false;
        };
        let mut reader = BufReader::with_capacity(16 * 1024, stdout);

        let mut handshake_done = false;
        let mut sent_pause_fallback = false;
        let mut flow_cmd_in_flight = false;
        let mut digest_in_flight = false;
        let mut digest_collecting = false;
        let mut digest_rows: Vec<PaneDigest> = Vec::new();
        let mut prev_digests: HashMap<PaneId, PaneDigest> = HashMap::new();

        let mut pending_dirty: HashSet<PaneId> = HashSet::new();
        let mut paused_panes: HashSet<PaneId> = HashSet::new();
        let mut pending_full_sync = false;
        let mut debounce_deadline: Option<tokio::time::Instant> = None;
        let mut next_digest_at = tokio::time::Instant::now() + self.digest_interval();

        let digest_cmd = "list-panes -a -F '#{pane_id}|#{history_size}|#{cursor_x}|#{cursor_y}|#{pane_in_mode}|#{pane_dead}|#{pane_current_command}'\n";

        let sse_wake_notify = self.sse_activity.as_ref().map(|(_, n)| n);

        loop {
            if self.sse_active() {
                if let Some(dl) = debounce_deadline {
                    let cap =
                        tokio::time::Instant::now() + Duration::from_millis(WATCH_DEBOUNCE_MS);
                    if dl > cap {
                        debounce_deadline = Some(cap);
                    }
                }
            }
            let debounce_fut = async {
                match debounce_deadline {
                    Some(dl) => tokio::time::sleep_until(dl).await,
                    None => std::future::pending::<()>().await,
                }
            };
            let wake_fut = async {
                match sse_wake_notify {
                    Some(n) if debounce_deadline.is_some() && !self.sse_active() => {
                        n.notified().await
                    }
                    _ => std::future::pending::<()>().await,
                }
            };
            tokio::select! {
                _ = tx.closed() => {
                    shutdown_control_watch_child(child, Some(stdin)).await;
                    return handshake_done;
                }
                _ = wake_fut => {
                    if let Some(dl) = debounce_deadline {
                        let cap = tokio::time::Instant::now()
                            + Duration::from_millis(WATCH_DEBOUNCE_MS);
                        if dl > cap {
                            debounce_deadline = Some(cap);
                        }
                    }
                }
                _ = debounce_fut => {
                    debounce_deadline = None;
                    if pending_full_sync {
                        pending_full_sync = false;
                        pending_dirty.clear();
                        if tx.send(HostPushSignal::FullSync).is_err() {
                            shutdown_control_watch_child(child, Some(stdin)).await;
                            return handshake_done;
                        }
                    } else if !pending_dirty.is_empty() {
                        let dirty: Vec<PaneId> = pending_dirty.drain().collect();
                        if tx.send(HostPushSignal::DirtyPanes(dirty)).is_err() {
                            shutdown_control_watch_child(child, Some(stdin)).await;
                            return handshake_done;
                        }
                    }
                    if !paused_panes.is_empty() {
                        for pane in paused_panes.drain() {
                            let resume = format!("refresh-client -A {}:continue\n", pane.as_str());
                            let _ = stdin.write_all(resume.as_bytes()).await;
                        }
                        let _ = stdin.flush().await;
                    }
                }
                _ = tokio::time::sleep_until(next_digest_at), if handshake_done => {
                    next_digest_at = tokio::time::Instant::now() + self.digest_interval();
                    if !digest_in_flight && !flow_cmd_in_flight {
                        if stdin.write_all(digest_cmd.as_bytes()).await.is_err()
                            || stdin.flush().await.is_err()
                        {
                            break;
                        }
                        digest_in_flight = true;
                        digest_rows.clear();
                    }
                }
                line_res = read_control_line_prefix(&mut reader, WATCH_MAX_LINE_KEEP_BYTES) => {
                    let Ok(Some(line)) = line_res else {
                        break;
                    };
                    if let Some(ev) = parse_tmux_control_line(&line) {
                        match ev {
                            TmuxControlEvent::Begin { .. } => {
                                if digest_in_flight {
                                    digest_collecting = true;
                                    digest_rows.clear();
                                }
                            }
                            TmuxControlEvent::End { .. } => {
                                if !handshake_done {
                                    handshake_done = true;
                                    if was_connected {
                                        let _ = tx.send(HostPushSignal::Reconnect);
                                    }
                                    // Enable tmux >= 3.2 flow-control backpressure + ignore-size.
                                    if stdin
                                        .write_all(b"refresh-client -f pause-after=2,ignore-size\n")
                                        .await
                                        .is_ok()
                                    {
                                        let _ = stdin.flush().await;
                                        flow_cmd_in_flight = true;
                                    }
                                } else if flow_cmd_in_flight {
                                    flow_cmd_in_flight = false;
                                } else if digest_in_flight {
                                    digest_in_flight = false;
                                    digest_collecting = false;
                                    let diff = diff_pane_digests(&prev_digests, &digest_rows);
                                    prev_digests = digest_rows
                                        .drain(..)
                                        .map(|d| (d.pane_id.clone(), d))
                                        .collect();
                                    if diff.topology_changed {
                                        pending_full_sync = true;
                                        debounce_deadline.get_or_insert_with(|| {
                                            tokio::time::Instant::now()
                                                + Duration::from_millis(self.debounce_ms())
                                        });
                                    } else {
                                        let mut any = false;
                                        for pane in diff.dirty_panes {
                                            if self.pane_is_interesting(&pane) {
                                                pending_dirty.insert(pane);
                                                any = true;
                                            }
                                        }
                                        if any {
                                            debounce_deadline.get_or_insert_with(|| {
                                                tokio::time::Instant::now()
                                                    + Duration::from_millis(self.debounce_ms())
                                            });
                                        }
                                    }
                                }
                            }
                            TmuxControlEvent::Error { .. } => {
                                if flow_cmd_in_flight {
                                    flow_cmd_in_flight = false;
                                    if !sent_pause_fallback {
                                        sent_pause_fallback = true;
                                        if stdin
                                            .write_all(b"refresh-client -f pause-after=2\n")
                                            .await
                                            .is_ok()
                                        {
                                            let _ = stdin.flush().await;
                                            flow_cmd_in_flight = true;
                                        }
                                    }
                                } else if digest_in_flight {
                                    digest_in_flight = false;
                                    digest_collecting = false;
                                    digest_rows.clear();
                                }
                            }
                            TmuxControlEvent::Output(pane)
                            | TmuxControlEvent::ExtendedOutput(pane) => {
                                if self.pane_is_interesting(&pane) {
                                    pending_dirty.insert(pane);
                                    debounce_deadline.get_or_insert_with(|| {
                                        tokio::time::Instant::now()
                                            + Duration::from_millis(self.debounce_ms())
                                    });
                                }
                            }
                            TmuxControlEvent::Pause(pane) => {
                                paused_panes.insert(pane.clone());
                                if self.pane_is_interesting(&pane) {
                                    pending_dirty.insert(pane);
                                }
                                debounce_deadline.get_or_insert_with(|| {
                                    tokio::time::Instant::now()
                                        + Duration::from_millis(self.debounce_ms())
                                });
                            }
                            TmuxControlEvent::Continue(_) => {}
                            TmuxControlEvent::TopologyChanged { pane } => {
                                if let Some(p) = pane {
                                    if self.pane_is_interesting(&p) {
                                        pending_dirty.insert(p);
                                        debounce_deadline.get_or_insert_with(|| {
                                            tokio::time::Instant::now()
                                                + Duration::from_millis(self.debounce_ms())
                                        });
                                    }
                                } else {
                                    pending_full_sync = true;
                                    debounce_deadline.get_or_insert_with(|| {
                                        tokio::time::Instant::now()
                                            + Duration::from_millis(self.debounce_ms())
                                    });
                                }
                            }
                            TmuxControlEvent::Exit(_) => break,
                        }
                    } else if digest_collecting {
                        if let Some(d) = parse_pane_digest_line(&line) {
                            digest_rows.push(d);
                        }
                    }
                }
            }
        }

        shutdown_control_watch_child(child, Some(stdin)).await;
        if handshake_done {
            log::debug!(
                "ssh {} tmux -C control stream ended; will reconnect",
                self.host_id
            );
        }
        handshake_done
    }
}

/// Legacy v1 compound discovery parser kept for backward compatibility with existing callers/tests.
pub fn parse_ssh_compound_output(
    host_id: &HostId,
    display_name: &str,
    stdout: &str,
    include_shell_panes: bool,
    now_ms: u64,
) -> Result<Vec<SessionRecord>, String> {
    let (panes_raw, ps_raw) = stdout
        .split_once(SSH_SPLIT_MARKER)
        .ok_or_else(|| "missing SSH discovery split marker".to_string())?;
    let panes = parse_panes(panes_raw).map_err(|e| e.to_string())?;
    let discovered = classify_panes_with_git_lookup(
        &panes,
        ps_raw,
        DiscoverOptions {
            include_shell_panes,
        },
        false,
    );
    let mut sessions = Vec::with_capacity(discovered.len());
    for dp in discovered {
        let qualified_pane = qualify_host_pane(host_id, &dp.pane_id);
        let legacy_sid = SessionId::new(format!("tmux-{}", dp.pane_id.as_str()));
        let qualified_sid = qualify_host_session(host_id, &legacy_sid);
        sessions.push(SessionRecord {
            session_id: qualified_sid,
            agent: dp.agent,
            custom_agent: dp.custom_agent.clone(),
            pane: Some(qualified_pane),
            pane_resolution: PaneResolution::Env,
            cwd: Some(dp.cwd),
            git_root: None,
            model: dp.model,
            effort: dp.effort,
            state: if dp.pane_dead {
                SessionState::Ended
            } else {
                SessionState::Idle
            },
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
            tmux_target: Some(dp.tmux_target),
            tmux_label: Some(dp.tmux_label),
            discovered_only: true,
            transcript_path: None,
            metrics: None,
            host_id: Some(host_id.clone()),
            host_display_name: Some(display_name.to_string()),
            mux_kind: Some("tmux".to_string()),
            resume_id: None,
            suspended_at_ms: None,
            recovery: None,
            service_tier: None,
            agy_orchestrator: None,
            rollover_from: None,
            rollover_to: None,
        });
    }
    Ok(sessions)
}

#[derive(Debug)]
pub(crate) struct ParsedPreflight {
    pub(crate) remote_home: String,
    pub(crate) lex_cwd: String,
    pub(crate) canon_cwd: String,
    pub(crate) git_root: Option<String>,
    pub(crate) resolved_bin: String,
    pub(crate) dsh_launcher: Option<String>,
    pub(crate) dsh_bridge_ready: bool,
    pub(crate) existing_windows: Vec<String>,
    pub(crate) team_toml: Option<String>,
    pub(crate) agent_cfg: Option<String>,
}

pub(crate) const DSH_BRIDGE_SCRIPT: &str = include_str!("dsh_bridge.mjs");

pub(crate) fn dsh_bridge_rel_path() -> String {
    format!(
        ".cache/starfane/dsh-bridge-{:016x}.mjs",
        fnv1a_64(DSH_BRIDGE_SCRIPT.as_bytes())
    )
}

pub(crate) fn build_remote_dsh_probe_script(dsh_bin_cfg: &str, rel: &str) -> String {
    let dsh_bin_q = shell_single_quote(if dsh_bin_cfg.trim().is_empty() {
        "dsh"
    } else {
        dsh_bin_cfg.trim()
    });
    format!(
        r#"{bootstrap}_DSH_BIN=$(command -v {dsh_bin_q} 2>/dev/null || true)
if [ -z "$_DSH_BIN" ] && [ -x "/Applications/DeepSeek Harness.app/Contents/Resources/runtime/cli/bin/dsh" ]; then
  _DSH_BIN="/Applications/DeepSeek Harness.app/Contents/Resources/runtime/cli/bin/dsh"
fi
_NODE_BIN=$(command -v node 2>/dev/null || true)
if [ -z "$_NODE_BIN" ] && [ -n "$_DSH_BIN" ]; then
  _DSH_DIR=$(dirname "$_DSH_BIN")
  for _cand in \
    "$_DSH_DIR/../../primary-runtime/dependencies/node/bin/node" \
    "/Applications/DeepSeek Harness.app/Contents/Resources/runtime/primary-runtime/dependencies/node/bin/node"; do
    if [ -x "$_cand" ]; then
      _NODE_BIN="$_cand"
      break
    fi
  done
fi
printf 'DSH_BIN=%s\nNODE_BIN=%s\nHOME=%s\nREADY=%s\n' "$_DSH_BIN" "$_NODE_BIN" "$HOME" "$([ -f "$HOME/{rel}" ] && echo 1 || echo 0)"
"#,
        bootstrap = REMOTE_PATH_BOOTSTRAP,
        dsh_bin_q = dsh_bin_q,
        rel = rel,
    )
}

pub(crate) fn parse_remote_dsh_probe_output(stdout: &str) -> (String, String, String, bool) {
    let mut dsh_bin = String::new();
    let mut node_bin = String::new();
    let mut rhome = String::new();
    let mut ready = false;
    for line in stdout.lines() {
        if let Some(v) = line.strip_prefix("DSH_BIN=") {
            dsh_bin = v.trim().to_string();
        } else if let Some(v) = line.strip_prefix("NODE_BIN=") {
            node_bin = v.trim().to_string();
        } else if let Some(v) = line.strip_prefix("HOME=") {
            rhome = v.trim().to_string();
        } else if line.trim() == "READY=1" {
            ready = true;
        }
    }
    (dsh_bin, node_bin, rhome, ready)
}

pub(crate) fn build_remote_respawn_pane_script(
    tmux_cmd: &str,
    local_pane: &PaneId,
    cwd: Option<&str>,
    argv: &[String],
) -> String {
    let pane_q = shell_single_quote(local_pane.as_str());
    let cwd_q = shell_single_quote(cwd.unwrap_or(""));
    let argv_q = argv
        .iter()
        .map(|a| shell_single_quote(a))
        .collect::<Vec<_>>()
        .join(" ");
    format!(
        r##"{bootstrap}{env_sync}REMOTE_NOW_S=$(date +%s)
_ms=$((REMOTE_NOW_S * 1000))
SF_TAB=$(printf '\t')
RAW_CWD={cwd_q}
case "$RAW_CWD" in
  "~") DIR="$HOME" ;;
  "~/"*) DIR="$HOME/${{RAW_CWD#~/}}" ;;
  *) DIR="$RAW_CWD" ;;
esac
[ -n "$DIR" ] && [ -d "$DIR" ] || DIR="$HOME"
_psess=$({tmux} display-message -p -t {pane_q} '#{{session_name}}' 2>/dev/null || true)
sf_sync_tmux_agent_env "$_psess" {tmux}
{tmux} respawn-pane -k -t {pane_q} -c "$DIR" -e STARFANE_SPAWNED_AT_MS="$_ms" -- {argv_q} || exit $?
_meta=$({tmux} display-message -p -t {pane_q} "#{{session_name}}:#{{window_index}}.#{{pane_index}}${{SF_TAB}}#{{session_name}}-#{{window_name}}" 2>/dev/null || true)
printf 'SPAWN_MS=%s\n' "$_ms"
printf 'PANE_META=%s\n' "$_meta"
"##,
        bootstrap = REMOTE_PATH_BOOTSTRAP,
        env_sync = REMOTE_TMUX_AGENT_ENV_SYNC_FN,
        cwd_q = cwd_q,
        tmux = tmux_cmd,
        pane_q = pane_q,
        argv_q = argv_q,
    )
}

pub(crate) fn build_remote_spawn_resumed_window_script(
    tmux_cmd: &str,
    tmux_session: &str,
    window_name: &str,
    cwd: Option<&str>,
    argv: &[String],
) -> String {
    let sess = tmux_session.trim();
    let sess = if sess.is_empty() {
        starfane_tmux::DEFAULT_DETACHED_SESSION
    } else {
        sess
    };
    let win = window_name.trim();
    let win = if win.is_empty() || win.chars().any(char::is_control) {
        "resumed"
    } else {
        win
    };
    let sess_q = shell_single_quote(sess);
    let win_q = shell_single_quote(win);
    let cwd_q = shell_single_quote(cwd.unwrap_or(""));
    let argv_q = argv
        .iter()
        .map(|a| shell_single_quote(a))
        .collect::<Vec<_>>()
        .join(" ");
    format!(
        r##"{bootstrap}{env_sync}REMOTE_NOW_S=$(date +%s)
_ms=$((REMOTE_NOW_S * 1000))
SF_TAB=$(printf '\t')
FMT="#{{pane_id}}${{SF_TAB}}#{{session_name}}:#{{window_index}}.#{{pane_index}}${{SF_TAB}}#{{session_name}}-#{{window_name}}"
SESS={sess_q}
BASE_WIN={win_q}
RAW_CWD={cwd_q}
case "$RAW_CWD" in
  "~") DIR="$HOME" ;;
  "~/"*) DIR="$HOME/${{RAW_CWD#~/}}" ;;
  *) DIR="$RAW_CWD" ;;
esac
[ -n "$DIR" ] && [ -d "$DIR" ] || DIR="$HOME"
WIN="$BASE_WIN"
sf_sync_tmux_agent_env "$SESS" {tmux}
if {tmux} has-session -t "=$SESS" 2>/dev/null; then
  _existing=$({tmux} list-windows -t "=$SESS" -F '#{{window_name}}' 2>/dev/null || true)
  _n=2
  while printf '%s\n' "$_existing" | grep -Fxq -- "$WIN"; do
    WIN="${{BASE_WIN}}-${{_n}}"
    _n=$((_n + 1))
    [ "$_n" -gt 50 ] && break
  done
  OUT=$({tmux} new-window -d -P -F "$FMT" -n "$WIN" -c "$DIR" -e "STARFANE_SPAWNED_AT_MS=$_ms" -t "=$SESS:" -- {argv_q} 2>&1) || {{ printf '%s\n' "$OUT" >&2; exit 11; }}
else
  OUT=$({tmux} new-session -d -x 140 -y 40 -P -F "$FMT" -s "$SESS" -n "$WIN" -c "$DIR" -e "STARFANE_SPAWNED_AT_MS=$_ms" -- {argv_q} 2>&1)
  _rc=$?
  if [ "$_rc" -ne 0 ]; then
    case "$OUT" in
      *"duplicate session"*)
        OUT=$({tmux} new-window -d -P -F "$FMT" -n "$WIN" -c "$DIR" -e "STARFANE_SPAWNED_AT_MS=$_ms" -t "=$SESS:" -- {argv_q} 2>&1) || {{ printf '%s\n' "$OUT" >&2; exit 11; }}
        ;;
      *)
        printf '%s\n' "$OUT" >&2
        exit 12
        ;;
    esac
  fi
fi
PANE_ID=$(printf '%s' "$OUT" | cut -d "$SF_TAB" -f 1)
if _rmeta=$({tmux} display-message -p -t "$PANE_ID" "#{{session_attached}}:#{{window_panes}}:#{{pane_width}}" 2>/dev/null); then
  case "$_rmeta" in
    0:1:*)
      _pw="${{_rmeta##*:}}"
      [ "${{_pw:-0}}" -gt 0 ] && [ "$_pw" -le 80 ] && {tmux} resize-window -t "$PANE_ID" -x 140 -y 40 2>/dev/null || true
      ;;
  esac
fi
{tmux} set-option -p -t "$PANE_ID" remain-on-exit failed 2>/dev/null || true
printf 'SPAWN_MS=%s\n' "$_ms"
printf 'SPAWN_OUT=%s\n' "$OUT"
"##,
        bootstrap = REMOTE_PATH_BOOTSTRAP,
        env_sync = REMOTE_TMUX_AGENT_ENV_SYNC_FN,
        sess_q = sess_q,
        win_q = win_q,
        cwd_q = cwd_q,
        tmux = tmux_cmd,
        argv_q = argv_q,
    )
}

pub(crate) fn parse_remote_spawn_out(
    stdout: &str,
    fallback_ms: u64,
) -> Result<(u64, PaneId, String, String), ApiError> {
    let mut remote_spawn_ms = fallback_ms;
    let mut spawn_line = None;
    for line in stdout.lines() {
        if let Some(v) = line.strip_prefix("SPAWN_MS=") {
            if let Ok(ms) = v.trim().parse::<u64>() {
                if ms > 0 {
                    remote_spawn_ms = ms;
                }
            }
        } else if let Some(v) = line.strip_prefix("SPAWN_OUT=") {
            spawn_line = Some(v.trim_end_matches(['\r', '\n']).to_string());
        }
    }
    let raw_out = spawn_line.ok_or_else(|| ApiError::internal("spawn missing SPAWN_OUT line"))?;
    let cols = starfane_tmux::split_tmux_fields(&raw_out);
    if cols.len() < 3 {
        return Err(ApiError::internal(format!(
            "unexpected spawn output: {raw_out:?}"
        )));
    }
    let local_pane = PaneId::new(cols[0].trim());
    validate_tmux_pane_id(&local_pane)?;
    Ok((
        remote_spawn_ms,
        local_pane,
        cols[1].trim().to_string(),
        cols[2].trim().to_string(),
    ))
}

pub(crate) fn rewrite_dsh_argv_for_node_bridge(
    argv: Vec<String>,
    node_bin: &str,
    bridge_abs_path: &str,
) -> Vec<String> {
    if argv.len() >= 2 && argv[1] == "dsh-session" {
        let base = Path::new(&argv[0])
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(&argv[0]);
        if base.eq_ignore_ascii_case("starfane") {
            let mut out = Vec::with_capacity(argv.len());
            out.push(node_bin.to_string());
            out.push(bridge_abs_path.to_string());
            out.extend(argv.into_iter().skip(2));
            return out;
        }
    }
    argv
}

pub(crate) fn rewrite_dsh_waiter_for_node_bridge(
    waiter_script: &str,
    node_bin: &str,
    bridge_abs_path: &str,
) -> String {
    let needle = " 'dsh-session'";
    let Some(pos) = waiter_script.find(needle) else {
        return waiter_script.to_string();
    };
    let prefix = &waiter_script[..pos];
    let Some(exec_idx) = prefix.rfind("exec ") else {
        return waiter_script.to_string();
    };
    let rest = &waiter_script[pos + needle.len()..];
    format!(
        "{}exec {} {}{}",
        &waiter_script[..exec_idx],
        shell_single_quote(node_bin),
        shell_single_quote(bridge_abs_path),
        rest
    )
}

pub(crate) fn parse_spawn_preflight_output(
    host_id: &HostId,
    stdout: &str,
) -> Result<ParsedPreflight, ApiError> {
    let clean = stdout.replace("\r\n", "\n");
    for line in clean.lines() {
        if let Some(p) = line.strip_prefix("ERR:BAD_CWD:") {
            return Err(ApiError::bad_request(format!(
                "working directory does not exist on {host_id}: {p}"
            )));
        }
        if let Some(p) = line.strip_prefix("ERR:NOT_A_DIR:") {
            return Err(ApiError::bad_request(format!(
                "working directory path is not a directory on {host_id}: {p}"
            )));
        }
        if let Some(p) = line.strip_prefix("ERR:MKDIR_FAIL:") {
            return Err(ApiError::bad_request(format!(
                "failed to create working directory on {host_id}: {p}"
            )));
        }
        if let Some(b) = line.strip_prefix("ERR:MISSING_BIN:") {
            return Err(ApiError::new(
                ErrorCode::Unavailable,
                format!("agent binary {b:?} not found on remote host {host_id}"),
            ));
        }
    }
    let (_, after_meta) = split_marker_line_first(&clean, PF_META).ok_or_else(|| {
        ApiError::new(
            ErrorCode::Unavailable,
            format!("ssh {host_id} spawn preflight missing metadata"),
        )
    })?;
    let (meta_sec, after_win) = split_marker_line_first(after_meta, PF_WINDOWS)
        .ok_or_else(|| ApiError::internal("spawn preflight missing windows section"))?;
    let (win_sec, after_team) = split_marker_line_first(after_win, PF_TEAM_TOML)
        .ok_or_else(|| ApiError::internal("spawn preflight missing team.toml section"))?;
    let (team_sec, cfg_sec) = split_marker_line_first(after_team, PF_AGENT_CFG)
        .ok_or_else(|| ApiError::internal("spawn preflight missing agent config section"))?;

    let mut remote_home = String::new();
    let mut lex_cwd = String::new();
    let mut canon_cwd = String::new();
    let mut git_root = None;
    let mut resolved_bin = String::new();
    let mut dsh_launcher: Option<String> = None;
    let mut dsh_bridge_ready = false;
    for line in meta_sec.lines() {
        if let Some(v) = line.strip_prefix("REMOTE_HOME=") {
            remote_home = v.trim().to_string();
        } else if let Some(v) = line.strip_prefix("LEX_CWD=") {
            lex_cwd = v.trim().to_string();
        } else if let Some(v) = line.strip_prefix("CANON_CWD=") {
            canon_cwd = v.trim().to_string();
        } else if let Some(v) = line.strip_prefix("GIT_ROOT=") {
            let t = v.trim();
            if !t.is_empty() {
                git_root = Some(t.to_string());
            }
        } else if let Some(v) = line.strip_prefix("RESOLVED_BIN=") {
            resolved_bin = v.trim().to_string();
        } else if let Some(v) = line.strip_prefix("DSH_LAUNCHER=") {
            let t = v.trim();
            if !t.is_empty() {
                dsh_launcher = Some(t.to_string());
            }
        } else if line.trim() == "DSH_BRIDGE_READY=1" {
            dsh_bridge_ready = true;
        }
    }
    if lex_cwd.is_empty() || canon_cwd.is_empty() || resolved_bin.is_empty() {
        return Err(ApiError::new(
            ErrorCode::Unavailable,
            format!("incomplete spawn preflight from remote host {host_id}"),
        ));
    }
    let existing_windows = win_sec
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect();
    let team_toml = (!team_sec.trim().is_empty()).then(|| team_sec.to_string());
    let agent_cfg = (!cfg_sec.trim().is_empty()).then(|| cfg_sec.to_string());
    Ok(ParsedPreflight {
        remote_home,
        lex_cwd,
        canon_cwd,
        git_root,
        resolved_bin,
        dsh_launcher,
        dsh_bridge_ready,
        existing_windows,
        team_toml,
        agent_cfg,
    })
}

pub(crate) fn resolve_remote_project_arg(
    project_root: Option<&str>,
    known_host_projects: &[String],
) -> Result<String, ApiError> {
    let Some(trimmed) = project_root.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(String::new());
    };
    if trimmed.contains(['\0', '\n', '\r']) {
        return Err(ApiError::bad_request(
            "project_root cannot contain control characters",
        ));
    }
    if trimmed.starts_with('/') || trimmed.starts_with('~') {
        return Ok(trimmed.to_string());
    }
    // Short project name: match against known remote host projects (exact basename or unique match).
    let lower = trimmed.to_ascii_lowercase();
    let exact: Vec<&String> = known_host_projects
        .iter()
        .filter(|p| {
            Path::new(p)
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.eq_ignore_ascii_case(trimmed))
        })
        .collect();
    if exact.len() == 1 {
        return Ok(exact[0].clone());
    }
    let sub: Vec<&String> = known_host_projects
        .iter()
        .filter(|p| p.to_ascii_lowercase().contains(&lower))
        .collect();
    if sub.len() == 1 {
        return Ok(sub[0].clone());
    }
    Err(ApiError::bad_request(format!(
        "unknown remote project_root {trimmed:?} (pass an absolute path or ~/...)"
    )))
}

pub(crate) fn build_remote_bare_interactive_cmd(
    agent: AgentKind,
    bin: &str,
    cwd: &str,
    model: Option<&str>,
    effort: Option<Effort>,
    name: Option<&str>,
    extra: &[String],
) -> Vec<String> {
    let mut effective_extra = extra.to_vec();
    starfane_adapters::ensure_bypass_permission_arg(agent, &mut effective_extra);
    let mut argv = vec![bin.to_string()];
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
            argv = vec![
                "starfane".into(),
                "dsh-session".into(),
                "--bin".into(),
                bin.into(),
                "--cwd".into(),
                cwd.into(),
            ];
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

pub(crate) fn has_codex_mcp_env_vars_arg(extra: &[String]) -> bool {
    let mut it = extra.iter();
    while let Some(arg) = it.next() {
        let a = arg.trim();
        if a == "-c" || a == "--config" {
            if it
                .next()
                .is_some_and(|v| v.trim_start().starts_with("mcp_servers.starfane.env_vars"))
            {
                return true;
            }
        } else if let Some(rest) = a.strip_prefix("--config=") {
            if rest
                .trim_start()
                .starts_with("mcp_servers.starfane.env_vars")
            {
                return true;
            }
        }
    }
    false
}

pub(crate) fn parse_capture_pane_output(
    host_id: &HostId,
    local_pane: &PaneId,
    req: &CaptureRequest,
    stdout: &str,
) -> Result<PanePreview, ApiError> {
    let clean = stdout.replace("\r\n", "\n");
    let first_line = clean.lines().next().unwrap_or("");
    if let Some(err) = first_line.strip_prefix("ERR:TMUX:") {
        let lower = err.to_ascii_lowercase();
        if lower.contains("not found")
            || lower.contains("can't find pane")
            || lower.contains("no such pane")
        {
            return Err(ApiError::not_found(err.trim()));
        }
        return Err(ApiError::new(
            ErrorCode::Unavailable,
            format!("ssh capture {host_id}:{local_pane}: {}", err.trim()),
        ));
    }
    let meta_raw = first_line
        .strip_prefix("META:")
        .ok_or_else(|| ApiError::internal("ssh capture missing META header"))?;
    let parts = starfane_tmux::split_tmux_fields(meta_raw);
    if parts.len() != 4 && parts.len() < 7 {
        return Err(ApiError::internal(format!(
            "unexpected ssh capture meta: {meta_raw:?}"
        )));
    }
    let history_size = parts[0].trim().parse::<usize>().unwrap_or(0);
    let pane_height = parts[1].trim().parse::<usize>().unwrap_or(0);
    let in_mode = parts[2].trim() == "1";
    let dead = parts[3].trim() == "1";
    let pane_width = parts
        .get(4)
        .and_then(|s| s.trim().parse::<u16>().ok())
        .filter(|&w| w > 0);
    let window_panes = parts.get(5).and_then(|s| s.trim().parse::<u32>().ok());
    let session_attached = parts.get(6).and_then(|s| s.trim().parse::<u32>().ok());
    let pane_height_opt = (pane_height > 0).then_some(pane_height.min(u16::MAX as usize) as u16);
    let can_resize = match (session_attached, window_panes) {
        (Some(att), Some(wp)) => Some(att == 0 && wp == 1),
        _ => None,
    };
    let total_lines = history_size.saturating_add(pane_height);
    let qualified = qualify_host_pane(host_id, local_pane);

    let (limit, max_bytes, trim_trailing) = if req.before_line.is_some() {
        (
            req.lines.clamp(1, MAX_FULL_CAPTURE_LINES),
            MAX_FULL_CAPTURE_BYTES,
            false,
        )
    } else if req.all {
        let lim = if req.lines == 0 {
            MAX_FULL_CAPTURE_LINES
        } else {
            req.lines.clamp(1, MAX_FULL_CAPTURE_LINES)
        };
        (lim, MAX_FULL_CAPTURE_BYTES, true)
    } else {
        let lim = req.lines.clamp(1, MAX_FULL_CAPTURE_LINES);
        let bytes = if lim > MAX_CAPTURE_LINES {
            MAX_FULL_CAPTURE_BYTES
        } else {
            MAX_CAPTURE_BYTES
        };
        (lim, bytes, true)
    };

    if clean.lines().any(|l| l.trim() == "EMPTY:1") {
        return Ok(PanePreview {
            pane_id: qualified,
            lines: limit,
            text: String::new(),
            in_mode,
            dead,
            total_lines,
            start_line: 0,
            has_more: false,
            next_before_line: None,
            truncated: false,
            pane_width,
            pane_height: pane_height_opt,
            can_resize,
        });
    }

    let (hdr_part, body_part) = split_marker_line_first(&clean, "__SF_CAP_BODY__")
        .ok_or_else(|| ApiError::internal("ssh capture missing body marker"))?;
    let start_idx = hdr_part
        .lines()
        .find_map(|l| l.strip_prefix("START_IDX:"))
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(0);
    let end_cap = req
        .before_line
        .map(|b| b.min(total_lines))
        .unwrap_or(total_lines);
    let (text, dropped_top, byte_truncated) =
        cap_page_bytes(body_part, limit, max_bytes, trim_trailing);
    let eff_start = start_idx.saturating_add(dropped_top).min(end_cap);
    let has_more = eff_start > 0;
    let truncated = byte_truncated || (req.all && has_more);
    Ok(PanePreview {
        pane_id: qualified,
        lines: limit,
        text,
        in_mode,
        dead,
        total_lines,
        start_line: eff_start,
        has_more,
        next_before_line: has_more.then_some(eff_start),
        truncated,
        pane_width,
        pane_height: pane_height_opt,
        can_resize,
    })
}

fn extract_marked_block<'a>(src: &'a str, start_marker: &str, end_marker: &str) -> Option<&'a str> {
    let (_, rest) = split_marker_line_first(src, start_marker)?;
    let (body, _) = split_marker_line_last(rest, end_marker)?;
    Some(body)
}

fn infer_agent_from_cmd(cmd: &str) -> Option<AgentKind> {
    let base = cmd
        .trim()
        .rsplit('/')
        .next()
        .unwrap_or(cmd.trim())
        .to_ascii_lowercase();
    match base.as_str() {
        "claude" => Some(AgentKind::Claude),
        "codex" => Some(AgentKind::Codex),
        "agy" => Some(AgentKind::Agy),
        other => {
            let parts: Vec<&str> = other.split('.').collect();
            if parts.len() == 3
                && parts
                    .iter()
                    .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
            {
                Some(AgentKind::Claude)
            } else {
                None
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum ParsedDispatchRtt1 {
    Missing(String),
    GateFailed(GateCheck, String),
    ModalBlock {
        pre_screen: String,
    },
    InjectErr(String),
    Ok {
        exited_copy_mode: bool,
        pane_cmd: String,
        post_meta: String,
        pre_screen: String,
        post_screen: String,
    },
}

fn parse_dispatch_rtt1_output(stdout: &str) -> Result<ParsedDispatchRtt1, String> {
    let clean = stdout.replace("\r\n", "\n");
    let first = clean.lines().next().unwrap_or("");
    if let Some(m) = first.strip_prefix("STATUS:MISSING:") {
        return Ok(ParsedDispatchRtt1::Missing(m.trim().to_string()));
    }
    if let Some(reason) = first.strip_prefix("STATUS:GATE_FAILED:") {
        return Ok(match reason.trim() {
            "dead" => ParsedDispatchRtt1::GateFailed(GateCheck::PaneAlive, "pane is dead".into()),
            "synchronized" => ParsedDispatchRtt1::GateFailed(
                GateCheck::NotSynchronized,
                "window has synchronize-panes enabled".into(),
            ),
            _ => {
                ParsedDispatchRtt1::GateFailed(GateCheck::NotInMode, "pane is in copy-mode".into())
            }
        });
    }
    if first.trim() == "STATUS:MODAL_BLOCK" {
        let pre_screen = extract_marked_block(&clean, "__SF_PRE__", "__SF_PRE_END__")
            .unwrap_or("")
            .to_string();
        return Ok(ParsedDispatchRtt1::ModalBlock { pre_screen });
    }
    if first.trim() == "STATUS:LOAD_ERR" {
        return Ok(ParsedDispatchRtt1::InjectErr(
            "tmux load-buffer failed".into(),
        ));
    }
    if first.trim() == "STATUS:PASTE_ERR" {
        return Ok(ParsedDispatchRtt1::InjectErr(
            "tmux paste-buffer failed".into(),
        ));
    }
    if first.trim() == "STATUS:ENTER_ERR" {
        return Ok(ParsedDispatchRtt1::InjectErr(
            "tmux send-keys C-m failed".into(),
        ));
    }
    if let Some(rest) = first.strip_prefix("STATUS:OK:") {
        let (exited_raw, pane_cmd) = rest.split_once(':').unwrap_or((rest, ""));
        let exited_copy_mode = exited_raw.trim() == "1";
        let post_meta = clean
            .lines()
            .nth(1)
            .and_then(|l| l.strip_prefix("POST_META:"))
            .unwrap_or("MISSING")
            .trim()
            .to_string();
        let pre_screen = extract_marked_block(&clean, "__SF_PRE__", "__SF_PRE_END__")
            .unwrap_or("")
            .to_string();
        let post_screen = extract_marked_block(&clean, "__SF_POST__", "__SF_POST_END__")
            .unwrap_or("")
            .to_string();
        return Ok(ParsedDispatchRtt1::Ok {
            exited_copy_mode,
            pane_cmd: pane_cmd.trim().to_string(),
            post_meta,
            pre_screen,
            post_screen,
        });
    }
    Err(format!("unexpected ssh dispatch output: {first:?}"))
}

fn parse_post_meta(meta: &str) -> Option<(bool, bool, u32)> {
    if meta.trim() == "MISSING" || meta.trim().is_empty() {
        return None;
    }
    let parts = starfane_tmux::split_tmux_fields(meta);
    if parts.len() != 3 {
        return None;
    }
    let dead = parts[0].trim() == "1";
    let in_mode = parts[1].trim() == "1";
    let cursor_y = parts[2].trim().parse::<u32>().unwrap_or(0);
    Some((dead, in_mode, cursor_y))
}

pub(crate) fn is_ssh_transport_tmux_error(err: &TmuxError) -> bool {
    matches!(
        err,
        TmuxError::Timeout { .. }
            | TmuxError::Io { .. }
            | TmuxError::Command {
                code: Some(255),
                ..
            }
    )
}

pub(crate) fn stderr_means_zellij_not_found(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    lower.contains("not found")
        || lower.contains("no such pane")
        || lower.contains("no active zellij sessions")
        || lower.contains("no session named")
        || lower.contains("does not exist")
}

pub(crate) fn zellij_suspend_resume_argv(waiter_script: &str) -> Vec<String> {
    let trimmed = waiter_script.trim();
    if let Some((_, tail)) = trimmed.split_once("*) exec ") {
        if let Some(cmd) = tail.strip_suffix(";; esac; done") {
            let cmd = cmd.trim();
            if !cmd.is_empty() {
                return vec![
                    "/bin/sh".to_string(),
                    "-lc".to_string(),
                    format!("exec {cmd}"),
                ];
            }
        }
    }
    vec![
        "/bin/sh".to_string(),
        "-lc".to_string(),
        trimmed.to_string(),
    ]
}

pub(crate) fn validate_tmux_pane_id(pane: &PaneId) -> Result<(), ApiError> {
    let s = pane.as_str();
    if s.len() > 1 && s.starts_with('%') && s[1..].bytes().all(|b| b.is_ascii_digit()) {
        Ok(())
    } else {
        Err(ApiError::bad_request(format!(
            "pane id must look like %12, got {s:?}"
        )))
    }
}

pub(crate) fn validate_stage_filename(raw: &str) -> Result<String, ApiError> {
    let name = raw.trim();
    if name.is_empty()
        || name.len() > 128
        || name == "."
        || name == ".."
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(ApiError::bad_request(format!(
            "invalid stage filename {raw:?}"
        )));
    }
    Ok(name.to_string())
}

pub(crate) fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

impl NodeProvider for SshMuxNodeProvider {
    fn host_id(&self) -> &HostId {
        &self.host_id
    }
    fn kind(&self) -> HostKind {
        HostKind::Ssh
    }
    fn default_display_name(&self) -> &str {
        &self.default_display_name
    }
    fn notify_ownership(&self) -> NotifyOwnership {
        self.ownership
    }

    fn run_shell_cmd<'a>(
        &'a self,
        script: &'a str,
        timeout: Duration,
        background: bool,
    ) -> BoxFuture<'a, Result<Option<starfane_tmux::ExecBytesOutput>, ApiError>> {
        Box::pin(async move {
            {
                let cb = self.circuit.lock().unwrap_or_else(|p| p.into_inner());
                cb.fast_fail_if_offline(&self.host_id, id::now_ms())?;
            }
            let _permit = self
                .io_sem
                .clone()
                .acquire_owned()
                .await
                .map_err(|_| ApiError::internal("ssh semaphore closed"))?;
            let lane = if background {
                ConduitLane::Background
            } else {
                ConduitLane::Interactive
            };
            let out = self
                .exec_conduit_idempotent(lane, script, None, timeout)
                .await
                .map_err(|e| {
                    if is_ssh_transport_tmux_error(&e) {
                        self.circuit
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .record_failure(id::now_ms(), e.to_string());
                    }
                    ApiError::new(
                        ErrorCode::Unavailable,
                        format!("ssh {} shell failed: {e}", self.host_id),
                    )
                })?;
            self.circuit
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .record_success();
            Ok(Some(out))
        })
    }

    fn sync_with_claimed<'a>(
        &'a self,
        display_name: &'a str,
        claimed_external_ids: &'a HashSet<String>,
    ) -> BoxFuture<'a, Result<NodeSnapshot, String>> {
        Box::pin(async move {
            self.run_sync_inner(display_name, claimed_external_ids, false)
                .await
        })
    }

    fn sync_dirty_panes<'a>(
        &'a self,
        display_name: &'a str,
        dirty_panes: &'a [PaneId],
        claimed_external_ids: &'a HashSet<String>,
    ) -> BoxFuture<'a, Result<NodeSnapshot, String>> {
        Box::pin(async move {
            self.run_sync_dirty_panes_inner(display_name, dirty_panes, claimed_external_ids)
                .await
        })
    }

    fn spawn_push_watcher(
        &self,
        tx: tokio::sync::mpsc::UnboundedSender<HostPushSignal>,
    ) -> Option<tokio::task::JoinHandle<()>> {
        if !self.push_watch {
            return None;
        }
        let watcher = SshTmuxControlWatcher {
            host_id: self.host_id.clone(),
            ssh: self.transport.clone(),
            tmux_cmd: self.tmux_cmd_prefix(),
            include_shell_panes: self.include_shell_panes,
            circuit: self.circuit.clone(),
            discovery: self.discovery.clone(),
            sse_activity: self.sse_activity.clone(),
        };
        Some(tokio::spawn(async move {
            watcher.run(tx).await;
        }))
    }

    fn list_tmux_sessions(&self) -> BoxFuture<'_, Result<Vec<String>, ApiError>> {
        Box::pin(async move {
            {
                let cb = self.circuit.lock().unwrap_or_else(|p| p.into_inner());
                cb.fast_fail_if_offline(&self.host_id, id::now_ms())?;
            }
            let _permit = self
                .io_sem
                .clone()
                .acquire_owned()
                .await
                .map_err(|_| ApiError::internal("ssh semaphore closed"))?;
            let script = format!(
                "{bootstrap}{tmux} list-sessions -F '#{{session_name}}' 2>/dev/null || true\n",
                bootstrap = REMOTE_PATH_BOOTSTRAP,
                tmux = self.tmux_cmd_prefix(),
            );
            let out = self
                .exec_conduit_idempotent(
                    ConduitLane::Interactive,
                    &script,
                    None,
                    self.transport.timeout(),
                )
                .await
                .map_err(|e| {
                    self.circuit
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .record_failure(id::now_ms(), e.to_string());
                    ApiError::new(ErrorCode::Unavailable, format!("ssh list_sessions: {e}"))
                })?
                .into_utf8_lossy();
            if !out.success {
                let msg = format!(
                    "ssh {} list-sessions failed (exit {:?}): {}",
                    self.host_id,
                    out.code,
                    out.stderr.trim()
                );
                if out.code == Some(255) {
                    self.circuit
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .record_failure(id::now_ms(), msg.clone());
                }
                return Err(ApiError::new(ErrorCode::Unavailable, msg));
            }
            self.circuit
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .record_success();
            let mut sessions: Vec<String> = out
                .stdout
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .map(str::to_string)
                .collect();
            sessions.sort();
            sessions.dedup();
            Ok(sessions)
        })
    }

    fn spawn_session<'a>(
        &'a self,
        display_name: &'a str,
        req: &'a RemoteSpawnReq,
    ) -> BoxFuture<'a, Result<RemoteSpawnOutcome, ApiError>> {
        Box::pin(async move {
            if req.agent.is_shell() {
                return Err(ApiError::bad_request(
                    "cannot spawn plain shell via coding-agent launcher",
                ));
            }
            let target_session = {
                let s = req.tmux_session.trim();
                if s.is_empty() {
                    starfane_tmux::DEFAULT_DETACHED_SESSION.to_string()
                } else {
                    if s.contains([':', '.']) || s.chars().any(char::is_control) {
                        return Err(ApiError::bad_request(format!(
                            "invalid tmux session name {s:?}"
                        )));
                    }
                    s.to_string()
                }
            };
            let explicit_win = match req
                .window_name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(w) => {
                    if w.chars().any(char::is_control) {
                        return Err(ApiError::bad_request("window name contains control chars"));
                    }
                    Some(w.to_string())
                }
                None => None,
            };
            let raw_cwd =
                resolve_remote_project_arg(req.project_root.as_deref(), &req.known_host_projects)?;
            if raw_cwd.chars().any(char::is_control) {
                return Err(ApiError::bad_request(
                    "working directory contains control chars",
                ));
            }
            if req.create_dir
                && Path::new(&raw_cwd)
                    .components()
                    .any(|c| matches!(c, std::path::Component::ParentDir))
            {
                return Err(ApiError::bad_request(
                    "cannot auto-create working directory containing '..' segments",
                ));
            }

            let _permit = self
                .interactive_sem
                .clone()
                .acquire_owned()
                .await
                .map_err(|_| ApiError::internal("ssh interactive semaphore closed"))?;

            // RTT 1: Read-only remote preflight probe over persistent `ConduitLane::Interactive`.
            let pf_script = self.build_spawn_preflight_script(
                req.agent,
                &raw_cwd,
                &target_session,
                req.create_dir,
            );
            let pf_out = self
                .exec_conduit_idempotent(
                    ConduitLane::Interactive,
                    &pf_script,
                    None,
                    self.transport.timeout(),
                )
                .await
                .map_err(|e| {
                    self.circuit
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .record_failure(id::now_ms(), e.to_string());
                    ApiError::new(ErrorCode::Unavailable, format!("ssh spawn preflight: {e}"))
                })?
                .into_utf8_lossy();
            if !pf_out.success {
                let msg = format!(
                    "ssh {} spawn preflight failed (exit {:?}): {}",
                    self.host_id,
                    pf_out.code,
                    pf_out.stderr.trim()
                );
                if pf_out.code == Some(255) {
                    self.circuit
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .record_failure(id::now_ms(), msg.clone());
                }
                return Err(ApiError::new(ErrorCode::Unavailable, msg));
            }
            let pf = parse_spawn_preflight_output(&self.host_id, &pf_out.stdout)?;

            // Hub Pure Rust Assembly (0 ms): trust.rs remote evaluation + TeamConfig + argv builder.
            let win_label = explicit_win
                .unwrap_or_else(|| next_sequential_window_name(&pf.existing_windows, req.agent));
            let mut extra = pf
                .team_toml
                .as_deref()
                .and_then(|t| TeamConfig::parse(t).ok())
                .and_then(|t| t.spawn_args.get(&req.agent).cloned())
                .unwrap_or_default();
            starfane_adapters::push_dsh_permission_mode_arg(
                req.agent,
                req.permission_mode.as_deref(),
                &mut extra,
            );
            starfane_adapters::push_codex_launch_options_args(
                req.agent,
                req.codex_sandbox.as_deref(),
                req.codex_approval.as_deref(),
                req.codex_web_search,
                &mut extra,
            );
            starfane_adapters::ensure_bypass_permission_arg(req.agent, &mut extra);
            starfane_adapters::ensure_ancestor_trust_args_remote(
                req.agent,
                pf.agent_cfg.as_deref(),
                &pf.lex_cwd,
                &pf.canon_cwd,
                (!pf.remote_home.is_empty()).then_some(pf.remote_home.as_str()),
                &mut extra,
            );
            if req.agent == AgentKind::Codex && !has_codex_mcp_env_vars_arg(&extra) {
                if let Some(ov) = pf
                    .agent_cfg
                    .as_deref()
                    .and_then(starfane_adapters::codex_mcp_env_vars_override_from_toml)
                {
                    extra.push("-c".into());
                    extra.push(ov);
                }
            }
            starfane_adapters::push_codex_service_tier_arg(
                req.agent,
                req.service_tier.as_deref(),
                &mut extra,
            );

            let effective_model = req
                .model
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|m| {
                    if req.agent == AgentKind::Agy {
                        starfane_adapters::resolve_agy_model_id(m, req.effort)
                    } else {
                        m.to_string()
                    }
                });
            let effective_orch = (req.agent == AgentKind::Agy
                && effective_model
                    .as_deref()
                    .is_some_and(starfane_adapters::is_fixed_effort_agy_model))
            .then(|| req.agy_orchestrator.clone())
            .flatten();
            starfane_adapters::push_agy_orchestrator_settings_arg(
                req.agent,
                effective_model.as_deref(),
                effective_orch.as_ref(),
                &mut extra,
            )
            .map_err(|e| ApiError::bad_request(format!("spawn settings: {e}")))?;
            let prompt_clean = req
                .prompt
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| sanitize_line(s, 1000));

            let mut argv = if let Some(p) = prompt_clean {
                starfane_adapters::build_l4_spawn_cmd(&starfane_adapters::SpawnRequest {
                    agent: req.agent,
                    bin: PathBuf::from(&pf.resolved_bin),
                    cwd: PathBuf::from(&pf.lex_cwd),
                    model: effective_model.clone(),
                    effort: req.effort,
                    name: Some(win_label.clone()),
                    prompt: p,
                    extra_args: extra,
                })
                .map_err(|e| ApiError::bad_request(format!("spawn command: {e}")))?
            } else {
                build_remote_bare_interactive_cmd(
                    req.agent,
                    &pf.resolved_bin,
                    &pf.lex_cwd,
                    effective_model.as_deref(),
                    req.effort,
                    Some(&win_label),
                    &extra,
                )
            };

            if req.agent == AgentKind::Dsh {
                if let Some(node_bin) = pf
                    .dsh_launcher
                    .as_deref()
                    .and_then(|s| s.strip_prefix("node:"))
                {
                    let bridge_rel = dsh_bridge_rel_path();
                    let bridge_abs =
                        format!("{}/{}", pf.remote_home.trim_end_matches('/'), bridge_rel);
                    if !pf.dsh_bridge_ready {
                        self.stage_remote_dsh_bridge(&bridge_abs).await?;
                    }
                    argv = rewrite_dsh_argv_for_node_bridge(argv, node_bin, &bridge_abs);
                }
            }

            let initial_effort = if req.agent == AgentKind::Agy
                && effective_model
                    .as_deref()
                    .is_some_and(starfane_adapters::is_fixed_effort_agy_model)
            {
                Some("fixed".to_string())
            } else {
                req.effort
                    .map(|e| e.as_str().to_string())
                    .or_else(|| {
                        (req.agent == AgentKind::Agy)
                            .then(|| {
                                effective_model
                                    .as_deref()
                                    .and_then(extract_agy_effort_from_model)
                            })
                            .flatten()
                    })
                    .or_else(|| {
                        (req.agent == AgentKind::Codex)
                            .then(|| {
                                pf.agent_cfg
                                    .as_deref()
                                    .and_then(parse_codex_default_effort_toml)
                            })
                            .flatten()
                    })
            };

            // RTT 2: Atomic remote tmux spawn (NON-idempotent `exec_bytes`, NEVER auto-retried).
            let spawn_script =
                self.build_atomic_spawn_script(&target_session, &win_label, &pf.lex_cwd, &argv);
            let sp_out = self
                .conduit_pool
                .exec_bytes(
                    ConduitLane::Interactive,
                    &spawn_script,
                    None,
                    self.transport.timeout(),
                )
                .await
                .map_err(|e| {
                    self.circuit
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .record_failure(id::now_ms(), e.to_string());
                    ApiError::new(ErrorCode::Unavailable, format!("ssh spawn: {e}"))
                })?
                .into_utf8_lossy();
            if !sp_out.success {
                let msg = format!(
                    "ssh {} spawn failed (exit {:?}): {}",
                    self.host_id,
                    sp_out.code,
                    sp_out.stderr.trim()
                );
                if sp_out.code == Some(255) {
                    self.circuit
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .record_failure(id::now_ms(), msg.clone());
                }
                return Err(ApiError::new(ErrorCode::Unavailable, msg));
            }

            let now_hub = id::now_ms();
            let mut remote_spawn_ms = now_hub;
            let mut spawn_line = None;
            for line in sp_out.stdout.lines() {
                if let Some(v) = line.strip_prefix("SPAWN_MS=") {
                    if let Ok(ms) = v.trim().parse::<u64>() {
                        if ms > 0 {
                            remote_spawn_ms = ms;
                        }
                    }
                } else if let Some(v) = line.strip_prefix("SPAWN_OUT=") {
                    spawn_line = Some(v.trim_end_matches(['\r', '\n']).to_string());
                }
            }
            let raw_out = spawn_line
                .ok_or_else(|| ApiError::internal("ssh atomic spawn missing SPAWN_OUT line"))?;
            let cols = starfane_tmux::split_tmux_fields(&raw_out);
            if cols.len() < 3 {
                return Err(ApiError::internal(format!(
                    "unexpected ssh spawn output: {raw_out:?}"
                )));
            }
            let local_pane = PaneId::new(cols[0].trim());
            validate_tmux_pane_id(&local_pane)?;
            let tmux_target = cols[1].trim().to_string();
            let tmux_label = cols[2].trim().to_string();

            self.circuit
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .record_success();

            let effective_tier = (req.agent == AgentKind::Codex)
                .then(|| {
                    req.service_tier
                        .as_deref()
                        .and_then(starfane_adapters::normalize_codex_service_tier)
                        .map(str::to_string)
                })
                .flatten();
            {
                let mut ds = self.discovery.lock().unwrap_or_else(|p| p.into_inner());
                if !pf.remote_home.is_empty() {
                    ds.remote_home = Some(pf.remote_home);
                }
                ds.recently_closed_panes.remove(&local_pane);
                ds.pane_first_seen_remote_ms
                    .insert(local_pane.clone(), remote_spawn_ms);
                ds.pane_birth_remote_ms
                    .insert(local_pane.clone(), remote_spawn_ms);
                ds.pane_agent.insert(local_pane.clone(), req.agent);
                ds.spawned_panes.insert(
                    local_pane.clone(),
                    SshSpawnedPaneMeta {
                        remote_spawned_at_ms: remote_spawn_ms,
                        hub_spawned_at_ms: now_hub,
                        agent: req.agent,
                        cwd: pf.lex_cwd.clone(),
                        git_root: pf.git_root.clone(),
                        tmux_target: tmux_target.clone(),
                        tmux_label: tmux_label.clone(),
                        model: effective_model.clone(),
                        effort: initial_effort.clone(),
                        service_tier: effective_tier.clone(),
                        agy_orchestrator: effective_orch.clone(),
                    },
                );
            }

            let qualified_pane = qualify_host_pane(&self.host_id, &local_pane);
            let qualified_sid =
                qualify_host_session(&self.host_id, &legacy_session_id(&local_pane));
            self.discovery
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .last_emitted_watermarks
                .insert(qualified_sid.clone(), TranscriptWatermark::default());
            let session = SessionRecord {
                session_id: qualified_sid.clone(),
                agent: req.agent,
                custom_agent: None,
                pane: Some(qualified_pane.clone()),
                pane_resolution: PaneResolution::Env,
                cwd: Some(pf.lex_cwd.clone()),
                git_root: pf.git_root,
                model: effective_model.clone(),
                effort: initial_effort.clone(),
                state: SessionState::Starting,
                state_since_ms: now_hub,
                last_event_id: None,
                last_event_ms: now_hub,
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
                tmux_label: Some(tmux_label.clone()),
                discovered_only: true,
                transcript_path: None,
                metrics: None,
                host_id: Some(self.host_id.clone()),
                host_display_name: Some(display_name.to_string()),
                mux_kind: Some("tmux".to_string()),
                resume_id: None,
                suspended_at_ms: None,
                recovery: None,
                service_tier: effective_tier,
                agy_orchestrator: effective_orch,
                rollover_from: None,
                rollover_to: None,
            };
            let response = serde_json::json!({
                "session_id": qualified_sid,
                "pane_id": qualified_pane,
                "host_id": self.host_id,
                "tmux_target": tmux_target,
                "tmux_label": tmux_label,
                "agent": req.agent,
                "model": effective_model,
                "effort": initial_effort,
                "cwd": pf.lex_cwd,
            });
            Ok(RemoteSpawnOutcome { session, response })
        })
    }

    fn stage_input_files<'a>(
        &'a self,
        files: &'a [(String, PathBuf)],
    ) -> BoxFuture<'a, Result<HashMap<PathBuf, String>, ApiError>> {
        Box::pin(async move {
            let mut result = HashMap::with_capacity(files.len());
            if files.is_empty() {
                return Ok(result);
            }
            for (raw_name, local_path) in files {
                let safe_name = validate_stage_filename(raw_name)?;
                let lp = local_path.clone();
                let bytes = tokio::task::spawn_blocking(move || std::fs::read(&lp))
                    .await
                    .map_err(|e| ApiError::internal(format!("read stage file join: {e}")))?
                    .map_err(|e| {
                        ApiError::bad_request(format!(
                            "cannot read input file {}: {e}",
                            local_path.display()
                        ))
                    })?;
                if bytes.is_empty() {
                    return Err(ApiError::bad_request(format!(
                        "input file {} is empty",
                        local_path.display()
                    )));
                }
                if bytes.len() > MAX_IMAGE_BYTES {
                    return Err(ApiError::bad_request(format!(
                        "input file {} exceeds 10 MiB limit ({} bytes)",
                        local_path.display(),
                        bytes.len()
                    )));
                }
                let cache_key = (safe_name.clone(), bytes.len() as u64, fnv1a_64(&bytes));
                if let Some(hit) = self
                    .staged_cache
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .get(&cache_key)
                {
                    result.insert(local_path.clone(), hit.to_string());
                    continue;
                }

                let expected_len = bytes.len();
                let max_plus_one = MAX_IMAGE_BYTES + 1;
                let script = format!(
                    r#"umask 077
DIR="$HOME/.cache/starfane/inputs"
mkdir -p "$DIR" || exit 10
chmod 700 "$DIR" 2>/dev/null || true
TMP="$DIR/{name}.tmp.$$"
DST="$DIR/{name}"
if ! head -c {max_plus_one} > "$TMP"; then
  rm -f "$TMP" 2>/dev/null || true
  exit 11
fi
SZ=$(wc -c < "$TMP" | tr -d ' \t\n\r')
if [ "$SZ" != "{expected_len}" ] || [ "$SZ" -gt {max_bytes} ]; then
  rm -f "$TMP" 2>/dev/null || true
  printf 'ERR:SIZE:%s\n' "$SZ" >&2
  exit 12
fi
chmod 600 "$TMP" 2>/dev/null || true
mv -f "$TMP" "$DST" || {{ rm -f "$TMP" 2>/dev/null || true; exit 13; }}
printf 'STAGED:%s\n' "$DST"
"#,
                    name = safe_name,
                    max_plus_one = max_plus_one,
                    expected_len = expected_len,
                    max_bytes = MAX_IMAGE_BYTES,
                );
                let timeout = self.transport.timeout().max(Duration::from_secs(15));
                // Small pastes (<= 64 KiB) ride the persistent interactive conduit (0 ssh fork);
                // large binary uploads (> 64 KiB, e.g. 5 MB screenshots) use one-shot `SshExec`
                // under `io_sem` so they never head-of-line block `lane_interactive`.
                let out = if bytes.len() <= SSH_STAGE_CONDUIT_MAX_BYTES {
                    let _permit = self
                        .interactive_sem
                        .clone()
                        .acquire_owned()
                        .await
                        .map_err(|_| ApiError::internal("ssh interactive semaphore closed"))?;
                    self.exec_conduit_idempotent(
                        ConduitLane::Interactive,
                        &script,
                        Some(&bytes),
                        timeout,
                    )
                    .await
                    .map_err(|e| {
                        self.circuit
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .record_failure(id::now_ms(), e.to_string());
                        ApiError::new(ErrorCode::Unavailable, format!("ssh stage file: {e}"))
                    })?
                } else {
                    let _permit = self
                        .io_sem
                        .clone()
                        .acquire_owned()
                        .await
                        .map_err(|_| ApiError::internal("ssh semaphore closed"))?;
                    let transport = self.transport.clone();
                    tokio::task::spawn_blocking(move || {
                        transport.run_shell_bytes(&script, Some(&bytes), timeout)
                    })
                    .await
                    .map_err(|e| ApiError::internal(format!("ssh stage file join: {e}")))?
                    .map_err(|e| {
                        self.circuit
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .record_failure(id::now_ms(), e.to_string());
                        ApiError::new(ErrorCode::Unavailable, format!("ssh stage file: {e}"))
                    })?
                };
                if !out.success() {
                    let msg = format!(
                        "ssh {} stage file failed (exit {:?}): {}",
                        self.host_id,
                        out.exit_code,
                        out.stderr.trim()
                    );
                    if out.exit_code == Some(255) {
                        self.circuit
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .record_failure(id::now_ms(), msg.clone());
                    }
                    return Err(ApiError::new(ErrorCode::Unavailable, msg));
                }
                let stdout = String::from_utf8_lossy(&out.stdout);
                let remote_path = stdout
                    .lines()
                    .find_map(|l| l.strip_prefix("STAGED:"))
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| ApiError::internal("ssh stage file missing STAGED path"))?
                    .to_string();
                self.circuit
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .record_success();
                self.staged_cache
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .insert(cache_key, remote_path.clone());
                result.insert(local_path.clone(), remote_path);
            }
            Ok(result)
        })
    }

    fn probe_now(&self) -> BoxFuture<'_, Result<HostProbeOutcome, ApiError>> {
        Box::pin(async move {
            self.circuit
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .reset_for_probe();
            let display = self
                .last_display_name
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone();
            let empty = HashSet::new();
            match self.run_sync_inner(&display, &empty, true).await {
                Ok(snap) => Ok(HostProbeOutcome {
                    host_id: self.host_id.clone(),
                    status: snap.host.status,
                    rtt_ms: snap.host.rtt_ms,
                    next_retry_ms: snap.host.next_retry_ms,
                    retry_paused: snap.host.retry_paused,
                    error: None,
                    snapshot: Some(snap),
                }),
                Err(err) => {
                    let cb = self.circuit.lock().unwrap_or_else(|p| p.into_inner());
                    Ok(HostProbeOutcome {
                        host_id: self.host_id.clone(),
                        status: cb.status(),
                        rtt_ms: self.transport.rtt_ms(),
                        next_retry_ms: cb.next_retry_ms(),
                        retry_paused: cb.is_retry_paused(),
                        error: Some(err),
                        snapshot: None,
                    })
                }
            }
        })
    }

    fn rtt_ms(&self) -> Option<u64> {
        self.transport.rtt_ms()
    }

    fn sync_ms(&self) -> Option<u64> {
        let v = self.last_sync_ms.load(Ordering::Acquire);
        (v != RTT_UNSET).then_some(v)
    }

    fn next_retry_ms(&self) -> Option<u64> {
        self.circuit
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .next_retry_ms()
    }

    fn circuit_status(&self) -> HostStatus {
        self.circuit
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .status()
    }

    fn is_retry_paused(&self) -> bool {
        self.circuit
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_retry_paused()
    }

    fn set_retry_paused(&self, paused: bool) {
        let mut cb = self.circuit.lock().unwrap_or_else(|p| p.into_inner());
        if paused {
            cb.pause_retry();
        } else {
            cb.reset_for_probe();
        }
    }

    fn capture_pane<'a>(
        &'a self,
        local_pane: &'a PaneId,
        req: &'a CaptureRequest,
    ) -> BoxFuture<'a, Result<PanePreview, ApiError>> {
        Box::pin(async move {
            if is_zellij_pane_id(local_pane.as_str()) {
                let pane = local_pane.clone();
                let req_owned = req.clone();
                let mut preview = self
                    .run_zellij_blocking(&self.io_sem, "capture", true, move |zj| {
                        zj.capture_pane(&pane, &req_owned)
                    })
                    .await?;
                preview.pane_id = qualify_host_pane(&self.host_id, &preview.pane_id);
                return Ok(preview);
            }
            validate_tmux_pane_id(local_pane)?;
            {
                let cb = self.circuit.lock().unwrap_or_else(|p| p.into_inner());
                cb.fast_fail_if_offline(&self.host_id, id::now_ms())?;
            }
            let _permit = self
                .io_sem
                .clone()
                .acquire_owned()
                .await
                .map_err(|_| ApiError::internal("ssh semaphore closed"))?;
            let script = self.build_capture_pane_script(local_pane, req);
            let out = self
                .exec_conduit_idempotent(
                    ConduitLane::Interactive,
                    &script,
                    None,
                    self.transport.timeout(),
                )
                .await
                .map_err(|e| {
                    self.circuit
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .record_failure(id::now_ms(), e.to_string());
                    ApiError::new(ErrorCode::Unavailable, format!("ssh capture: {e}"))
                })?
                .into_utf8_lossy();
            if !out.success {
                let msg = format!(
                    "ssh {} capture failed (exit {:?}): {}",
                    self.host_id,
                    out.code,
                    out.stderr.trim()
                );
                if out.code == Some(255) {
                    self.circuit
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .record_failure(id::now_ms(), msg.clone());
                }
                return Err(ApiError::new(ErrorCode::Unavailable, msg));
            }
            self.circuit
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .record_success();
            parse_capture_pane_output(&self.host_id, local_pane, req, &out.stdout)
        })
    }

    fn resize_pane<'a>(
        &'a self,
        local_pane: &'a PaneId,
        cols: u16,
        rows: Option<u16>,
    ) -> BoxFuture<'a, Result<starfane_tmux::PaneResizeOutcome, ApiError>> {
        let cols = cols.clamp(60, 240);
        let rows = rows.map(|r| r.clamp(20, 80));
        Box::pin(async move {
            if is_zellij_pane_id(local_pane.as_str()) {
                return Err(ApiError::bad_request("zellij pane resize is not supported"));
            }
            validate_tmux_pane_id(local_pane)?;
            {
                let cb = self.circuit.lock().unwrap_or_else(|p| p.into_inner());
                cb.fast_fail_if_offline(&self.host_id, id::now_ms())?;
            }
            let _permit = self
                .io_sem
                .clone()
                .acquire_owned()
                .await
                .map_err(|_| ApiError::internal("ssh semaphore closed"))?;
            let tmux_cmd = self.tmux_cmd_prefix();
            let pane_q = shell_single_quote(local_pane.as_str());
            let y_flag = rows.map(|r| format!(" -y {r}")).unwrap_or_default();
            let script = format!(
                r##"{bootstrap}
PANE={pane_q}
META=$({tmux} display-message -p -t "$PANE" "#{{session_attached}}:#{{window_panes}}:#{{pane_width}}:#{{pane_height}}" 2>&1) || {{ printf 'ERR:%s\n' "$META"; exit 3; }}
IFS=':' read -r ATT WP PW PH <<__SF_RS_EOF__
$META
__SF_RS_EOF__
if [ "${{ATT:-0}}" -gt 0 ]; then
  printf 'SKIP:client_attached:%s:%s\n' "$PW" "$PH"
  exit 0
fi
if [ "${{WP:-1}}" -gt 1 ]; then
  printf 'SKIP:multi_pane:%s:%s\n' "$PW" "$PH"
  exit 0
fi
{tmux} resize-window -t "$PANE" -x {cols}{y_flag} || exit 4
printf 'OK:%s:%s\n' "{cols}" "{out_h}"
"##,
                bootstrap = REMOTE_PATH_BOOTSTRAP,
                tmux = tmux_cmd,
                pane_q = pane_q,
                cols = cols,
                y_flag = y_flag,
                out_h = rows
                    .map(|r| r.to_string())
                    .unwrap_or_else(|| "$PH".to_string()),
            );
            let out = self
                .exec_conduit_idempotent(
                    ConduitLane::ControlFast,
                    &script,
                    None,
                    self.transport.timeout(),
                )
                .await
                .map_err(|e| ApiError::new(ErrorCode::Unavailable, format!("ssh resize: {e}")))?
                .into_utf8_lossy();
            if !out.success {
                return Err(ApiError::new(
                    ErrorCode::Unavailable,
                    format!("ssh {} resize failed: {}", self.host_id, out.stderr.trim()),
                ));
            }
            self.circuit
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .record_success();
            let line = out.stdout.lines().last().unwrap_or("").trim();
            if let Some(rest) = line.strip_prefix("SKIP:") {
                let mut parts = rest.splitn(3, ':');
                let reason = parts.next().unwrap_or("skipped").to_string();
                let pw = parts
                    .next()
                    .and_then(|v| v.parse::<u16>().ok())
                    .unwrap_or(80);
                let ph = parts
                    .next()
                    .and_then(|v| v.parse::<u16>().ok())
                    .unwrap_or(24);
                return Ok(starfane_tmux::PaneResizeOutcome {
                    resized: false,
                    reason: Some(reason),
                    pane_width: pw,
                    pane_height: ph,
                });
            }
            if let Some(rest) = line.strip_prefix("OK:") {
                let mut parts = rest.splitn(2, ':');
                let pw = parts
                    .next()
                    .and_then(|v| v.parse::<u16>().ok())
                    .unwrap_or(cols);
                let ph = parts
                    .next()
                    .and_then(|v| v.parse::<u16>().ok())
                    .unwrap_or(rows.unwrap_or(40));
                return Ok(starfane_tmux::PaneResizeOutcome {
                    resized: true,
                    reason: None,
                    pane_width: pw,
                    pane_height: ph,
                });
            }
            Err(ApiError::internal(format!(
                "unexpected ssh resize output: {:?}",
                out.stdout
            )))
        })
    }

    fn fetch_transcript<'a>(
        &'a self,
        remote_session: &'a SessionId,
        query: &'a TranscriptQuery,
    ) -> BoxFuture<'a, Result<TranscriptResponse, ApiError>> {
        self.fetch_transcript_with_hint(remote_session, query, None)
    }

    fn fetch_transcript_with_hint<'a>(
        &'a self,
        remote_session: &'a SessionId,
        query: &'a TranscriptQuery,
        fallback_record: Option<&'a SessionRecord>,
    ) -> BoxFuture<'a, Result<TranscriptResponse, ApiError>> {
        let query = *query;
        let fallback_lookup = fallback_record.and_then(|rec| {
            let tp = rec.transcript_path.as_deref()?.trim();
            if tp.is_empty() || rec.agent.is_shell() {
                return None;
            }
            Some(RemoteSessionLookup {
                agent: rec.agent,
                remote_path: tp.to_string(),
                latest_stat: None,
                metrics: rec.metrics.clone(),
            })
        });
        Box::pin(async move {
            let now_ms = id::now_ms();
            {
                let cb = self.circuit.lock().unwrap_or_else(|p| p.into_inner());
                cb.fast_fail_if_offline(&self.host_id, now_ms)?;
            }
            let (lookup, remote_home) = {
                let ds = self.discovery.lock().unwrap_or_else(|p| p.into_inner());
                (
                    ds.session_lookup
                        .get(remote_session)
                        .cloned()
                        .or(fallback_lookup),
                    ds.remote_home.clone().unwrap_or_default(),
                )
            };
            let Some(info) = lookup else {
                return Ok(TranscriptResponse::none(None));
            };
            if remote_home.is_empty() {
                return Ok(TranscriptResponse {
                    source: "none".to_string(),
                    transcript_path: Some(info.remote_path),
                    messages: Vec::new(),
                    has_more: false,
                    total_messages: 0,
                    start_seq: 0,
                    next_before: None,
                    metrics: info.metrics,
                    linked_docs: Vec::new(),
                    user_prompts: Vec::new(),
                });
            }
            RemoteTranscriptMirror::validate_remote_transcript_path(
                &remote_home,
                &info.remote_path,
            )
            .map_err(ApiError::bad_request)?;

            let _permit = self
                .io_sem
                .clone()
                .acquire_owned()
                .await
                .map_err(|_| ApiError::internal("ssh semaphore closed"))?;

            let page_res = self
                .mirror
                .read_page_and_metrics_conduit(
                    &self.conduit_pool,
                    ConduitLane::Interactive,
                    &self.transcript_index,
                    self.host_id.as_str(),
                    &remote_home,
                    info.agent,
                    &info.remote_path,
                    info.latest_stat,
                    query,
                    info.metrics.clone(),
                    now_ms,
                )
                .await;

            match page_res {
                Ok(outcome) => {
                    self.circuit
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .record_success();
                    if outcome.response.metrics.is_some() {
                        let mut ds = self.discovery.lock().unwrap_or_else(|p| p.into_inner());
                        if let Some(lk) = ds.session_lookup.get_mut(remote_session) {
                            lk.metrics = outcome.response.metrics.clone();
                        }
                    }
                    Ok(outcome.response)
                }
                Err(TmuxError::InvalidRequest(m)) => Err(ApiError::bad_request(m)),
                Err(e) => {
                    let is_transport_fail = matches!(
                        e,
                        TmuxError::Timeout { .. }
                            | TmuxError::Io { .. }
                            | TmuxError::Command {
                                code: Some(255),
                                ..
                            }
                    );
                    if is_transport_fail {
                        self.circuit
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .record_failure(id::now_ms(), e.to_string());
                    }
                    Err(ApiError::new(
                        ErrorCode::Unavailable,
                        format!("ssh transcript {}: {e}", self.host_id),
                    ))
                }
            }
        })
    }

    fn dispatch_interactive<'a>(
        &'a self,
        _remote_session: Option<&'a SessionId>,
        local_pane: &'a PaneId,
        text: &'a str,
        settle_ms: u64,
    ) -> BoxFuture<'a, Result<DeliveryReport, ApiError>> {
        Box::pin(async move {
            if is_zellij_pane_id(local_pane.as_str()) {
                self.ensure_zellij_enabled()?;
                let clean_text = text.replace('\r', "");
                validate_interactive_text(&clean_text)
                    .map_err(|e| ApiError::bad_request(e.to_string()))?;
                let qualified = qualify_host_pane(&self.host_id, local_pane);
                let (effective_settle, _) = fast_ssh_dispatch_timings(settle_ms, &clean_text);

                let _permit = self
                    .interactive_sem
                    .clone()
                    .acquire_owned()
                    .await
                    .map_err(|_| ApiError::internal("ssh interactive semaphore closed"))?;

                let pane_check = local_pane.clone();
                let zj_list = self.zellij.clone();
                let panes = tokio::task::spawn_blocking(move || zj_list.list_panes())
                    .await
                    .map_err(|e| ApiError::internal(format!("ssh zellij dispatch join: {e}")))?
                    .map_err(|err| {
                        if is_ssh_transport_tmux_error(&err) {
                            self.circuit
                                .lock()
                                .unwrap_or_else(|p| p.into_inner())
                                .record_failure(id::now_ms(), err.to_string());
                        }
                        self.map_zellij_error("dispatch", err)
                    })?;
                self.circuit
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .record_success();

                let Some(pane_info) = panes.into_iter().find(|p| p.pane_id == pane_check) else {
                    return Ok(DeliveryReport {
                        level: DeliveryLevel::L2Inject,
                        status: DeliveryStatus::Failed,
                        gate: Some(GateReport::from_checks(
                            vec![(GateCheck::PaneAlive, false)],
                            Some(format!("pane {qualified} not found")),
                        )),
                        pane: Some(qualified),
                        ack: None,
                    });
                };
                let gate = starfane_tmux::check_interactive_gate(&pane_info);
                if !gate.passed {
                    return Ok(DeliveryReport {
                        level: DeliveryLevel::L2Inject,
                        status: DeliveryStatus::Failed,
                        gate: Some(gate),
                        pane: Some(qualified),
                        ack: None,
                    });
                }

                let pane_paste = local_pane.clone();
                let paste_payload = clean_text.clone();
                let zj_paste = self.zellij.clone();
                tokio::task::spawn_blocking(move || {
                    zj_paste.paste_interactive_text(&pane_paste, &paste_payload)
                })
                .await
                .map_err(|e| ApiError::internal(format!("ssh zellij paste join: {e}")))?
                .map_err(|err| {
                    if is_ssh_transport_tmux_error(&err) {
                        self.circuit
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .record_failure(id::now_ms(), err.to_string());
                    }
                    self.map_zellij_error("dispatch paste", err)
                })?;

                if effective_settle > 0 {
                    tokio::time::sleep(Duration::from_millis(effective_settle)).await;
                }

                let pane_enter = local_pane.clone();
                let zj_enter = self.zellij.clone();
                tokio::task::spawn_blocking(move || zj_enter.submit_enter(&pane_enter))
                    .await
                    .map_err(|e| ApiError::internal(format!("ssh zellij enter join: {e}")))?
                    .map_err(|err| {
                        if is_ssh_transport_tmux_error(&err) {
                            self.circuit
                                .lock()
                                .unwrap_or_else(|p| p.into_inner())
                                .record_failure(id::now_ms(), err.to_string());
                        }
                        self.map_zellij_error("dispatch submit", err)
                    })?;

                self.circuit
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .record_success();
                self.discovery
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .tail_cache
                    .remove(local_pane);

                return Ok(DeliveryReport {
                    level: DeliveryLevel::L2Inject,
                    status: DeliveryStatus::Delivered,
                    gate: Some(gate),
                    pane: Some(qualified),
                    ack: Some(format!("ssh:{}:confirmed", self.host_id)),
                });
            }
            validate_tmux_pane_id(local_pane)?;
            let clean_text = text.replace('\r', "");
            validate_interactive_text(&clean_text)
                .map_err(|e| ApiError::bad_request(e.to_string()))?;

            let qualified = qualify_host_pane(&self.host_id, local_pane);
            let known_agent = self
                .discovery
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .pane_agent
                .get(local_pane)
                .copied();
            let (effective_settle, post_check_ms) =
                fast_ssh_dispatch_timings(settle_ms, &clean_text);

            let _permit = self
                .interactive_sem
                .clone()
                .acquire_owned()
                .await
                .map_err(|_| ApiError::internal("ssh interactive semaphore closed"))?;

            // RTT 1: Single compound gate + copy-mode cancel + pre-screen modal guard +
            // bracketed paste + fast-ack settle + C-m + fast post-capture over persistent
            // `ConduitLane::Interactive` (NEVER auto-retried on exit 255 / transport failure).
            let script = self.build_dispatch_script(
                local_pane,
                known_agent,
                effective_settle,
                post_check_ms,
            );
            let timeout = self.transport.timeout().max(Duration::from_secs(12));
            let out = self
                .conduit_pool
                .exec_bytes(
                    ConduitLane::ControlFast,
                    &script,
                    Some(clean_text.as_bytes()),
                    timeout,
                )
                .await
                .map_err(|e| {
                    self.circuit
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .record_failure(id::now_ms(), e.to_string());
                    ApiError::new(ErrorCode::Unavailable, format!("ssh dispatch: {e}"))
                })?;

            if !out.success() {
                let msg = format!(
                    "ssh {} dispatch failed (exit {:?}): {}",
                    self.host_id,
                    out.exit_code,
                    out.stderr.trim()
                );
                if out.exit_code == Some(255) {
                    self.circuit
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .record_failure(id::now_ms(), msg.clone());
                }
                return Err(ApiError::new(ErrorCode::Unavailable, msg));
            }

            self.circuit
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .record_success();

            let stdout = String::from_utf8_lossy(&out.stdout);
            let parsed = parse_dispatch_rtt1_output(&stdout).map_err(ApiError::internal)?;
            let base_checks = vec![
                (GateCheck::PaneAlive, true),
                (GateCheck::NotInMode, true),
                (GateCheck::NotSynchronized, true),
            ];

            match parsed {
                ParsedDispatchRtt1::Missing(detail) => Ok(DeliveryReport {
                    level: DeliveryLevel::L2Inject,
                    status: DeliveryStatus::Failed,
                    gate: Some(GateReport::from_checks(
                        vec![(GateCheck::PaneAlive, false)],
                        Some(detail),
                    )),
                    pane: Some(qualified),
                    ack: None,
                }),
                ParsedDispatchRtt1::GateFailed(failed_check, detail) => {
                    let checks = vec![
                        (GateCheck::PaneAlive, failed_check != GateCheck::PaneAlive),
                        (GateCheck::NotInMode, failed_check != GateCheck::NotInMode),
                        (
                            GateCheck::NotSynchronized,
                            failed_check != GateCheck::NotSynchronized,
                        ),
                    ];
                    Ok(DeliveryReport {
                        level: DeliveryLevel::L2Inject,
                        status: DeliveryStatus::Failed,
                        gate: Some(GateReport::from_checks(checks, Some(detail))),
                        pane: Some(qualified),
                        ack: None,
                    })
                }
                ParsedDispatchRtt1::ModalBlock { pre_screen } => {
                    let reason = known_agent
                        .and_then(|a| detect_blocking_startup_prompt(a, &pre_screen))
                        .unwrap_or("remote agent waiting on interactive startup modal");
                    let mut checks = base_checks;
                    checks.push((GateCheck::InputEmpty, false));
                    Ok(DeliveryReport {
                        level: DeliveryLevel::L2Inject,
                        status: DeliveryStatus::Failed,
                        gate: Some(GateReport::from_checks(checks, Some(reason.to_string()))),
                        pane: Some(qualified),
                        ack: None,
                    })
                }
                ParsedDispatchRtt1::InjectErr(detail) => Ok(DeliveryReport {
                    level: DeliveryLevel::L2Inject,
                    status: DeliveryStatus::Failed,
                    gate: Some(GateReport::from_checks(base_checks, Some(detail))),
                    pane: Some(qualified),
                    ack: None,
                }),
                ParsedDispatchRtt1::Ok {
                    exited_copy_mode,
                    pane_cmd,
                    post_meta,
                    pre_screen,
                    mut post_screen,
                } => {
                    let gate = GateReport::from_checks(base_checks.clone(), None);
                    let Some((post_dead, post_in_mode, mut post_cursor_y)) =
                        parse_post_meta(&post_meta)
                    else {
                        return Ok(DeliveryReport {
                            level: DeliveryLevel::L2Inject,
                            status: DeliveryStatus::Failed,
                            gate: Some(GateReport::from_checks(
                                base_checks,
                                Some(format!("pane {qualified} disappeared during injection")),
                            )),
                            pane: Some(qualified),
                            ack: None,
                        });
                    };
                    if post_dead {
                        return Ok(DeliveryReport {
                            level: DeliveryLevel::L2Inject,
                            status: DeliveryStatus::Failed,
                            gate: Some(GateReport::from_checks(
                                base_checks,
                                Some("pane exited during injection".into()),
                            )),
                            pane: Some(qualified),
                            ack: None,
                        });
                    }
                    if post_in_mode {
                        return Ok(DeliveryReport {
                            level: DeliveryLevel::L2Inject,
                            status: DeliveryStatus::Unconfirmed,
                            gate: Some(GateReport::from_checks(
                                base_checks,
                                Some("pane entered copy-mode during injection".into()),
                            )),
                            pane: Some(qualified),
                            ack: Some("copy_mode_race".into()),
                        });
                    }

                    let tui_agent = known_agent
                        .or_else(|| infer_agent_from_cmd(&pane_cmd))
                        .filter(|a| {
                            matches!(
                                a,
                                AgentKind::Claude
                                    | AgentKind::Codex
                                    | AgentKind::Agy
                                    | AgentKind::Dsh
                            )
                        });

                    if let (Some(a), false) = (tui_agent, pre_screen.trim().is_empty()) {
                        let mut stuck = is_paste_stuck_in_prompt(
                            a,
                            &pre_screen,
                            &post_screen,
                            post_cursor_y,
                            &clean_text,
                        );
                        // If the remote TUI has not rendered any screen change yet at `post_check_ms`
                        // (`post_screen == pre_screen`), observe once more after 240ms (without
                        // pressing `C-m` yet) so a delayed paste render with a swallowed Enter is caught.
                        if !stuck
                            && !post_screen.trim().is_empty()
                            && post_screen.trim() == pre_screen.trim()
                        {
                            let obs_script =
                                self.build_post_observe_only_script(local_pane, "0.24");
                            if let Ok(obs_bytes) = self
                                .conduit_pool
                                .exec_bytes(
                                    ConduitLane::ControlFast,
                                    &obs_script,
                                    None,
                                    self.transport.timeout(),
                                )
                                .await
                            {
                                let obs_out = obs_bytes.into_utf8_lossy();
                                if obs_out.success {
                                    let obs_clean = obs_out.stdout.replace("\r\n", "\n");
                                    let obs_meta = obs_clean
                                        .lines()
                                        .find_map(|l| l.strip_prefix("POST_META:"))
                                        .unwrap_or("MISSING");
                                    if let Some((o_dead, o_mode, o_cy)) = parse_post_meta(obs_meta)
                                    {
                                        if !o_dead && !o_mode {
                                            post_cursor_y = o_cy;
                                            post_screen = extract_marked_block(
                                                &obs_clean,
                                                "__SF_POST__",
                                                "__SF_POST_END__",
                                            )
                                            .unwrap_or("")
                                            .to_string();
                                            stuck = is_paste_stuck_in_prompt(
                                                a,
                                                &pre_screen,
                                                &post_screen,
                                                post_cursor_y,
                                                &clean_text,
                                            );
                                        }
                                    }
                                }
                            }
                        }
                        let mut retried = false;
                        if stuck {
                            const RETRY_SCHEDULE: [(&str, &str); 2] =
                                [("0.20", "0.22"), ("0.30", "0.24")];
                            for (settle_s, observe_s) in RETRY_SCHEDULE {
                                retried = true;
                                let r_script =
                                    self.build_enter_retry_script(local_pane, settle_s, observe_s);
                                let r_out = self
                                    .conduit_pool
                                    .exec_bytes(
                                        ConduitLane::ControlFast,
                                        &r_script,
                                        None,
                                        self.transport.timeout(),
                                    )
                                    .await
                                    .map_err(|e| {
                                        ApiError::new(
                                            ErrorCode::Unavailable,
                                            format!("ssh C-m retry: {e}"),
                                        )
                                    })?
                                    .into_utf8_lossy();
                                if !r_out.success {
                                    break;
                                }
                                let r_clean = r_out.stdout.replace("\r\n", "\n");
                                let r_meta = r_clean
                                    .lines()
                                    .find_map(|l| l.strip_prefix("POST_META:"))
                                    .unwrap_or("MISSING");
                                let Some((r_dead, r_mode, r_cy)) = parse_post_meta(r_meta) else {
                                    return Ok(DeliveryReport {
                                        level: DeliveryLevel::L2Inject,
                                        status: DeliveryStatus::Failed,
                                        gate: Some(GateReport::from_checks(
                                            base_checks,
                                            Some(format!(
                                                "pane {qualified} disappeared during retry"
                                            )),
                                        )),
                                        pane: Some(qualified),
                                        ack: None,
                                    });
                                };
                                if r_dead {
                                    return Ok(DeliveryReport {
                                        level: DeliveryLevel::L2Inject,
                                        status: DeliveryStatus::Failed,
                                        gate: Some(GateReport::from_checks(
                                            base_checks,
                                            Some("pane exited during retry".into()),
                                        )),
                                        pane: Some(qualified),
                                        ack: None,
                                    });
                                }
                                if r_mode {
                                    return Ok(DeliveryReport {
                                        level: DeliveryLevel::L2Inject,
                                        status: DeliveryStatus::Unconfirmed,
                                        gate: Some(GateReport::from_checks(
                                            base_checks,
                                            Some("pane entered copy-mode during retry".into()),
                                        )),
                                        pane: Some(qualified),
                                        ack: Some("copy_mode_race".into()),
                                    });
                                }
                                post_cursor_y = r_cy;
                                post_screen = extract_marked_block(
                                    &r_clean,
                                    "__SF_POST__",
                                    "__SF_POST_END__",
                                )
                                .unwrap_or("")
                                .to_string();
                                stuck = is_paste_stuck_in_prompt(
                                    a,
                                    &pre_screen,
                                    &post_screen,
                                    post_cursor_y,
                                    &clean_text,
                                );
                                if !stuck {
                                    break;
                                }
                            }
                        }
                        if stuck {
                            return Ok(DeliveryReport {
                                level: DeliveryLevel::L2Inject,
                                status: DeliveryStatus::Unconfirmed,
                                gate: Some(GateReport::from_checks(
                                    base_checks,
                                    Some(
                                        "message remained in prompt input box after retry; Enter may not have submitted"
                                            .into(),
                                    ),
                                )),
                                pane: Some(qualified),
                                ack: Some("stuck_in_prompt".into()),
                            });
                        }
                        let suffix = if retried {
                            "retry_confirmed"
                        } else if exited_copy_mode {
                            "exited_copy_mode_confirmed"
                        } else {
                            "confirmed"
                        };
                        {
                            let mut ds = self.discovery.lock().unwrap_or_else(|p| p.into_inner());
                            ds.tail_cache.remove(local_pane);
                            if !starfane_tmux::is_bare_slash_command(&clean_text) {
                                if let Some(w) = ds.pane_watch.get_mut(local_pane) {
                                    w.stable_ticks = 0;
                                    if w.state == SessionState::Idle {
                                        w.state = SessionState::Working;
                                        w.state_since_ms = id::now_ms();
                                    }
                                    w.last_event_ms = id::now_ms();
                                }
                            }
                        }
                        return Ok(DeliveryReport {
                            level: DeliveryLevel::L2Inject,
                            status: DeliveryStatus::Delivered,
                            gate: Some(gate),
                            pane: Some(qualified),
                            ack: Some(format!("ssh:{}:{suffix}", self.host_id)),
                        });
                    }

                    let suffix = if exited_copy_mode {
                        "exited_copy_mode_confirmed"
                    } else {
                        "confirmed"
                    };
                    self.discovery
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .tail_cache
                        .remove(local_pane);
                    Ok(DeliveryReport {
                        level: DeliveryLevel::L2Inject,
                        status: DeliveryStatus::Delivered,
                        gate: Some(gate),
                        pane: Some(qualified),
                        ack: Some(format!("ssh:{}:{suffix}", self.host_id)),
                    })
                }
            }
        })
    }

    fn focus_pane<'a>(
        &'a self,
        _remote_session: &'a SessionId,
        local_pane: &'a PaneId,
    ) -> BoxFuture<'a, Result<serde_json::Value, ApiError>> {
        Box::pin(async move {
            if is_zellij_pane_id(local_pane.as_str()) {
                let pane = local_pane.clone();
                let outcome = self
                    .run_zellij_blocking(&self.interactive_sem, "focus", false, move |zj| {
                        zj.focus_pane(&pane)
                    })
                    .await?;
                let remote_attach = format!(
                    "{} attach {}",
                    shell_single_quote(&self.zellij_bin),
                    shell_single_quote(&outcome.session_name)
                );
                let attach_cmd = format!(
                    "ssh -t {} {}",
                    shell_single_quote(self.transport.target()),
                    shell_single_quote(&remote_attach)
                );
                return Ok(serde_json::json!({
                    "focused": true,
                    "session_name": outcome.session_name,
                    "tmux_target": outcome.tmux_target,
                    "attach_command": attach_cmd,
                }));
            }
            validate_tmux_pane_id(local_pane)?;
            let _permit = self
                .interactive_sem
                .clone()
                .acquire_owned()
                .await
                .map_err(|_| ApiError::internal("ssh interactive semaphore closed"))?;
            let tmux_cmd = self.tmux_cmd_prefix();
            let pane_q = shell_single_quote(local_pane.as_str());
            let script = format!(
                r##"{bootstrap}
SF_TAB=$(printf '\t')
PANE={pane_q}
META=$({tmux} display-message -p -t "$PANE" "#{{session_name}}${{SF_TAB}}#{{session_name}}:#{{window_index}}.#{{pane_index}}" 2>&1) || {{ printf '%s\n' "$META" >&2; exit 2; }}
{tmux} select-window -t "$PANE" 2>/dev/null || true
{tmux} select-pane -t "$PANE" 2>/dev/null || true
printf '%s\n' "$META"
"##,
                bootstrap = REMOTE_PATH_BOOTSTRAP,
                pane_q = pane_q,
                tmux = tmux_cmd,
            );
            let out = self
                .exec_conduit_idempotent(
                    ConduitLane::ControlFast,
                    &script,
                    None,
                    self.transport.timeout(),
                )
                .await
                .map_err(|e| ApiError::new(ErrorCode::Unavailable, format!("ssh focus: {e}")))?
                .into_utf8_lossy();
            if !out.success {
                let err = out.stderr.trim();
                let lower = err.to_ascii_lowercase();
                if out.code != Some(255)
                    && (lower.contains("can't find pane")
                        || lower.contains("no such pane")
                        || lower.contains("pane not found"))
                {
                    return Err(ApiError::not_found(err));
                }
                return Err(ApiError::new(
                    ErrorCode::Unavailable,
                    format!("ssh focus: {err}"),
                ));
            }
            let line = out
                .stdout
                .lines()
                .next()
                .unwrap_or("")
                .trim_end_matches(['\r', '\n']);
            let parts = starfane_tmux::split_tmux_fields(line);
            if parts.len() != 2 || parts[0].trim().is_empty() || parts[1].trim().is_empty() {
                return Err(ApiError::internal(format!(
                    "unexpected ssh focus output: {line:?}"
                )));
            }
            let (session_name, tmux_target) = (parts[0].trim(), parts[1].trim());
            let sock_part = match &self.tmux_socket {
                Some(s) => format!("-L {} ", shell_single_quote(s)),
                None => String::new(),
            };
            let remote_attach = format!(
                "{} {}attach -t {}",
                shell_single_quote(&self.tmux_bin),
                sock_part,
                shell_single_quote(session_name)
            );
            let attach_cmd = format!(
                "ssh -t {} {}",
                shell_single_quote(self.transport.target()),
                shell_single_quote(&remote_attach)
            );
            Ok(serde_json::json!({
                "focused": true,
                "session_name": session_name,
                "tmux_target": tmux_target,
                "attach_command": attach_cmd,
            }))
        })
    }

    fn close_pane<'a>(
        &'a self,
        remote_session: &'a SessionId,
        local_pane: &'a PaneId,
    ) -> BoxFuture<'a, Result<serde_json::Value, ApiError>> {
        Box::pin(async move {
            if is_zellij_pane_id(local_pane.as_str()) {
                let pane = local_pane.clone();
                self.run_zellij_blocking(&self.interactive_sem, "close", false, move |zj| {
                    zj.kill_pane(&pane)
                })
                .await?;
                let now_hub = id::now_ms();
                self.discovery
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .evict_pane(local_pane, now_hub);
                return Ok(serde_json::json!({
                    "closed": true,
                    "session_id": remote_session,
                    "pane": local_pane,
                }));
            }
            validate_tmux_pane_id(local_pane)?;
            let _permit = self
                .interactive_sem
                .clone()
                .acquire_owned()
                .await
                .map_err(|_| ApiError::internal("ssh interactive semaphore closed"))?;
            let script = format!(
                "{bootstrap}{tmux} kill-pane -t {pane}\n",
                bootstrap = REMOTE_PATH_BOOTSTRAP,
                tmux = self.tmux_cmd_prefix(),
                pane = shell_single_quote(local_pane.as_str()),
            );
            let out = self
                .conduit_pool
                .exec_bytes(
                    ConduitLane::ControlFast,
                    &script,
                    None,
                    self.transport.timeout(),
                )
                .await
                .map_err(|e| {
                    self.circuit
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .record_failure(id::now_ms(), e.to_string());
                    ApiError::new(ErrorCode::Unavailable, format!("ssh close: {e}"))
                })?
                .into_utf8_lossy();

            if !out.success {
                let stderr = out.stderr.trim();
                let lower = stderr.to_ascii_lowercase();
                let pane_already_gone = out.code != Some(255)
                    && (lower.contains("can't find pane")
                        || lower.contains("no such pane")
                        || lower.contains("pane not found")
                        || lower.contains("no server running")
                        || lower.contains("failed to connect to server"));
                if !pane_already_gone {
                    let msg = format!("ssh close (exit {:?}): {stderr}", out.code);
                    if out.code == Some(255) {
                        self.circuit
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .record_failure(id::now_ms(), msg.clone());
                    }
                    return Err(ApiError::new(ErrorCode::Unavailable, msg));
                }
            }

            let now_hub = id::now_ms();
            self.circuit
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .record_success();
            self.discovery
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .evict_pane(local_pane, now_hub);

            Ok(serde_json::json!({
                "closed": true,
                "session_id": remote_session,
                "pane": local_pane,
            }))
        })
    }

    fn archive_codex_thread<'a>(
        &'a self,
        thread_id: &'a str,
    ) -> BoxFuture<'a, Result<(), ApiError>> {
        let tid = thread_id.trim().to_string();
        Box::pin(async move {
            if !crate::Core::is_valid_codex_archive_id(&tid) {
                return Err(ApiError::bad_request("invalid codex thread_id for archive"));
            }
            let raw_bin = self.agent_bin(AgentKind::Codex).trim();
            let bin = if raw_bin.is_empty() { "codex" } else { raw_bin };
            let bin_q = shell_single_quote(bin);
            let tid_q = shell_single_quote(&tid);
            let script = format!(
                "{bootstrap}command -v {bin_q} >/dev/null 2>&1 || [ -x {bin_q} ] || {{ echo 'codex binary not found' >&2; exit 127; }}\nexec {bin_q} archive {tid_q}\n",
                bootstrap = REMOTE_PATH_BOOTSTRAP,
            );
            let out = self
                .conduit_pool
                .exec_bytes(
                    ConduitLane::Interactive,
                    &script,
                    None,
                    Duration::from_secs(8),
                )
                .await
                .map_err(|e| {
                    ApiError::new(ErrorCode::Unavailable, format!("ssh codex archive: {e}"))
                })?
                .into_utf8_lossy();
            if !out.success {
                let stderr = out.stderr.trim();
                return Err(ApiError::new(
                    ErrorCode::Unavailable,
                    format!(
                        "ssh codex archive {tid} failed (exit {:?}): {stderr}",
                        out.code
                    ),
                ));
            }
            Ok(())
        })
    }

    fn fetch_model_catalog(
        &self,
    ) -> BoxFuture<'_, Result<crate::core::models::ModelCatalog, ApiError>> {
        let agy_bin_cfg = self.agent_bin(AgentKind::Agy).trim().to_string();
        Box::pin(async move {
            let agy_bin = if agy_bin_cfg.is_empty() {
                "agy".to_string()
            } else {
                agy_bin_cfg
            };
            let agy_q = shell_single_quote(&agy_bin);
            let script = format!(
                "{bootstrap}printf '===SF_CX_CFG===\\n'; \
                 if [ -f \"$HOME/.codex/config.toml\" ]; then head -c 65536 \"$HOME/.codex/config.toml\"; fi; \
                 printf '\\n===SF_CX_CACHE===\\n'; \
                 if [ -f \"$HOME/.codex/models_cache.json\" ]; then head -c 524288 \"$HOME/.codex/models_cache.json\"; fi; \
                 printf '\\n===SF_CX_CATALOG===\\n'; \
                 if [ -f \"$HOME/.codex/config.toml\" ]; then \
                   _cxc=$(LC_ALL=C awk ' \
                     BEGIN {{ sq = sprintf(\"%c\", 39) }} \
                     /^[ \\t]*\\[/ {{ in_sec = 1 }} \
                     !in_sec && /^[ \\t]*model_catalog_json[ \\t]*=/ {{ \
                       line = $0; sub(/^[ \\t]*model_catalog_json[ \\t]*=[ \\t]*/, \"\", line); \
                       c1 = substr(line, 1, 1); \
                       if (c1 == \"\\\"\" || c1 == sq) {{ \
                         rest = substr(line, 2); idx = index(rest, c1); \
                         if (idx > 0) print substr(rest, 1, idx - 1); \
                       }} \
                       exit \
                     }}' \"$HOME/.codex/config.toml\" 2>/dev/null || true); \
                   case \"$_cxc\" in \
                     \"\") ;; \
                     \"~/\"*) _cxc=\"$HOME/${{_cxc#\"~/\"}}\" ;; \
                     /*) ;; \
                     *) _cxc=\"$HOME/.codex/$_cxc\" ;; \
                   esac; \
                   case \"/$_cxc/\" in \
                     */../*) _cxc=\"\" ;; \
                   esac; \
                   case \"$_cxc\" in \
                     \"$HOME/\"*) ;; \
                     *) _cxc=\"\" ;; \
                   esac; \
                   if [ -n \"$_cxc\" ] && [ -f \"$_cxc\" ]; then head -c 524288 \"$_cxc\" 2>/dev/null || true; fi; \
                 fi; \
                 printf '\\n===SF_AGY_CFG===\\n'; \
                 if [ -f \"$HOME/.gemini/antigravity-cli/settings.json\" ]; then head -c 65536 \"$HOME/.gemini/antigravity-cli/settings.json\"; fi; \
                 printf '\\n===SF_AGY_MODELS===\\n'; \
                 if command -v {agy_q} >/dev/null 2>&1 || [ -x {agy_q} ]; then \
                   if command -v timeout >/dev/null 2>&1; then timeout 12 {agy_q} models 2>/dev/null | head -c 65536 || true; \
                   elif command -v gtimeout >/dev/null 2>&1; then gtimeout 12 {agy_q} models 2>/dev/null | head -c 65536 || true; \
                   elif command -v python3 >/dev/null 2>&1; then python3 -c 'import subprocess,sys; p=subprocess.run([sys.argv[1],\"models\"],stdout=subprocess.PIPE,stderr=subprocess.DEVNULL,timeout=12); sys.stdout.buffer.write(p.stdout[:65536])' {agy_q} 2>/dev/null || true; \
                   fi; \
                 fi; \
                 printf '\\n===SF_DSH_PROFILE===\\n'; \
                 _dsh_has_acp=0; \
                 if [ -f \"$HOME/.dsh/profiles/acp/cordis.patch.yml\" ]; then head -c 32768 \"$HOME/.dsh/profiles/acp/cordis.patch.yml\"; _dsh_has_acp=1; fi; \
                 if [ -f \"$HOME/.dsh/profiles/desktop/cordis.patch.yml\" ]; then \
                   if [ \"$_dsh_has_acp\" = \"1\" ]; then printf '\\n---\\n'; fi; \
                   head -c 32768 \"$HOME/.dsh/profiles/desktop/cordis.patch.yml\"; \
                 fi; \
                 printf '\\n===SF_DSH_CRED===\\n'; \
                 if [ -f \"$HOME/.dsh/.credentials.yaml\" ]; then head -c 16384 \"$HOME/.dsh/.credentials.yaml\"; fi; \
                 printf '\\n===SF_DSH_MODELS===\\n'; \
                 if [ ! -f \"$HOME/.dsh/.credentials.yaml\" ] && [ -n \"${{DEEPSEEK_API_KEY:-}}\" ] && command -v curl >/dev/null 2>&1; then \
                   printf 'header = \"Authorization: Bearer %s\"\\nheader = \"Accept: application/json\"\\n' \"$DEEPSEEK_API_KEY\" | curl -sS -f --max-time 3 -K - 'https://api.deepseek.com/models' 2>/dev/null | head -c 65536 || true; \
                 fi; \
                 printf '\\n===SF_CX_END===\\n'\n",
                bootstrap = REMOTE_PATH_BOOTSTRAP,
            );
            let out = self
                .exec_conduit_idempotent(
                    ConduitLane::Background,
                    &script,
                    None,
                    Duration::from_secs(16),
                )
                .await
                .map_err(|e| {
                    ApiError::new(ErrorCode::Unavailable, format!("ssh model catalog: {e}"))
                })?
                .into_utf8_lossy();
            if !out.success {
                return Err(ApiError::new(
                    ErrorCode::Unavailable,
                    format!("ssh model catalog failed (exit {:?})", out.code),
                ));
            }
            let parts = parse_ssh_model_catalog_output(&out.stdout);
            let mut cat = crate::core::models::builtin_model_catalog();
            if parts.cx_cfg.is_some() || parts.cx_cache.is_some() || parts.cx_catalog.is_some() {
                cat.codex = crate::core::models::build_codex_catalog_from_texts_with_custom_catalog(
                    parts.cx_cfg.as_deref(),
                    parts.cx_cache.as_deref(),
                    parts.cx_catalog.as_deref(),
                    &[],
                );
            }
            if parts.agy_cfg.is_some() || parts.agy_models.is_some() {
                cat.agy = crate::core::models::build_agy_catalog_from_texts(
                    parts.agy_models.as_deref(),
                    parts.agy_cfg.as_deref(),
                    &[],
                );
            }
            let dsh_models_json = if let Some(cred) = parts.dsh_cred {
                tokio::task::spawn_blocking(move || {
                    crate::core::models::fetch_dsh_models_listing_sync(Some(&cred), None)
                })
                .await
                .ok()
                .flatten()
                .or(parts.dsh_models)
            } else {
                parts.dsh_models
            };
            if dsh_models_json.is_some() || parts.dsh_profile.is_some() {
                cat.dsh = crate::core::models::build_dsh_catalog_from_texts(
                    dsh_models_json.as_deref(),
                    parts.dsh_profile.as_deref(),
                    &[],
                );
            }
            Ok(cat)
        })
    }

    fn fetch_slash_commands(
        &self,
        agent: Option<AgentKind>,
    ) -> BoxFuture<'_, Result<crate::core::slash::SlashCommandsResponse, ApiError>> {
        Box::pin(async move {
            if let Some(a) = agent {
                if a != AgentKind::Codex {
                    return Ok(crate::core::slash::build_catalog(
                        agent,
                        &std::collections::BTreeMap::new(),
                        false,
                    ));
                }
            }
            let script = r#"
for f in "$HOME/.codex/prompts/"*.md; do
  [ -f "$f" ] || continue
  base="${f##*/}"
  stem="${base%.md}"
  case "$stem" in .*|"") continue ;; esac
  printf '===SF_PROMPT:%s===\n' "$stem"
  head -c 4096 "$f"
  printf '\n'
done
for root in "$HOME/.codex/skills" "$HOME/.agents/skills"; do
  for d in "$root/"*; do
    [ -f "$d/SKILL.md" ] || continue
    base="${d##*/}"
    case "$base" in .*|"") continue ;; esac
    printf '===SF_SKILL:%s===\n' "$base"
    head -c 4096 "$d/SKILL.md"
    printf '\n'
  done
done
printf '===SF_SLASH_END===\n'
"#;
            let out = self
                .conduit_pool
                .exec_bytes(
                    ConduitLane::Background,
                    script,
                    None,
                    Duration::from_secs(6),
                )
                .await
                .map_err(|e| {
                    ApiError::new(ErrorCode::Unavailable, format!("ssh slash catalog: {e}"))
                })?
                .into_utf8_lossy();
            if !out.success {
                return Err(ApiError::new(
                    ErrorCode::Unavailable,
                    format!("ssh slash catalog failed (exit {:?})", out.code),
                ));
            }
            let (prompts, skills) = parse_ssh_codex_slash_output(&out.stdout);
            let mut map = std::collections::BTreeMap::new();
            map.insert(
                AgentKind::Codex,
                crate::core::slash::parse_codex_remote_entries(&prompts, &skills),
            );
            Ok(crate::core::slash::build_catalog(agent, &map, false))
        })
    }

    fn list_codex_threads<'a>(
        &'a self,
        query: Option<&'a str>,
        limit: usize,
        include_archived: bool,
    ) -> BoxFuture<'a, Result<Vec<crate::core::codex_history::CodexThreadItem>, ApiError>> {
        let q = query.unwrap_or("").trim().to_string();
        let cap = limit.clamp(1, 100);
        Box::pin(async move {
            let py = r#"import json, os, sqlite3, sys
db = os.path.expanduser("~/.codex/state_5.sqlite")
if not os.path.isfile(db):
    print("[]")
    sys.exit(0)
q = (sys.argv[1] if len(sys.argv) > 1 else "").strip().lower()
cap = int(sys.argv[2]) if len(sys.argv) > 2 else 40
inc_arch = (sys.argv[3] if len(sys.argv) > 3 else "0") == "1"
conn = sqlite3.connect(f"file:{db}?mode=ro", uri=True, timeout=0.3)
cols = {r[1] for r in conn.execute("PRAGMA table_info(threads)")}
if "id" not in cols or "cwd" not in cols:
    print("[]")
    sys.exit(0)
def sel(name, fb): return name if name in cols else fb
order = "COALESCE(NULLIF(updated_at_ms,0), updated_at*1000)" if "updated_at_ms" in cols else ("updated_at" if "updated_at" in cols else "rowid")
fetch_cap = 400 if q else max(80, cap * 3)
sql = f"SELECT id, {sel('title','\"\"')}, {sel('first_user_message','NULL')}, {sel('cwd','\"\"')}, {sel('git_branch','NULL')}, {sel('model','NULL')}, {sel('reasoning_effort','NULL')}, {sel('tokens_used','0')}, {sel('archived','0')}, {sel('created_at','0')}, {sel('updated_at','0')}, {sel('created_at_ms','0')}, {sel('updated_at_ms','0')}, {sel('source','\"\"')}, {sel('rollout_path','NULL')} FROM threads ORDER BY {order} DESC LIMIT {fetch_cap}"
out = []
for row in conn.execute(sql):
    tid, title, first_msg, cwd, branch, model, eff, toks, arch, c_s, u_s, c_ms, u_ms, src, rpath = row
    src_s = str(src or "")
    if '"subagent"' in src_s:
        continue
    is_arch = bool(arch)
    if is_arch and not inc_arch:
        continue
    t_clean = (str(title or "").splitlines()[0].strip()[:160]) if title else ""
    f_clean = (str(first_msg or "").splitlines()[0].strip()[:200]) if first_msg else None
    disp = t_clean or f_clean or tid
    if q:
        hay = " ".join([tid, disp, str(cwd or ""), str(branch or ""), str(f_clean or "")]).lower()
        if q not in hay:
            continue
    created_ms = int(c_ms or 0) or (int(c_s or 0) * 1000)
    updated_ms = int(u_ms or 0) or (int(u_s or 0) * 1000) or created_ms
    out.append({
        "id": tid,
        "title": disp,
        "first_user_message": f_clean,
        "cwd": str(cwd or ""),
        "git_branch": branch or None,
        "model": model or None,
        "reasoning_effort": eff or None,
        "tokens_used": int(toks or 0),
        "archived": is_arch,
        "created_at_ms": created_ms,
        "updated_at_ms": updated_ms,
        "rollout_path": rpath or None,
    })
    if len(out) >= cap:
        break
print(json.dumps(out))
"#;
            let script = format!(
                "{bootstrap}if ! command -v python3 >/dev/null 2>&1; then echo '[]'; exit 0; fi\npython3 -c {py} {q} {cap} {arch}\n",
                bootstrap = REMOTE_PATH_BOOTSTRAP,
                py = shell_single_quote(py),
                q = shell_single_quote(&q),
                cap = cap,
                arch = if include_archived { "1" } else { "0" },
            );
            let out = self
                .conduit_pool
                .exec_bytes(
                    ConduitLane::Background,
                    &script,
                    None,
                    Duration::from_secs(8),
                )
                .await
                .map_err(|e| {
                    ApiError::new(ErrorCode::Unavailable, format!("ssh codex threads: {e}"))
                })?
                .into_utf8_lossy();
            if !out.success {
                return Err(ApiError::new(
                    ErrorCode::Unavailable,
                    format!("ssh codex threads failed: {}", out.stderr.trim()),
                ));
            }
            let items: Vec<crate::core::codex_history::CodexThreadItem> =
                serde_json::from_str(out.stdout.trim()).unwrap_or_default();
            Ok(items)
        })
    }

    fn resume_codex_thread<'a>(
        &'a self,
        host_display_name: &'a str,
        req: &'a crate::core::codex_history::ResumeCodexThreadRequest,
    ) -> BoxFuture<'a, Result<RemoteResumeCodexOutcome, ApiError>> {
        let tid = req.thread_id.trim().to_string();
        let req_cwd = req.cwd.clone();
        let req_sess = req
            .tmux_session
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(starfane_tmux::DEFAULT_DETACHED_SESSION)
            .to_string();
        let req_name = req.name.clone();
        let req_model = req.model.clone();
        let req_effort = req.effort.clone();
        let req_tier = req.service_tier.clone();
        let disp = host_display_name.to_string();
        Box::pin(async move {
            let _permit = self
                .interactive_sem
                .clone()
                .acquire_owned()
                .await
                .map_err(|_| ApiError::internal("ssh interactive semaphore closed"))?;
            let raw_bin = self.agent_bin(AgentKind::Codex).trim();
            let bin = if raw_bin.is_empty() { "codex" } else { raw_bin };
            let eff_clean = req_effort
                .as_deref()
                .and_then(Effort::parse)
                .map(|e| e.for_agent(AgentKind::Codex).to_string());
            let argv = starfane_adapters::build_resume_cmd(&starfane_adapters::ResumeRequest {
                agent: AgentKind::Codex,
                bin: Some(PathBuf::from(bin)),
                resume_id: tid.clone(),
                cwd: req_cwd.clone(),
                model: req_model.clone(),
                effort: eff_clean.clone(),
                bypass_permissions: true,
                service_tier: req_tier.clone(),
                agy_orchestrator: None,
            })
            .map_err(|e| ApiError::bad_request(format!("remote codex resume cmd: {e}")))?;
            let win_label = req_name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty() && !s.chars().any(char::is_control))
                .map(str::to_string)
                .unwrap_or_else(|| format!("codex-{}", tid.chars().take(8).collect::<String>()));
            let quoted_cmd = argv
                .iter()
                .map(|a| shell_single_quote(a))
                .collect::<Vec<_>>()
                .join(" ");
            let cwd_dir = req_cwd
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("");
            let tmux = self.tmux_cmd_prefix();
            let sess_q = shell_single_quote(&req_sess);
            let win_q = shell_single_quote(&win_label);
            let cwd_q = shell_single_quote(cwd_dir);
            let spawn_ms = id::now_ms();
            let script = format!(
                "{bootstrap}{env_sync}DIR={cwd_q}\n[ -n \"$DIR\" ] && [ -d \"$DIR\" ] || DIR=\"$HOME\"\n\
                 sf_sync_tmux_agent_env {sess_q} {tmux}\n\
                 if ! {tmux} has-session -t {sess_q} 2>/dev/null; then\n\
                   {tmux} new-session -d -s {sess_q} -n {win_q} -c \"$DIR\" -e STARFANE_SPAWNED_AT_MS={spawn_ms} -P -F '#{{pane_id}}\t#{{session_name}}:#{{window_index}}.#{{pane_index}}' -- /bin/sh -lc {cmd_q}\n\
                 else\n\
                   {tmux} new-window -t {sess_q} -n {win_q} -c \"$DIR\" -e STARFANE_SPAWNED_AT_MS={spawn_ms} -P -F '#{{pane_id}}\t#{{session_name}}:#{{window_index}}.#{{pane_index}}' -- /bin/sh -lc {cmd_q}\n\
                 fi\n",
                bootstrap = REMOTE_PATH_BOOTSTRAP,
                env_sync = REMOTE_TMUX_AGENT_ENV_SYNC_FN,
                cmd_q = shell_single_quote(&quoted_cmd),
            );
            let out = self
                .conduit_pool
                .exec_bytes(
                    ConduitLane::Interactive,
                    &script,
                    None,
                    self.transport.timeout(),
                )
                .await
                .map_err(|e| {
                    ApiError::new(ErrorCode::Unavailable, format!("ssh codex resume: {e}"))
                })?
                .into_utf8_lossy();
            if !out.success {
                return Err(ApiError::new(
                    ErrorCode::Unavailable,
                    format!("ssh codex resume failed: {}", out.stderr.trim()),
                ));
            }
            let line = out
                .stdout
                .lines()
                .rev()
                .find(|l| !l.trim().is_empty())
                .unwrap_or("");
            let (raw_pane, tmux_target) = line
                .split_once('\t')
                .map(|(p, t)| (p.trim().to_string(), t.trim().to_string()))
                .unwrap_or_else(|| (line.trim().to_string(), line.trim().to_string()));
            if !raw_pane.starts_with('%') {
                return Err(ApiError::new(
                    ErrorCode::Unavailable,
                    format!(
                        "ssh codex resume returned unexpected tmux pane output: {:?}",
                        line
                    ),
                ));
            }
            let local_pane = PaneId::new(raw_pane.clone());
            let qual_pane = qualify_host_pane(&self.host_id, &local_pane);
            let qual_sid = SessionId::new(format!("{}:tmux-{raw_pane}", self.host_id.as_str()));
            let now = id::now_ms();
            let rec = SessionRecord {
                session_id: qual_sid.clone(),
                agent: AgentKind::Codex,
                custom_agent: None,
                pane: Some(qual_pane.clone()),
                pane_resolution: PaneResolution::Env,
                cwd: req_cwd,
                git_root: None,
                model: req_model,
                effort: eff_clean,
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
                confidence: Confidence::Exact,
                tmux_target: Some(tmux_target.clone()),
                tmux_label: Some(win_label),
                discovered_only: true,
                transcript_path: None,
                metrics: None,
                host_id: Some(self.host_id.clone()),
                host_display_name: Some(disp),
                mux_kind: Some("tmux".to_string()),
                resume_id: Some(tid.clone()),
                suspended_at_ms: None,
                recovery: None,
                service_tier: req_tier,
                agy_orchestrator: None,
                rollover_from: None,
                rollover_to: None,
            };
            Ok(RemoteResumeCodexOutcome {
                session: Some(rec),
                response: serde_json::json!({
                    "ok": true,
                    "already_live": false,
                    "woken": false,
                    "session_id": qual_sid,
                    "pane_id": qual_pane,
                    "host_id": self.host_id,
                    "tmux_target": tmux_target,
                    "thread_id": tid,
                }),
            })
        })
    }

    fn codex_doctor(
        &self,
    ) -> BoxFuture<'_, Result<crate::core::codex_history::CodexDoctorResponse, ApiError>> {
        let hid = self.host_id.0.clone();
        Box::pin(async move {
            let script = format!(
                "{bootstrap}printf '===SF_DOC_BIN===\\n'; command -v codex 2>/dev/null || true; \
                 printf '\\n===SF_DOC_HOME===\\n'; printf '%s/.codex/hooks.json' \"$HOME\"; \
                 printf '\\n===SF_DOC_HOOKS===\\n'; [ -f \"$HOME/.codex/hooks.json\" ] && head -c 32768 \"$HOME/.codex/hooks.json\" || true; \
                 printf '\\n===SF_DOC_CFG===\\n'; [ -f \"$HOME/.codex/config.toml\" ] && head -c 65536 \"$HOME/.codex/config.toml\" || true; \
                 printf '\\n===SF_DOC_END===\\n'\n",
                bootstrap = REMOTE_PATH_BOOTSTRAP,
            );
            let out = self
                .conduit_pool
                .exec_bytes(
                    ConduitLane::Background,
                    &script,
                    None,
                    Duration::from_secs(6),
                )
                .await
                .map_err(|e| {
                    ApiError::new(ErrorCode::Unavailable, format!("ssh codex doctor: {e}"))
                })?
                .into_utf8_lossy();
            if !out.success {
                return Err(ApiError::new(
                    ErrorCode::Unavailable,
                    format!("ssh codex doctor failed (exit {:?})", out.code),
                ));
            }
            let extract = |start: &str, end: &str| -> Option<String> {
                let (_, after) = out.stdout.split_once(start)?;
                let body = after
                    .split_once(end)
                    .map(|(a, _)| a)
                    .unwrap_or(after)
                    .trim();
                (!body.is_empty()).then(|| body.to_string())
            };
            let bin = extract("===SF_DOC_BIN===\n", "===SF_DOC_HOME===");
            let hooks_hint =
                extract("===SF_DOC_HOME===\n", "===SF_DOC_HOOKS===").unwrap_or_default();
            let hooks = extract("===SF_DOC_HOOKS===\n", "===SF_DOC_CFG===");
            let cfg = extract("===SF_DOC_CFG===\n", "===SF_DOC_END===");
            Ok(crate::core::codex_history::evaluate_remote_codex_doctor(
                &hid,
                bin.as_deref(),
                hooks.as_deref(),
                cfg.as_deref(),
                &hooks_hint,
            ))
        })
    }

    fn probe_agy_disk_health<'a>(
        &'a self,
        conv_ids: &'a [String],
    ) -> BoxFuture<'a, Result<crate::core::disk_guard::RemoteAgyDiskProbe, ApiError>> {
        let valid_ids: Vec<String> = conv_ids
            .iter()
            .filter(|id| crate::core::disk_guard::is_valid_agy_conv_id(id))
            .cloned()
            .collect();
        Box::pin(async move {
            if valid_ids.is_empty() {
                return Ok(crate::core::disk_guard::RemoteAgyDiskProbe::default());
            }
            let ids_q = valid_ids
                .iter()
                .map(|id| shell_single_quote(id))
                .collect::<Vec<_>>()
                .join(" ");
            let min_bytes = crate::core::disk_guard::MIN_BURN_FILE_BYTES;
            let script = format!(
                r#"{bootstrap}CONV_ROOT="$HOME/.gemini/antigravity-cli/conversations"
BRAIN_ROOT="$HOME/.gemini/antigravity-cli/brain"
_stat_sz_mt() {{
  if stat -f '%z %m' "$1" >/dev/null 2>&1; then
    stat -f '%z %m' "$1"
  else
    stat -c '%s %Y' "$1" 2>/dev/null
  fi
}}
for cid in {ids_q}; do
  _db="$CONV_ROOT/${{cid}}.db"
  if [ -f "$_db" ]; then
    set -- $(_stat_sz_mt "$_db" 2>/dev/null || echo "0 0")
    _tot="${{1:-0}}"
    if [ -f "${{_db}}-wal" ]; then
      set -- $(_stat_sz_mt "${{_db}}-wal" 2>/dev/null || echo "0 0")
      _tot=$(( _tot + ${{1:-0}} ))
    fi
    printf 'DB\t%s\t%s\n' "$cid" "$_tot"
  fi
  _tdir="$BRAIN_ROOT/$cid/.system_generated/tasks"
  if [ -d "$_tdir" ]; then
    for _tf in "$_tdir"/task-*.log; do
      [ -f "$_tf" ] || continue
      set -- $(_stat_sz_mt "$_tf" 2>/dev/null || echo "0 0")
      _sz="${{1:-0}}"
      _mt="${{2:-0}}"
      if [ "$_sz" -ge {min_bytes} ] 2>/dev/null; then
        printf 'TASK\t%s\t%s\t%s\t%s\t%s\n' "$cid" "${{_tf##*/}}" "$_sz" "$_mt" "$_tf"
      fi
    done
  fi
done
"#,
                bootstrap = REMOTE_PATH_BOOTSTRAP,
                ids_q = ids_q,
                min_bytes = min_bytes,
            );
            let out = self
                .conduit_pool
                .exec_bytes(
                    ConduitLane::Background,
                    &script,
                    None,
                    Duration::from_secs(4),
                )
                .await
                .map_err(|e| {
                    ApiError::new(ErrorCode::Unavailable, format!("ssh agy disk probe: {e}"))
                })?
                .into_utf8_lossy();
            if !out.success {
                return Ok(crate::core::disk_guard::RemoteAgyDiskProbe::default());
            }
            Ok(crate::core::disk_guard::parse_remote_agy_disk_probe(
                &out.stdout,
            ))
        })
    }

    fn probe_agent_versions(
        &self,
    ) -> BoxFuture<'_, Result<crate::core::agent_upgrade::RawHostAgentProbe, ApiError>> {
        let overrides = crate::core::agent_upgrade::AgentBinOverrides {
            claude: self.agent_bin(AgentKind::Claude).to_string(),
            codex: self.agent_bin(AgentKind::Codex).to_string(),
            agy: self.agent_bin(AgentKind::Agy).to_string(),
            dsh: self.agent_bin(AgentKind::Dsh).to_string(),
        };
        Box::pin(async move {
            {
                let cb = self.circuit.lock().unwrap_or_else(|p| p.into_inner());
                cb.fast_fail_if_offline(&self.host_id, id::now_ms())?;
            }
            let script = crate::core::agent_upgrade::build_agent_probe_script(&overrides);
            let out = self
                .exec_conduit_idempotent(
                    ConduitLane::Background,
                    &script,
                    None,
                    Duration::from_secs(12),
                )
                .await
                .map_err(|e| {
                    ApiError::new(
                        ErrorCode::Unavailable,
                        format!("ssh agent version probe: {e}"),
                    )
                })?
                .into_utf8_lossy();
            if !out.success {
                return Err(ApiError::new(
                    ErrorCode::Unavailable,
                    format!(
                        "ssh agent version probe failed (exit {:?}): {}",
                        out.code,
                        out.stderr.trim()
                    ),
                ));
            }
            Ok(crate::core::agent_upgrade::parse_agent_probe_output(
                &out.stdout,
            ))
        })
    }

    fn run_agent_upgrade_script<'a>(
        &'a self,
        script: &'a str,
        timeout: Duration,
        on_log: Arc<dyn Fn(&str) + Send + Sync>,
    ) -> BoxFuture<'a, Result<(), ApiError>> {
        let script_owned = script.to_string();
        Box::pin(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            {
                let cb = self.circuit.lock().unwrap_or_else(|p| p.into_inner());
                cb.fast_fail_if_offline(&self.host_id, id::now_ms())?;
            }
            // Isolate long-running upgrades from the shared ControlMaster mux (OpenSSH uses
            // first-match-wins for `-o` flags) so background conduit socket recycles cannot drop
            // an in-progress download with exit 255.
            let mut args = vec![
                "-o".to_string(),
                "ControlMaster=no".to_string(),
                "-o".to_string(),
                "ControlPath=none".to_string(),
                "-o".to_string(),
                "ServerAliveInterval=15".to_string(),
                "-o".to_string(),
                "ServerAliveCountMax=8".to_string(),
            ];
            args.extend(self.transport.build_ssh_base_args());
            args.push(self.transport.target().to_string());
            args.push("--".to_string());
            args.push("/bin/sh -s".to_string());

            let mut cmd = tokio::process::Command::new(self.transport.ssh_bin());
            cmd.args(&args)
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .kill_on_drop(true);
            #[cfg(unix)]
            cmd.process_group(0);

            let mut child = cmd.spawn().map_err(|e| {
                ApiError::new(
                    ErrorCode::Unavailable,
                    format!("spawn ssh agent upgrade: {e}"),
                )
            })?;
            let child_pid = child.id();

            if let Some(mut stdin) = child.stdin.take() {
                if let Err(e) = stdin.write_all(script_owned.as_bytes()).await {
                    crate::core::agent_upgrade::terminate_child_tree(&mut child, child_pid).await;
                    return Err(ApiError::new(
                        ErrorCode::Unavailable,
                        format!("write ssh upgrade script: {e}"),
                    ));
                }
                let _ = stdin.shutdown().await;
            }

            let stdout = child.stdout.take();
            let stderr = child.stderr.take();
            let log_out = Arc::clone(&on_log);
            let out_task = tokio::spawn(async move {
                if let Some(mut r) = stdout {
                    let mut buf = [0u8; 4096];
                    while let Ok(n) = r.read(&mut buf).await {
                        if n == 0 {
                            break;
                        }
                        log_out(&String::from_utf8_lossy(&buf[..n]));
                    }
                }
            });
            let log_err = Arc::clone(&on_log);
            let err_task = tokio::spawn(async move {
                if let Some(mut r) = stderr {
                    let mut buf = [0u8; 4096];
                    while let Ok(n) = r.read(&mut buf).await {
                        if n == 0 {
                            break;
                        }
                        log_err(&String::from_utf8_lossy(&buf[..n]));
                    }
                }
            });

            let status = match tokio::time::timeout(timeout, child.wait()).await {
                Ok(Ok(st)) => st,
                Ok(Err(e)) => {
                    crate::core::agent_upgrade::terminate_child_tree(&mut child, child_pid).await;
                    out_task.abort();
                    err_task.abort();
                    return Err(ApiError::new(
                        ErrorCode::Unavailable,
                        format!("wait ssh upgrade: {e}"),
                    ));
                }
                Err(_) => {
                    crate::core::agent_upgrade::terminate_child_tree(&mut child, child_pid).await;
                    out_task.abort();
                    err_task.abort();
                    return Err(ApiError::new(
                        ErrorCode::Unavailable,
                        format!("ssh agent upgrade timed out after {}s", timeout.as_secs()),
                    ));
                }
            };
            let drain = Duration::from_secs(2);
            if tokio::time::timeout(drain, out_task).await.is_err() {
                log::warn!("ssh agent upgrade stdout drain timed out; continuing");
            }
            if tokio::time::timeout(drain, err_task).await.is_err() {
                log::warn!("ssh agent upgrade stderr drain timed out; continuing");
            }

            if !status.success() {
                return Err(ApiError::new(
                    ErrorCode::Unavailable,
                    format!("ssh agent upgrade failed with exit {:?}", status.code()),
                ));
            }
            Ok(())
        })
    }

    fn compact_agy_conversation<'a>(
        &'a self,
        conv_id: &'a str,
    ) -> BoxFuture<'a, Result<(u64, u64, String), ApiError>> {
        let agy_bin_cfg = self.agent_bin(AgentKind::Agy).trim().to_string();
        let cid = conv_id.trim().to_string();
        Box::pin(async move {
            if !crate::core::disk_guard::is_valid_agy_conv_id(&cid) {
                return Err(ApiError::bad_request("invalid AGY conversation ID"));
            }
            let agy_bin = if agy_bin_cfg.is_empty() {
                "agy".to_string()
            } else {
                agy_bin_cfg
            };
            let agy_q = shell_single_quote(&agy_bin);
            let cid_q = shell_single_quote(&cid);
            let script = format!(
                r#"{bootstrap}set +e
_db="$HOME/.gemini/antigravity-cli/conversations/{cid}.db"
_stat_sz() {{
  if [ ! -f "$1" ]; then echo 0; return; fi
  stat -f '%z' "$1" 2>/dev/null || stat -c '%s' "$1" 2>/dev/null || echo 0
}}
_before=$(( $(_stat_sz "$_db") + $(_stat_sz "${{_db}}-wal") ))
_out=$({agy_q} conversations compact --yes {cid_q} 2>&1)
_rc=$?
_after=$(( $(_stat_sz "$_db") + $(_stat_sz "${{_db}}-wal") ))
printf 'BEFORE=%s\nAFTER=%s\nRC=%s\n===OUT===\n%s\n' "$_before" "$_after" "$_rc" "$_out"
"#,
                bootstrap = REMOTE_PATH_BOOTSTRAP,
                cid = cid,
                agy_q = agy_q,
                cid_q = cid_q,
            );
            let out = self
                .conduit_pool
                .exec_bytes(
                    ConduitLane::Interactive,
                    &script,
                    None,
                    Duration::from_secs(30),
                )
                .await
                .map_err(|e| {
                    ApiError::new(ErrorCode::Unavailable, format!("ssh agy compact: {e}"))
                })?
                .into_utf8_lossy();
            let (meta, body) = out
                .stdout
                .split_once("===OUT===\n")
                .unwrap_or((&out.stdout, ""));
            let mut before = 0u64;
            let mut after = 0u64;
            let mut rc = -1i32;
            for line in meta.lines() {
                if let Some(v) = line.strip_prefix("BEFORE=") {
                    before = v.trim().parse().unwrap_or(0);
                } else if let Some(v) = line.strip_prefix("AFTER=") {
                    after = v.trim().parse().unwrap_or(0);
                } else if let Some(v) = line.strip_prefix("RC=") {
                    rc = v.trim().parse().unwrap_or(-1);
                }
            }
            if rc != 0 {
                return Err(ApiError::new(
                    ErrorCode::Internal,
                    format!(
                        "remote agy conversations compact failed (exit {rc}): {}",
                        body.trim()
                    ),
                ));
            }
            Ok((before, after, body.trim().to_string()))
        })
    }

    fn codex_list_turns<'a>(
        &'a self,
        thread_id: &'a str,
    ) -> BoxFuture<'a, Result<Vec<CodexTurnSummary>, ApiError>> {
        let tid = thread_id.trim().to_string();
        Box::pin(async move {
            if !crate::Core::is_valid_codex_archive_id(&tid) {
                return Err(ApiError::bad_request("invalid codex thread_id"));
            }
            let payload = serde_json::json!({
                "op": "list_turns",
                "threadId": tid,
            });
            let resp = self.run_codex_app_server_rpc(&payload).await?;
            let turns = resp
                .get("turns")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(extract_codex_turn_summary)
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            Ok(turns)
        })
    }

    fn codex_revert_thread<'a>(
        &'a self,
        thread_id: &'a str,
        before_turn_id: &'a str,
    ) -> BoxFuture<'a, Result<(), ApiError>> {
        let tid = thread_id.trim().to_string();
        let btid = before_turn_id.trim().to_string();
        Box::pin(async move {
            if !crate::Core::is_valid_codex_archive_id(&tid)
                || !crate::Core::is_valid_codex_archive_id(&btid)
            {
                return Err(ApiError::bad_request(
                    "invalid codex thread_id or before_turn_id",
                ));
            }
            let payload = serde_json::json!({
                "op": "revert",
                "threadId": tid,
                "beforeTurnId": btid,
            });
            self.run_codex_app_server_rpc(&payload).await?;
            Ok(())
        })
    }

    fn suspend_pane<'a>(
        &'a self,
        _remote_session: &'a SessionId,
        local_pane: &'a PaneId,
        cwd: Option<&'a str>,
        waiter_script: &'a str,
        _allow_fresh: bool,
    ) -> BoxFuture<'a, Result<PaneId, ApiError>> {
        Box::pin(async move {
            if waiter_script.trim().is_empty() {
                return Err(ApiError::bad_request(
                    "suspend waiter script cannot be empty",
                ));
            }
            if is_zellij_pane_id(local_pane.as_str()) {
                let qualified = qualify_host_pane(&self.host_id, local_pane);
                let pane_name = {
                    let ds = self.discovery.lock().unwrap_or_else(|p| p.into_inner());
                    ds.last_sessions
                        .iter()
                        .find(|s| s.pane.as_ref() == Some(&qualified))
                        .and_then(|s| s.tmux_label.clone().or_else(|| s.tmux_target.clone()))
                };
                let req = SuspendPaneReq {
                    pane: local_pane.clone(),
                    cwd: cwd
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string),
                    pane_name,
                    waiter_script: waiter_script.to_string(),
                    resume_argv: zellij_suspend_resume_argv(waiter_script),
                };
                let new_pane = self
                    .run_zellij_blocking(&self.interactive_sem, "suspend", false, move |zj| {
                        zj.suspend_pane(&req)
                    })
                    .await?;
                {
                    let mut ds = self.discovery.lock().unwrap_or_else(|p| p.into_inner());
                    ds.clear_pane_cache(local_pane);
                    if &new_pane != local_pane {
                        ds.clear_pane_cache(&new_pane);
                    }
                }
                return Ok(new_pane);
            }
            validate_tmux_pane_id(local_pane)?;
            let _permit = self
                .interactive_sem
                .clone()
                .acquire_owned()
                .await
                .map_err(|_| ApiError::internal("ssh interactive semaphore closed"))?;
            let effective_waiter = if waiter_script.contains(" 'dsh-session'") {
                self.maybe_rewrite_remote_dsh_waiter(waiter_script).await?
            } else {
                waiter_script.to_string()
            };
            let cwd_opt = cwd
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|d| format!(" -c {}", shell_single_quote(d)))
                .unwrap_or_default();
            let script = format!(
                "{bootstrap}{env_sync}_psess=$({tmux} display-message -p -t {pane} '#{{session_name}}' 2>/dev/null || true)\nsf_sync_tmux_agent_env \"$_psess\" {tmux}\n{tmux} respawn-pane -k -t {pane}{cwd_opt} -- /bin/sh -lc {waiter}\n",
                bootstrap = REMOTE_PATH_BOOTSTRAP,
                env_sync = REMOTE_TMUX_AGENT_ENV_SYNC_FN,
                tmux = self.tmux_cmd_prefix(),
                pane = shell_single_quote(local_pane.as_str()),
                waiter = shell_single_quote(&effective_waiter),
            );
            let out = self
                .conduit_pool
                .exec_bytes(
                    ConduitLane::ControlFast,
                    &script,
                    None,
                    self.transport.timeout(),
                )
                .await
                .map_err(|e| {
                    self.circuit
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .record_failure(id::now_ms(), e.to_string());
                    ApiError::new(ErrorCode::Unavailable, format!("ssh suspend: {e}"))
                })?
                .into_utf8_lossy();

            if !out.success {
                let stderr = out.stderr.trim();
                let lower = stderr.to_ascii_lowercase();
                if out.code != Some(255)
                    && (lower.contains("can't find pane")
                        || lower.contains("no such pane")
                        || lower.contains("no server running"))
                {
                    return Err(ApiError::not_found(format!(
                        "remote pane {local_pane} no longer exists"
                    )));
                }
                return Err(ApiError::new(
                    ErrorCode::Unavailable,
                    format!(
                        "ssh suspend pane failed: {}",
                        if stderr.is_empty() {
                            "unknown error"
                        } else {
                            stderr
                        }
                    ),
                ));
            }
            self.discovery
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clear_pane_cache(local_pane);
            Ok(local_pane.clone())
        })
    }

    fn wake_suspended_pane<'a>(
        &'a self,
        remote_session: &'a SessionId,
        local_pane: &'a PaneId,
    ) -> BoxFuture<'a, Result<PaneId, ApiError>> {
        Box::pin(async move {
            if is_zellij_pane_id(local_pane.as_str()) {
                let req = WakePaneReq {
                    pane: local_pane.clone(),
                    cwd: None,
                    pane_name: None,
                    resume_argv: Vec::new(),
                };
                let woke = self
                    .run_zellij_blocking(&self.interactive_sem, "wake", false, move |zj| {
                        zj.wake_suspended_pane(&req)
                    })
                    .await?;
                self.discovery
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .clear_pane_cache(&woke);
                return Ok(woke);
            }
            self.send_key(remote_session, local_pane, "Enter").await?;
            self.discovery
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clear_pane_cache(local_pane);
            Ok(local_pane.clone())
        })
    }

    fn takeover_suspended_dsh<'a>(
        &'a self,
        cwd: Option<&'a str>,
        window_name: Option<&'a str>,
        resume_argv: &'a [String],
    ) -> BoxFuture<'a, Result<PaneId, ApiError>> {
        let cwd_owned = cwd.map(str::to_string);
        let win_owned = window_name
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.chars().any(char::is_control))
            .unwrap_or("dsh-takeover")
            .to_string();
        let argv_owned = resume_argv.to_vec();
        let dsh_bin_cfg = self.agent_bin(AgentKind::Dsh).trim().to_string();
        Box::pin(async move {
            let _permit = self
                .interactive_sem
                .clone()
                .acquire_owned()
                .await
                .map_err(|_| ApiError::internal("ssh interactive semaphore closed"))?;
            let rel = dsh_bridge_rel_path();
            let dsh_bin_q = shell_single_quote(if dsh_bin_cfg.is_empty() {
                "dsh"
            } else {
                dsh_bin_cfg.as_str()
            });
            let probe = format!(
                r#"{bootstrap}_DSH_BIN=$(command -v {dsh_bin_q} 2>/dev/null || true)
if [ -z "$_DSH_BIN" ] && [ -x "/Applications/DeepSeek Harness.app/Contents/Resources/runtime/cli/bin/dsh" ]; then
  _DSH_BIN="/Applications/DeepSeek Harness.app/Contents/Resources/runtime/cli/bin/dsh"
fi
_NODE_BIN=$(command -v node 2>/dev/null || true)
if [ -z "$_NODE_BIN" ] && [ -n "$_DSH_BIN" ]; then
  _DSH_DIR=$(dirname "$_DSH_BIN")
  for _cand in \
    "$_DSH_DIR/../../primary-runtime/dependencies/node/bin/node" \
    "/Applications/DeepSeek Harness.app/Contents/Resources/runtime/primary-runtime/dependencies/node/bin/node"; do
    if [ -x "$_cand" ]; then
      _NODE_BIN="$_cand"
      break
    fi
  done
fi
printf 'DSH_BIN=%s\nNODE_BIN=%s\nHOME=%s\nREADY=%s\n' "$_DSH_BIN" "$_NODE_BIN" "$HOME" "$([ -f "$HOME/{rel}" ] && echo 1 || echo 0)"
"#,
                bootstrap = REMOTE_PATH_BOOTSTRAP,
                dsh_bin_q = dsh_bin_q,
                rel = rel,
            );
            let pf_out = self
                .exec_conduit_idempotent(
                    ConduitLane::Interactive,
                    &probe,
                    None,
                    self.transport.timeout(),
                )
                .await
                .map_err(|e| ApiError::new(ErrorCode::Unavailable, format!("ssh dsh probe: {e}")))?
                .into_utf8_lossy();
            let mut dsh_bin = String::new();
            let mut node_bin = String::new();
            let mut rhome = String::new();
            let mut ready = false;
            for line in pf_out.stdout.lines() {
                if let Some(v) = line.strip_prefix("DSH_BIN=") {
                    dsh_bin = v.trim().to_string();
                } else if let Some(v) = line.strip_prefix("NODE_BIN=") {
                    node_bin = v.trim().to_string();
                } else if let Some(v) = line.strip_prefix("HOME=") {
                    rhome = v.trim().to_string();
                } else if line.trim() == "READY=1" {
                    ready = true;
                }
            }
            if dsh_bin.is_empty() {
                return Err(ApiError::new(
                    ErrorCode::Unavailable,
                    format!("dsh binary not found on remote host {}", self.host_id),
                ));
            }
            let mut argv = argv_owned;
            if !argv.iter().any(|a| a == "--bin") && argv.len() >= 2 && argv[1] == "dsh-session" {
                argv.insert(2, "--bin".into());
                argv.insert(3, dsh_bin);
            }
            if !node_bin.is_empty() && !rhome.is_empty() {
                let bridge_abs = format!("{}/{}", rhome.trim_end_matches('/'), rel);
                if !ready {
                    self.stage_remote_dsh_bridge(&bridge_abs).await?;
                }
                argv = rewrite_dsh_argv_for_node_bridge(argv, &node_bin, &bridge_abs);
            }
            let quoted_cmd = argv
                .iter()
                .map(|a| shell_single_quote(a))
                .collect::<Vec<_>>()
                .join(" ");
            let cwd_q = shell_single_quote(cwd_owned.as_deref().unwrap_or(""));
            let sess_q = shell_single_quote(starfane_tmux::DEFAULT_DETACHED_SESSION);
            let win_q = shell_single_quote(&win_owned);
            let tmux = self.tmux_cmd_prefix();
            let spawn_ms = id::now_ms();
            let script = format!(
                "{bootstrap}{env_sync}DIR={cwd_q}\n[ -n \"$DIR\" ] && [ -d \"$DIR\" ] || DIR=\"$HOME\"\n\
                 sf_sync_tmux_agent_env {sess_q} {tmux}\n\
                 if ! {tmux} has-session -t {sess_q} 2>/dev/null; then\n\
                   {tmux} new-session -d -s {sess_q} -n {win_q} -c \"$DIR\" -e STARFANE_SPAWNED_AT_MS={spawn_ms} -P -F '#{{pane_id}}' -- /bin/sh -lc {cmd_q}\n\
                 else\n\
                   {tmux} new-window -t {sess_q} -n {win_q} -c \"$DIR\" -e STARFANE_SPAWNED_AT_MS={spawn_ms} -P -F '#{{pane_id}}' -- /bin/sh -lc {cmd_q}\n\
                 fi\n",
                bootstrap = REMOTE_PATH_BOOTSTRAP,
                env_sync = REMOTE_TMUX_AGENT_ENV_SYNC_FN,
                cmd_q = shell_single_quote(&quoted_cmd),
            );
            let out = self
                .conduit_pool
                .exec_bytes(
                    ConduitLane::Interactive,
                    &script,
                    None,
                    self.transport.timeout(),
                )
                .await
                .map_err(|e| {
                    ApiError::new(ErrorCode::Unavailable, format!("ssh dsh takeover: {e}"))
                })?
                .into_utf8_lossy();
            if !out.success {
                return Err(ApiError::new(
                    ErrorCode::Unavailable,
                    format!("ssh dsh takeover failed: {}", out.stderr.trim()),
                ));
            }
            let raw_pane = out
                .stdout
                .lines()
                .rev()
                .find(|l| !l.trim().is_empty())
                .unwrap_or("")
                .trim();
            if !raw_pane.starts_with('%') {
                return Err(ApiError::new(
                    ErrorCode::Unavailable,
                    format!("ssh dsh takeover returned unexpected pane output: {raw_pane:?}"),
                ));
            }
            let pane_id = PaneId::new(raw_pane);
            self.discovery
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clear_pane_cache(&pane_id);
            Ok(pane_id)
        })
    }

    fn respawn_session_in_place<'a>(
        &'a self,
        local_pane: &'a PaneId,
        cwd: Option<&'a str>,
        agent: AgentKind,
        argv: &'a [String],
    ) -> BoxFuture<'a, Result<(), ApiError>> {
        let cwd_owned = cwd.map(str::to_string);
        let argv_owned = argv.to_vec();
        let dsh_bin_cfg = self.agent_bin(AgentKind::Dsh).trim().to_string();
        Box::pin(async move {
            validate_tmux_pane_id(local_pane)?;
            if argv_owned.is_empty() {
                return Err(ApiError::bad_request(
                    "respawn_session_in_place requires non-empty argv",
                ));
            }
            let _permit = self
                .interactive_sem
                .clone()
                .acquire_owned()
                .await
                .map_err(|_| ApiError::internal("ssh interactive semaphore closed"))?;
            let mut argv = argv_owned;
            if agent == AgentKind::Dsh {
                let rel = dsh_bridge_rel_path();
                let probe = build_remote_dsh_probe_script(&dsh_bin_cfg, &rel);
                let pf_out = self
                    .exec_conduit_idempotent(
                        ConduitLane::Interactive,
                        &probe,
                        None,
                        self.transport.timeout(),
                    )
                    .await
                    .map_err(|e| {
                        ApiError::new(ErrorCode::Unavailable, format!("ssh dsh probe: {e}"))
                    })?
                    .into_utf8_lossy();
                let (dsh_bin, node_bin, rhome, ready) =
                    parse_remote_dsh_probe_output(&pf_out.stdout);
                if dsh_bin.is_empty() {
                    return Err(ApiError::new(
                        ErrorCode::Unavailable,
                        format!("dsh binary not found on remote host {}", self.host_id),
                    ));
                }
                if !argv.iter().any(|a| a == "--bin") && argv.len() >= 2 && argv[1] == "dsh-session"
                {
                    argv.insert(2, "--bin".into());
                    argv.insert(3, dsh_bin);
                }
                if !node_bin.is_empty() && !rhome.is_empty() {
                    let bridge_abs = format!("{}/{}", rhome.trim_end_matches('/'), rel);
                    if !ready {
                        self.stage_remote_dsh_bridge(&bridge_abs).await?;
                    }
                    argv = rewrite_dsh_argv_for_node_bridge(argv, &node_bin, &bridge_abs);
                }
            }
            let tmux = self.tmux_cmd_prefix();
            let script =
                build_remote_respawn_pane_script(&tmux, local_pane, cwd_owned.as_deref(), &argv);
            let out = self
                .conduit_pool
                .exec_bytes(
                    ConduitLane::Interactive,
                    &script,
                    None,
                    self.transport.timeout(),
                )
                .await
                .map_err(|e| {
                    ApiError::new(ErrorCode::Unavailable, format!("ssh respawn-pane: {e}"))
                })?
                .into_utf8_lossy();
            if !out.success {
                return Err(ApiError::new(
                    ErrorCode::Unavailable,
                    format!("ssh respawn-pane failed: {}", out.stderr.trim()),
                ));
            }
            let now_hub = id::now_ms();
            let mut remote_spawn_ms = now_hub;
            let mut meta_target = String::new();
            let mut meta_label = String::new();
            for line in out.stdout.lines() {
                if let Some(v) = line.strip_prefix("SPAWN_MS=") {
                    if let Ok(ms) = v.trim().parse::<u64>() {
                        if ms > 0 {
                            remote_spawn_ms = ms;
                        }
                    }
                } else if let Some(v) = line.strip_prefix("PANE_META=") {
                    let cols = starfane_tmux::split_tmux_fields(v.trim_end_matches(['\r', '\n']));
                    if let Some(t) = cols.first() {
                        meta_target = t.trim().to_string();
                    }
                    if let Some(l) = cols.get(1) {
                        meta_label = l.trim().to_string();
                    }
                }
            }
            let mut ds = self.discovery.lock().unwrap_or_else(|p| p.into_inner());
            let prev = ds.spawned_panes.get(local_pane).cloned();
            let git_root = prev.as_ref().and_then(|m| m.git_root.clone());
            let fallback_cwd = prev.as_ref().map(|m| m.cwd.clone()).unwrap_or_default();
            if meta_target.is_empty() {
                meta_target = prev
                    .as_ref()
                    .map(|m| m.tmux_target.clone())
                    .unwrap_or_default();
            }
            if meta_label.is_empty() {
                meta_label = prev
                    .as_ref()
                    .map(|m| m.tmux_label.clone())
                    .unwrap_or_default();
            }
            ds.clear_pane_cache(local_pane);
            ds.pane_first_seen_remote_ms
                .insert(local_pane.clone(), remote_spawn_ms);
            ds.pane_birth_remote_ms
                .insert(local_pane.clone(), remote_spawn_ms);
            ds.pane_agent.insert(local_pane.clone(), agent);
            ds.spawned_panes.insert(
                local_pane.clone(),
                SshSpawnedPaneMeta {
                    remote_spawned_at_ms: remote_spawn_ms,
                    hub_spawned_at_ms: now_hub,
                    agent,
                    cwd: cwd_owned.unwrap_or(fallback_cwd),
                    git_root,
                    tmux_target: meta_target,
                    tmux_label: meta_label,
                    model: None,
                    effort: None,
                    service_tier: None,
                    agy_orchestrator: None,
                },
            );
            Ok(())
        })
    }

    fn spawn_resumed_window<'a>(
        &'a self,
        tmux_session: &'a str,
        window_name: &'a str,
        cwd: Option<&'a str>,
        agent: AgentKind,
        resume_argv: &'a [String],
    ) -> BoxFuture<'a, Result<(PaneId, String, String), ApiError>> {
        let sess_owned = tmux_session.to_string();
        let win_owned = window_name.to_string();
        let cwd_owned = cwd.map(str::to_string);
        let argv_owned = resume_argv.to_vec();
        let dsh_bin_cfg = self.agent_bin(AgentKind::Dsh).trim().to_string();
        Box::pin(async move {
            if argv_owned.is_empty() {
                return Err(ApiError::bad_request(
                    "spawn_resumed_window requires non-empty resume_argv",
                ));
            }
            let _permit = self
                .interactive_sem
                .clone()
                .acquire_owned()
                .await
                .map_err(|_| ApiError::internal("ssh interactive semaphore closed"))?;
            let mut argv = argv_owned;
            if agent == AgentKind::Dsh {
                let rel = dsh_bridge_rel_path();
                let probe = build_remote_dsh_probe_script(&dsh_bin_cfg, &rel);
                let pf_out = self
                    .exec_conduit_idempotent(
                        ConduitLane::Interactive,
                        &probe,
                        None,
                        self.transport.timeout(),
                    )
                    .await
                    .map_err(|e| {
                        ApiError::new(ErrorCode::Unavailable, format!("ssh dsh probe: {e}"))
                    })?
                    .into_utf8_lossy();
                let (dsh_bin, node_bin, rhome, ready) =
                    parse_remote_dsh_probe_output(&pf_out.stdout);
                if dsh_bin.is_empty() {
                    return Err(ApiError::new(
                        ErrorCode::Unavailable,
                        format!("dsh binary not found on remote host {}", self.host_id),
                    ));
                }
                if !argv.iter().any(|a| a == "--bin") && argv.len() >= 2 && argv[1] == "dsh-session"
                {
                    argv.insert(2, "--bin".into());
                    argv.insert(3, dsh_bin);
                }
                if !node_bin.is_empty() && !rhome.is_empty() {
                    let bridge_abs = format!("{}/{}", rhome.trim_end_matches('/'), rel);
                    if !ready {
                        self.stage_remote_dsh_bridge(&bridge_abs).await?;
                    }
                    argv = rewrite_dsh_argv_for_node_bridge(argv, &node_bin, &bridge_abs);
                }
            }
            let tmux = self.tmux_cmd_prefix();
            let script = build_remote_spawn_resumed_window_script(
                &tmux,
                &sess_owned,
                &win_owned,
                cwd_owned.as_deref(),
                &argv,
            );
            let out = self
                .conduit_pool
                .exec_bytes(
                    ConduitLane::Interactive,
                    &script,
                    None,
                    self.transport.timeout(),
                )
                .await
                .map_err(|e| {
                    ApiError::new(
                        ErrorCode::Unavailable,
                        format!("ssh spawn_resumed_window: {e}"),
                    )
                })?
                .into_utf8_lossy();
            if !out.success {
                return Err(ApiError::new(
                    ErrorCode::Unavailable,
                    format!("ssh spawn_resumed_window failed: {}", out.stderr.trim()),
                ));
            }
            let now_hub = id::now_ms();
            let (remote_spawn_ms, pane_id, tmux_target, tmux_label) =
                parse_remote_spawn_out(&out.stdout, now_hub)?;
            let mut ds = self.discovery.lock().unwrap_or_else(|p| p.into_inner());
            ds.clear_pane_cache(&pane_id);
            ds.pane_first_seen_remote_ms
                .insert(pane_id.clone(), remote_spawn_ms);
            ds.pane_birth_remote_ms
                .insert(pane_id.clone(), remote_spawn_ms);
            ds.pane_agent.insert(pane_id.clone(), agent);
            ds.spawned_panes.insert(
                pane_id.clone(),
                SshSpawnedPaneMeta {
                    remote_spawned_at_ms: remote_spawn_ms,
                    hub_spawned_at_ms: now_hub,
                    agent,
                    cwd: cwd_owned.unwrap_or_default(),
                    git_root: None,
                    tmux_target: tmux_target.clone(),
                    tmux_label: tmux_label.clone(),
                    model: None,
                    effort: None,
                    service_tier: None,
                    agy_orchestrator: None,
                },
            );
            Ok((pane_id, tmux_target, tmux_label))
        })
    }

    fn send_key<'a>(
        &'a self,
        remote_session: &'a SessionId,
        local_pane: &'a PaneId,
        key: &'a str,
    ) -> BoxFuture<'a, Result<(), ApiError>> {
        let keys_owned = vec![key.to_string()];
        Box::pin(async move {
            self.send_keys_and_text(remote_session, local_pane, &keys_owned, None, false)
                .await
        })
    }

    fn send_keys_and_text<'a>(
        &'a self,
        _remote_session: &'a SessionId,
        local_pane: &'a PaneId,
        keys: &'a [String],
        text: Option<&'a str>,
        submit_text: bool,
    ) -> BoxFuture<'a, Result<(), ApiError>> {
        let keys_owned = keys.to_vec();
        let text_owned = text
            .map(|raw| raw.replace('\r', ""))
            .filter(|t| !t.is_empty());
        Box::pin(async move {
            if keys_owned.len() > 16 {
                return Err(ApiError::bad_request(format!(
                    "too many interactive keys in batch ({}); max is 16",
                    keys_owned.len()
                )));
            }
            if keys_owned.is_empty() && text_owned.is_none() {
                return Err(ApiError::bad_request(
                    "interactive key request requires at least one key or non-empty text",
                ));
            }
            for k in &keys_owned {
                validate_interactive_key(k).map_err(|e| ApiError::bad_request(e.to_string()))?;
            }
            if let Some(ref t) = text_owned {
                validate_interactive_text(t).map_err(|e| ApiError::bad_request(e.to_string()))?;
                if t.chars().count() > 2000 {
                    return Err(ApiError::bad_request(
                        "interactive Write-in text exceeds 2000 chars",
                    ));
                }
            }
            if is_zellij_pane_id(local_pane.as_str()) {
                let pane = local_pane.clone();
                let keys_for_zj = keys_owned;
                let text_for_zj = text_owned;
                self.run_zellij_blocking(&self.interactive_sem, "send_key", false, move |zj| {
                    for (idx, k) in keys_for_zj.iter().enumerate() {
                        zj.send_key(&pane, k)?;
                        if idx + 1 < keys_for_zj.len() {
                            std::thread::sleep(Duration::from_millis(35));
                        }
                    }
                    if let Some(ref t) = text_for_zj {
                        if !keys_for_zj.is_empty() {
                            std::thread::sleep(Duration::from_millis(90));
                        }
                        zj.paste_interactive_text(&pane, t)?;
                        if submit_text {
                            std::thread::sleep(Duration::from_millis(120));
                            zj.submit_enter(&pane)?;
                        }
                    }
                    Ok(())
                })
                .await?;
                self.discovery
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .tail_cache
                    .remove(local_pane);
                return Ok(());
            }
            validate_tmux_pane_id(local_pane)?;
            let mut key_cmds = String::new();
            for (idx, k) in keys_owned.iter().enumerate() {
                let tmux_key = validate_interactive_key(k)
                    .map_err(|e| ApiError::bad_request(e.to_string()))?;
                let send_args = if tmux_key.len() == 1 {
                    format!("-l {}", shell_single_quote(tmux_key))
                } else {
                    shell_single_quote(tmux_key)
                };
                key_cmds.push_str(&format!(
                    "SEND_ERR=$({tmux} send-keys -t \"$PANE\" {send_args} </dev/null 2>&1)\nif [ $? -ne 0 ]; then\n  printf 'STATUS:ERR:%s\\n' \"$SEND_ERR\"\n  exit 0\nfi\n",
                    tmux = self.tmux_cmd_prefix(),
                ));
                if idx + 1 < keys_owned.len() {
                    key_cmds.push_str("sleep 0.035 </dev/null 2>/dev/null || true\n");
                }
            }
            if let Some(ref _t) = text_owned {
                if !keys_owned.is_empty() {
                    key_cmds.push_str("sleep 0.090 </dev/null 2>/dev/null || true\n");
                }
                let tmux = self.tmux_cmd_prefix();
                key_cmds.push_str(&format!(
                    r##"BUF="sf_k_$$_$(date +%s)"
LOAD_ERR=$({tmux} load-buffer -b "$BUF" - 2>&1)
if [ $? -ne 0 ]; then
  printf 'STATUS:ERR:load-buffer: %s\n' "$LOAD_ERR"
  exit 0
fi
PASTE_ERR=$({tmux} paste-buffer -d -p -b "$BUF" -t "$PANE" </dev/null 2>&1)
if [ $? -ne 0 ]; then
  {tmux} delete-buffer -b "$BUF" </dev/null 2>/dev/null || true
  printf 'STATUS:ERR:%s\n' "$PASTE_ERR"
  exit 0
fi
"##,
                    tmux = tmux,
                ));
                if submit_text {
                    key_cmds.push_str(&format!(
                        "sleep 0.120 </dev/null 2>/dev/null || true\nSEND_ERR=$({tmux} send-keys -t \"$PANE\" C-m </dev/null 2>&1)\nif [ $? -ne 0 ]; then\n  printf 'STATUS:ERR:%s\\n' \"$SEND_ERR\"\n  exit 0\nfi\n",
                        tmux = self.tmux_cmd_prefix(),
                    ));
                }
            }

            let _permit = self
                .interactive_sem
                .clone()
                .acquire_owned()
                .await
                .map_err(|_| ApiError::internal("ssh interactive semaphore closed"))?;

            let tmux_cmd = self.tmux_cmd_prefix();
            let pane_q = shell_single_quote(local_pane.as_str());
            // Single RTT over persistent `ConduitLane::Interactive` (NEVER auto-retried
            // on exit 255 / transport failure so a keystroke/paste is never double-sent).
            let script = format!(
                r##"{bootstrap}
SF_TAB=$(printf '\t')
SF_US=$(printf '\037')
PANE={pane_q}
META=$({tmux} display-message -p -t "$PANE" "#{{pane_dead}}${{SF_TAB}}#{{pane_in_mode}}${{SF_TAB}}#{{pane_mode}}" </dev/null 2>&1)
if [ $? -ne 0 ]; then
  printf 'STATUS:MISSING:%s\n' "$META"
  exit 0
fi
META_US=$(printf '%s\n' "$META" | LC_ALL=C tr '\t' '\037')
IFS="$SF_US" read -r P_DEAD P_INMODE P_MODE <<__SF_KM_EOF__
$META_US
__SF_KM_EOF__
if [ "$P_DEAD" = "1" ]; then
  printf 'STATUS:DEAD\n'
  exit 0
fi
if [ "$P_INMODE" = "1" ]; then
  case "$P_MODE" in
    ""|"copy-mode"|"view-mode")
      {tmux} send-keys -t "$PANE" -X cancel </dev/null 2>/dev/null || true
      sleep 0.03 </dev/null 2>/dev/null || true
      P_INMODE=$({tmux} display-message -p -t "$PANE" '#{{pane_in_mode}}' </dev/null 2>/dev/null || printf '1')
      if [ "$P_INMODE" = "1" ]; then
        printf 'STATUS:MODE:%s\n' "$P_MODE"
        exit 0
      fi
      ;;
    *)
      printf 'STATUS:MODE:%s\n' "$P_MODE"
      exit 0
      ;;
  esac
fi
{key_cmds}
printf 'STATUS:OK\n'
"##,
                bootstrap = REMOTE_PATH_BOOTSTRAP,
                pane_q = pane_q,
                tmux = tmux_cmd,
                key_cmds = key_cmds,
            );

            let out = self
                .conduit_pool
                .exec_bytes(
                    ConduitLane::ControlFast,
                    &script,
                    text_owned.as_deref().map(str::as_bytes),
                    self.transport.timeout(),
                )
                .await
                .map_err(|e| {
                    self.circuit
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .record_failure(id::now_ms(), e.to_string());
                    ApiError::new(ErrorCode::Unavailable, format!("ssh send_key: {e}"))
                })?
                .into_utf8_lossy();

            if !out.success {
                let msg = format!(
                    "ssh {} send_key failed (exit {:?}): {}",
                    self.host_id,
                    out.code,
                    out.stderr.trim()
                );
                if out.code == Some(255) {
                    self.circuit
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .record_failure(id::now_ms(), msg.clone());
                }
                return Err(ApiError::new(ErrorCode::Unavailable, msg));
            }

            self.circuit
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .record_success();

            let status_line = out
                .stdout
                .lines()
                .find(|l| l.starts_with("STATUS:"))
                .unwrap_or("");
            if status_line == "STATUS:OK" {
                self.discovery
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .tail_cache
                    .remove(local_pane);
                Ok(())
            } else if let Some(msg) = status_line.strip_prefix("STATUS:MISSING:") {
                Err(ApiError::new(
                    ErrorCode::Unavailable,
                    format!(
                        "ssh {} pane {} not found: {}",
                        self.host_id,
                        local_pane,
                        msg.trim()
                    ),
                ))
            } else if status_line == "STATUS:DEAD" {
                Err(ApiError::new(
                    ErrorCode::Unavailable,
                    format!("ssh {} pane {} is dead", self.host_id, local_pane),
                ))
            } else if let Some(mode) = status_line.strip_prefix("STATUS:MODE:") {
                Err(ApiError::new(
                    ErrorCode::Unavailable,
                    format!(
                        "ssh {} pane {} is in mode {}",
                        self.host_id,
                        local_pane,
                        mode.trim()
                    ),
                ))
            } else if let Some(msg) = status_line.strip_prefix("STATUS:ERR:") {
                Err(ApiError::new(
                    ErrorCode::Unavailable,
                    format!("ssh {} send-keys failed: {}", self.host_id, msg.trim()),
                ))
            } else {
                Err(ApiError::new(
                    ErrorCode::Unavailable,
                    format!(
                        "ssh {} unexpected send_key output: {:?}",
                        self.host_id,
                        out.stdout.trim()
                    ),
                ))
            }
        })
    }

    fn fetch_quota<'a>(
        &'a self,
        agent: AgentKind,
    ) -> BoxFuture<'a, Result<crate::core::quota::AgentQuotaReport, ApiError>> {
        Box::pin(async move {
            use crate::core::quota::{error_report, not_implemented_report};

            let host = self.host_id.as_str();
            let raw_bin = self.agent_bin(agent).trim().to_string();
            let Some((script, timeout, bin_label)) = build_remote_quota_script(agent, &raw_bin)
            else {
                return Ok(not_implemented_report(agent, host));
            };
            let err_source = remote_quota_err_source("ssh", agent);
            {
                let cb = self.circuit.lock().unwrap_or_else(|p| p.into_inner());
                if let Err(err) = cb.fast_fail_if_offline(&self.host_id, id::now_ms()) {
                    return Ok(error_report(agent, host, &err_source, err.message, None));
                }
            }

            let started = Instant::now();
            let _permit = self
                .io_sem
                .clone()
                .acquire_owned()
                .await
                .map_err(|_| ApiError::internal("ssh semaphore closed"))?;

            let transport = self.transport.clone();
            let raw_res = tokio::task::spawn_blocking(move || {
                transport.run_shell_bytes(&script, None, timeout)
            })
            .await
            .map_err(|e| ApiError::internal(format!("ssh quota join: {e}")))?;

            let elapsed_ms = started.elapsed().as_millis() as u64;
            let out = match raw_res {
                Ok(o) => o.into_utf8_lossy(),
                Err(e) => {
                    let msg = format!("ssh {host} {} 额度查询失败：{e}", agent.as_str());
                    self.circuit
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .record_failure(id::now_ms(), msg.clone());
                    return Ok(error_report(
                        agent,
                        host,
                        &err_source,
                        msg,
                        Some(elapsed_ms),
                    ));
                }
            };
            if out.code == Some(255) {
                let msg = format!(
                    "ssh {host} {} 额度查询连接中断（exit 255）：{}",
                    agent.as_str(),
                    out.stderr.trim()
                );
                self.circuit
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .record_failure(id::now_ms(), msg.clone());
                return Ok(error_report(
                    agent,
                    host,
                    &err_source,
                    msg,
                    Some(elapsed_ms),
                ));
            }
            self.circuit
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .record_success();

            Ok(
                parse_remote_quota_script_output(agent, &bin_label, host, "ssh", &out, elapsed_ms)
                    .await,
            )
        })
    }

    fn consume_quota_reset_credit<'a>(
        &'a self,
        agent: AgentKind,
        credit_id: Option<String>,
        idempotency_key: String,
    ) -> BoxFuture<'a, Result<crate::core::quota::QuotaResetCreditOutcomeResponse, ApiError>> {
        Box::pin(async move {
            use crate::core::quota::{
                build_codex_consume_rpc_step1, extract_delimited_section,
                finalize_codex_reset_credit_output, CODEX_CONSUME_FOLLOWUP_RPC_REQUESTS,
            };

            if agent != AgentKind::Codex {
                return Err(ApiError::bad_request(
                    "quota reset credits are only supported for codex",
                ));
            }
            let host = self.host_id.as_str();
            {
                let cb = self.circuit.lock().unwrap_or_else(|p| p.into_inner());
                cb.fast_fail_if_offline(&self.host_id, id::now_ms())?;
            }

            let started = Instant::now();
            let _permit = self
                .io_sem
                .clone()
                .acquire_owned()
                .await
                .map_err(|_| ApiError::internal("ssh semaphore closed"))?;

            let raw_bin = self.agent_bin(AgentKind::Codex).trim();
            let bin = if raw_bin.is_empty() { "codex" } else { raw_bin };
            let bin_q = shell_single_quote(bin);
            let step1 = build_codex_consume_rpc_step1(credit_id.as_deref(), &idempotency_key);
            let step1_py = serde_json::to_string(&step1).unwrap_or_default();
            let step2_py =
                serde_json::to_string(CODEX_CONSUME_FOLLOWUP_RPC_REQUESTS).unwrap_or_default();
            let script = format!(
                concat!(
                    "_sfq=$(mktemp -d \"${{TMPDIR:-/tmp}}/sfrc.XXXXXX\") || exit 1\n",
                    "trap 'rm -rf \"$_sfq\"' EXIT INT TERM\n",
                    "cat <<'__SFQ_EOF__' > \"$_sfq/run.sh\"\n",
                    "set +e\n",
                    "{bootstrap}",
                    "_bin=\"${{_SFQ_BIN:-codex}}\"\n",
                    "if [ ! -x \"$_bin\" ] && ! command -v \"$_bin\" >/dev/null 2>&1; then\n",
                    "  printf '__SF_QUOTA_NOT_FOUND__\\n%s\\n' \"$_bin\"\n",
                    "  exit 0\n",
                    "fi\n",
                    "if ! command -v python3 >/dev/null 2>&1; then\n",
                    "  printf '__SF_NO_PY__\\n'\n",
                    "  exit 0\n",
                    "fi\n",
                    "python3 - \"$_bin\" \"$_SFQ_DIR\" <<'__SFPY_EOF__'\n",
                    "import json, os, select, subprocess, sys, time\n",
                    "cbin, d = sys.argv[1], sys.argv[2]\n",
                    "step1 = {step1_py}\n",
                    "step2 = {step2_py}\n",
                    "p = subprocess.Popen([cbin, 'app-server', '--stdio'], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, bufsize=1)\n",
                    "p.stdin.write(step1)\n",
                    "p.stdin.flush()\n",
                    "seen, lines, post_dl, sent2 = set(), [], None, False\n",
                    "dl = time.time() + 14.0\n",
                    "while time.time() < dl:\n",
                    "    if post_dl is not None and time.time() >= post_dl:\n",
                    "        break\n",
                    "    r, _, _ = select.select([p.stdout], [], [], 0.15)\n",
                    "    if not r:\n",
                    "        if p.poll() is not None:\n",
                    "            break\n",
                    "        continue\n",
                    "    ln = p.stdout.readline()\n",
                    "    if not ln:\n",
                    "        break\n",
                    "    st = ln.strip()\n",
                    "    if st:\n",
                    "        lines.append(st)\n",
                    "        try:\n",
                    "            o = json.loads(st)\n",
                    "            oid = o.get('id')\n",
                    "            if oid is not None:\n",
                    "                seen.add(oid)\n",
                    "                if oid == 1 and 'error' in o:\n",
                    "                    break\n",
                    "                if oid == 2:\n",
                    "                    if 'error' in o:\n",
                    "                        break\n",
                    "                    if not sent2:\n",
                    "                        sent2 = True\n",
                    "                        p.stdin.write(step2)\n",
                    "                        p.stdin.flush()\n",
                    "                        post_dl = time.time() + 3.5\n",
                    "                if 2 in seen and 3 in seen and 4 in seen and 5 in seen:\n",
                    "                    break\n",
                    "                if 2 in seen and 3 in seen and 4 in seen:\n",
                    "                    post_dl = min(post_dl or (time.time() + 0.5), time.time() + 0.5)\n",
                    "        except Exception:\n",
                    "            pass\n",
                    "try:\n",
                    "    p.terminate()\n",
                    "    _, err = p.communicate(timeout=2)\n",
                    "except Exception:\n",
                    "    p.kill()\n",
                    "    _, err = p.communicate()\n",
                    "open(os.path.join(d, 'c.out'), 'w').write('\\n'.join(lines))\n",
                    "open(os.path.join(d, 'c.err'), 'w').write(err or '')\n",
                    "open(os.path.join(d, 'c.rc'), 'w').write(str(p.returncode if p.returncode is not None else 0))\n",
                    "__SFPY_EOF__\n",
                    "printf '__SF_QUOTA_EXIT_BEGIN__\\n'\n",
                    "cat \"$_SFQ_DIR/c.rc\" 2>/dev/null || true\n",
                    "printf '\\n__SF_QUOTA_EXIT_END__\\n__SF_QUOTA_CODEX_BEGIN__\\n'\n",
                    "cat \"$_SFQ_DIR/c.out\" 2>/dev/null || true\n",
                    "printf '\\n__SF_QUOTA_CODEX_END__\\n__SF_QUOTA_STDERR_BEGIN__\\n'\n",
                    "cat \"$_SFQ_DIR/c.err\" 2>/dev/null || true\n",
                    "printf '\\n__SF_QUOTA_STDERR_END__\\n'\n",
                    "__SFQ_EOF__\n",
                    "export _SFQ_DIR=\"$_sfq\"\n",
                    "export _SFQ_BIN={bin_q}\n",
                    "if command -v zsh >/dev/null 2>&1; then\n",
                    "  zsh -lic 'sh \"$_SFQ_DIR/run.sh\"' </dev/null 2>/dev/null\n",
                    "elif command -v bash >/dev/null 2>&1; then\n",
                    "  bash -lc 'sh \"$_SFQ_DIR/run.sh\"' </dev/null 2>/dev/null\n",
                    "else\n",
                    "  sh \"$_sfq/run.sh\" </dev/null\n",
                    "fi\n",
                ),
                bootstrap = REMOTE_PATH_BOOTSTRAP,
                step1_py = step1_py,
                step2_py = step2_py,
                bin_q = bin_q,
            );

            // NON-idempotent SSH execution: never auto-retry a reset-credit consume command.
            let transport = self.transport.clone();
            let raw_res = tokio::task::spawn_blocking(move || {
                transport.run_shell_bytes(&script, None, Duration::from_secs(20))
            })
            .await
            .map_err(|e| ApiError::internal(format!("ssh codex reset-credit join: {e}")))?;
            let elapsed_ms = started.elapsed().as_millis() as u64;
            let out = raw_res
                .map_err(|e| {
                    ApiError::new(
                        ErrorCode::Unavailable,
                        format!("ssh {host} 使用 codex 重置券失败：{e}"),
                    )
                })?
                .into_utf8_lossy();
            if out.code == Some(255) {
                let msg = format!(
                    "ssh {host} 使用 codex 重置券连接中断（exit 255）：{}",
                    out.stderr.trim()
                );
                self.circuit
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .record_failure(id::now_ms(), msg.clone());
                return Err(ApiError::new(ErrorCode::Unavailable, msg));
            }
            self.circuit
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .record_success();

            if out.stdout.contains("__SF_QUOTA_NOT_FOUND__") {
                return Err(ApiError::bad_request(format!(
                    "远程主机 {host} 未找到 codex 可执行文件（{bin}）"
                )));
            }
            if out.stdout.contains("__SF_NO_PY__") {
                return Err(ApiError::bad_request(format!(
                    "远程主机 {host} 缺少 python3，无法通过 stdio app-server 使用重置券"
                )));
            }
            let codex_stdout = extract_delimited_section(
                &out.stdout,
                "__SF_QUOTA_CODEX_BEGIN__",
                "__SF_QUOTA_CODEX_END__",
            )
            .unwrap_or(&out.stdout);
            let codex_stderr = extract_delimited_section(
                &out.stdout,
                "__SF_QUOTA_STDERR_BEGIN__",
                "__SF_QUOTA_STDERR_END__",
            )
            .unwrap_or(&out.stderr);
            let codex_exit = extract_delimited_section(
                &out.stdout,
                "__SF_QUOTA_EXIT_BEGIN__",
                "__SF_QUOTA_EXIT_END__",
            )
            .and_then(|s| s.trim().parse::<i32>().ok())
            .or(out.code);

            finalize_codex_reset_credit_output(
                codex_stdout,
                codex_stderr,
                codex_exit,
                host,
                "ssh_codex_app_server",
                credit_id.as_deref(),
                &idempotency_key,
                elapsed_ms,
            )
        })
    }

    fn is_pane_user_watching<'a>(
        &'a self,
        local_pane: &'a PaneId,
        inactive_secs: u64,
    ) -> BoxFuture<'a, bool> {
        Box::pin(async move {
            if is_zellij_pane_id(local_pane.as_str()) {
                if !self.zellij_enabled {
                    return true;
                }
                let pane_target = local_pane.clone();
                let res = self
                    .run_zellij_blocking(&self.io_sem, "watch_probe", true, move |zj| {
                        let panes = zj.list_panes()?;
                        let Some(pane) = panes.into_iter().find(|p| p.pane_id == pane_target)
                        else {
                            return Ok(true);
                        };
                        let clients = zj.list_clients()?;
                        Ok(is_user_watching(
                            &pane,
                            &clients,
                            id::now_ms() / 1_000,
                            inactive_secs,
                        ))
                    })
                    .await;
                return res.unwrap_or(true);
            }
            if validate_tmux_pane_id(local_pane).is_err() {
                return true;
            }
            {
                let cb = self.circuit.lock().unwrap_or_else(|p| p.into_inner());
                if cb
                    .fast_fail_if_offline(&self.host_id, id::now_ms())
                    .is_err()
                {
                    return true;
                }
            }
            let Ok(_permit) = self.io_sem.clone().acquire_owned().await else {
                return true;
            };
            let pane_fmt = shell_single_quote(starfane_tmux::PANE_FORMAT);
            let client_fmt = shell_single_quote(starfane_tmux::CLIENT_FORMAT);
            let script = format!(
                concat!(
                    "{bootstrap}",
                    "printf '__SF_WATCH_NOW_BEGIN__\\n'\n",
                    "date +%s\n",
                    "printf '__SF_WATCH_NOW_END__\\n'\n",
                    "printf '__SF_WATCH_PANE_BEGIN__\\n'\n",
                    "{tmux} list-panes -a -F {pane_fmt} 2>/dev/null\n",
                    "PANE_RC=$?\n",
                    "printf '__SF_WATCH_PANE_END__\\n'\n",
                    "printf '__SF_WATCH_PANE_RC__%d\\n' \"$PANE_RC\"\n",
                    "printf '__SF_WATCH_CLIENTS_BEGIN__\\n'\n",
                    "{tmux} list-clients -F {client_fmt} 2>/dev/null\n",
                    "CLIENTS_RC=$?\n",
                    "printf '__SF_WATCH_CLIENTS_END__\\n'\n",
                    "printf '__SF_WATCH_CLIENTS_RC__%d\\n' \"$CLIENTS_RC\"\n",
                ),
                bootstrap = REMOTE_PATH_BOOTSTRAP,
                tmux = self.tmux_cmd_prefix(),
                pane_fmt = pane_fmt,
                client_fmt = client_fmt,
            );
            let out = match self
                .exec_conduit_idempotent(
                    ConduitLane::Background,
                    &script,
                    None,
                    self.transport.timeout(),
                )
                .await
            {
                Ok(o) => o.into_utf8_lossy(),
                Err(e) => {
                    log::debug!(
                        "ssh {} is_pane_user_watching({local_pane}) conduit error (fail-closed): {e}",
                        self.host_id
                    );
                    return true;
                }
            };
            if !out.success {
                log::debug!(
                    "ssh {} is_pane_user_watching({local_pane}) exit={:?} (fail-closed)",
                    self.host_id,
                    out.code
                );
                return true;
            }
            parse_ssh_watch_probe(&out.stdout, local_pane, inactive_secs)
        })
    }

    fn auto_restore_on_reboot(&self) -> bool {
        self.auto_restore_on_reboot
    }

    fn capture_backup_snapshot<'a>(
        &'a self,
        hints: &'a HashMap<PaneId, PaneAgentHint>,
        exclude: &'a [String],
        now_ms: u64,
    ) -> BoxFuture<'a, Result<TmuxBackupSnapshot, ApiError>> {
        let mut local_hints: HashMap<PaneId, PaneAgentHint> = HashMap::with_capacity(hints.len());
        for (pane, hint) in hints {
            let (prefix, local) = split_host_prefix(pane.as_str());
            if let Some(p_host) = prefix {
                if p_host != self.host_id.as_str() {
                    continue;
                }
            }
            if !local.is_empty() {
                local_hints.insert(PaneId::new(local), hint.clone());
            }
        }
        let exclude_owned = exclude.to_vec();
        Box::pin(async move {
            {
                let cb = self.circuit.lock().unwrap_or_else(|p| p.into_inner());
                cb.fast_fail_if_offline(&self.host_id, id::now_ms())?;
            }
            let _permit = self
                .io_sem
                .clone()
                .acquire_owned()
                .await
                .map_err(|_| ApiError::internal("ssh semaphore closed"))?;

            let tmux = self.tmux.clone();
            let zellij = self.zellij.clone();
            let zellij_enabled = self.zellij_enabled;
            let host_id = self.host_id.clone();

            let res =
                tokio::task::spawn_blocking(move || -> Result<TmuxBackupSnapshot, TmuxError> {
                    let tmux_res = (|| -> Result<_, TmuxError> {
                        let windows = tmux.list_windows()?;
                        let panes = tmux.list_panes()?;
                        let clients = tmux.list_clients()?;
                        Ok((windows, panes, clients))
                    })();
                    let (windows, panes, clients, tmux_ok) = match tmux_res {
                        Ok((w, p, c)) => (w, p, c, true),
                        Err(e) if zellij_enabled && !is_ssh_transport_tmux_error(&e) => {
                            log::warn!(
                                "ssh {} tmux backup capture skipped (zellij enabled): {e}",
                                host_id
                            );
                            (Vec::new(), Vec::new(), Vec::new(), false)
                        }
                        Err(e) => return Err(e),
                    };

                    let mut snap = build_snapshot(
                        &windows,
                        &panes,
                        &clients,
                        &local_hints,
                        &exclude_owned,
                        now_ms,
                    );
                    if zellij_enabled {
                        match capture_zellij_backup_sessions(&zellij, &local_hints) {
                            Ok(mut zj_sessions) => {
                                if !exclude_owned.is_empty() {
                                    let exclude_set: HashSet<&str> = exclude_owned
                                        .iter()
                                        .map(|s| s.trim())
                                        .filter(|s| !s.is_empty())
                                        .collect();
                                    zj_sessions.retain(|s| !exclude_set.contains(s.name.as_str()));
                                }
                                snap.zellij_sessions = zj_sessions;
                            }
                            Err(e) if is_ssh_transport_tmux_error(&e) => return Err(e),
                            Err(e) if !tmux_ok => return Err(e),
                            Err(e) => {
                                log::debug!(
                                    "ssh {} zellij backup capture skipped (tmux succeeded): {e}",
                                    host_id
                                );
                            }
                        }
                    }
                    Ok(snap)
                })
                .await
                .map_err(|e| ApiError::internal(format!("ssh backup capture join: {e}")))?;

            match res {
                Ok(snap) => {
                    self.circuit
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .record_success();
                    Ok(snap)
                }
                Err(err) => {
                    if is_ssh_transport_tmux_error(&err) {
                        self.circuit
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .record_failure(id::now_ms(), err.to_string());
                    }
                    Err(ApiError::new(
                        ErrorCode::Unavailable,
                        format!("ssh {} backup capture: {err}", self.host_id),
                    ))
                }
            }
        })
    }

    fn restore_backup_snapshot<'a>(
        &'a self,
        snap: &'a TmuxBackupSnapshot,
        opts: &'a RestoreOptions,
    ) -> BoxFuture<'a, Result<RestoreReport, ApiError>> {
        let snap_owned = snap.clone();
        let mut remote_opts = opts.clone();
        remote_opts.claude_bin = self.claude_bin.clone();
        remote_opts.codex_bin = self.codex_bin.clone();
        remote_opts.agy_bin = self.agy_bin.clone();
        Box::pin(async move {
            {
                let cb = self.circuit.lock().unwrap_or_else(|p| p.into_inner());
                cb.fast_fail_if_offline(&self.host_id, id::now_ms())?;
            }
            let _permit = self
                .interactive_sem
                .clone()
                .acquire_owned()
                .await
                .map_err(|_| ApiError::internal("ssh interactive semaphore closed"))?;

            let tmux = self.tmux.clone();
            let zellij = self.zellij.clone();
            let zellij_enabled = self.zellij_enabled;
            let host_id = self.host_id.clone();

            let res = tokio::task::spawn_blocking(move || -> Result<RestoreReport, TmuxError> {
                let mut rep =
                    if snap_owned.sessions.is_empty() && !snap_owned.zellij_sessions.is_empty() {
                        match tmux.restore_snapshot(&snap_owned, &remote_opts) {
                            Ok(r) => r,
                            Err(e) if zellij_enabled && !is_ssh_transport_tmux_error(&e) => {
                                log::debug!(
                                "ssh {} tmux restore skipped (no tmux sessions in snapshot): {e}",
                                host_id
                            );
                                RestoreReport {
                                    dry_run: remote_opts.dry_run,
                                    ..Default::default()
                                }
                            }
                            Err(e) => return Err(e),
                        }
                    } else {
                        tmux.restore_snapshot(&snap_owned, &remote_opts)?
                    };

                if !snap_owned.zellij_sessions.is_empty() {
                    if zellij_enabled {
                        let (restored, skipped, warnings) = restore_zellij_sessions(
                            &zellij,
                            &snap_owned.zellij_sessions,
                            &remote_opts,
                        );
                        rep.restored_zellij_sessions = restored;
                        rep.skipped_zellij_sessions = skipped;
                        rep.zellij_warnings = warnings;
                    } else {
                        rep.zellij_warnings.push(format!(
                            "skipped {} zellij session(s): zellij is disabled on ssh node {}",
                            snap_owned.zellij_sessions.len(),
                            host_id
                        ));
                    }
                }
                Ok(rep)
            })
            .await
            .map_err(|e| ApiError::internal(format!("ssh backup restore join: {e}")))?;

            match res {
                Ok(rep) => {
                    self.circuit
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .record_success();
                    Ok(rep)
                }
                Err(err) => {
                    if is_ssh_transport_tmux_error(&err) {
                        self.circuit
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .record_failure(id::now_ms(), err.to_string());
                    }
                    Err(ApiError::new(
                        ErrorCode::Unavailable,
                        format!("ssh {} backup restore: {err}", self.host_id),
                    ))
                }
            }
        })
    }

    fn ssh_target_hint(&self) -> Option<&str> {
        Some(self.transport.target())
    }

    fn read_remote_file<'a>(
        &'a self,
        raw_path: &'a str,
        allowed_roots: &'a [String],
        offset: u64,
        max_bytes: usize,
        list_dir: bool,
    ) -> BoxFuture<'a, Result<RemoteFileRead, ApiError>> {
        let req_json = serde_json::json!({
            "path": raw_path,
            "roots": allowed_roots,
            "offset": offset,
            "max_bytes": max_bytes,
            "list_dir": list_dir,
        });
        let stdin_bytes = serde_json::to_vec(&req_json).unwrap_or_default();
        Box::pin(async move {
            {
                let cb = self.circuit.lock().unwrap_or_else(|p| p.into_inner());
                cb.fast_fail_if_offline(&self.host_id, id::now_ms())?;
            }
            let _permit = self
                .io_sem
                .clone()
                .acquire_owned()
                .await
                .map_err(|_| ApiError::internal("ssh semaphore closed"))?;

            let py_q = shell_single_quote(REMOTE_FILE_READ_PY);
            let script = format!(
                concat!(
                    "{bootstrap}\n",
                    "if command -v python3 >/dev/null 2>&1; then\n",
                    "  exec python3 -c {py_q}\n",
                    "elif command -v python >/dev/null 2>&1; then\n",
                    "  exec python -c {py_q}\n",
                    "else\n",
                    "  printf '{{\"ok\":false,\"code\":\"unavailable\",\"msg\":\"python3 is required on remote host for file preview\"}}\\n'\n",
                    "fi\n",
                ),
                bootstrap = REMOTE_PATH_BOOTSTRAP,
                py_q = py_q,
            );

            let raw_res = self
                .exec_conduit_idempotent(
                    ConduitLane::Interactive,
                    &script,
                    Some(&stdin_bytes),
                    Duration::from_secs(20),
                )
                .await;

            let out = match raw_res {
                Ok(o) => o,
                Err(e) => {
                    self.circuit
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .record_failure(id::now_ms(), e.to_string());
                    return Err(ApiError::new(
                        ErrorCode::Unavailable,
                        format!("ssh {} file read failed: {e}", self.host_id),
                    ));
                }
            };

            if out.exit_code == Some(255) {
                let msg = format!(
                    "ssh {} connection failed: {}",
                    self.host_id,
                    out.stderr.trim()
                );
                self.circuit
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .record_failure(id::now_ms(), msg.clone());
                return Err(ApiError::new(ErrorCode::Unavailable, msg));
            }

            self.circuit
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .record_success();

            parse_remote_file_read_output(&out.stdout, &out.stderr)
        })
    }

    fn session_files<'a>(
        &'a self,
        session: &'a SessionRecord,
        query: Option<&'a str>,
        grep: Option<&'a str>,
        regex: bool,
        path_prefix: Option<&'a str>,
        limit: usize,
    ) -> BoxFuture<'a, Result<SessionFilesResponse, ApiError>> {
        let sid = session.session_id.clone();
        let host_id = self.host_id.0.clone();
        let clean_query = crate::core::workspace_files::normalize_file_query(query.unwrap_or(""));
        let grep_owned = grep.map(str::to_string);
        let prefix_owned = path_prefix.map(str::to_string);
        let root_opt = resolve_remote_session_roots(session).into_iter().next();
        let has_git_root = session
            .git_root
            .as_deref()
            .and_then(crate::core::workspace_files::validate_workspace_root)
            .is_some();
        Box::pin(async move {
            let eff_limit = limit.clamp(1, crate::core::workspace_files::MAX_WORKSPACE_FILES_LIMIT);
            let clean_grep = match grep_owned.as_deref() {
                Some(g) => crate::core::workspace_files::validate_grep_pattern(g)?,
                None => None,
            };
            let clean_prefix = match prefix_owned.as_deref() {
                Some(p) => crate::core::workspace_files::validate_workspace_path_prefix(p)?,
                None => None,
            };
            let Some(root) = root_opt else {
                return Ok(SessionFilesResponse {
                    session_id: sid,
                    host_id,
                    is_remote: true,
                    root: None,
                    query: clean_query,
                    grep: clean_grep,
                    total_indexed: 0,
                    truncated: false,
                    source: "none".to_string(),
                    items: Vec::new(),
                    matches: Vec::new(),
                });
            };
            {
                let cb = self.circuit.lock().unwrap_or_else(|p| p.into_inner());
                cb.fast_fail_if_offline(&self.host_id, id::now_ms())?;
            }
            let _permit = self
                .io_sem
                .clone()
                .acquire_owned()
                .await
                .map_err(|_| ApiError::internal("ssh semaphore closed"))?;

            if let Some(ref pattern) = clean_grep {
                let deny_home = !has_git_root && clean_prefix.is_none();
                let script = crate::core::workspace_files::build_remote_grep_script(
                    &root,
                    pattern,
                    regex,
                    clean_prefix.as_deref(),
                    eff_limit,
                    deny_home,
                );
                let out = self
                    .exec_conduit_idempotent(
                        ConduitLane::Interactive,
                        &script,
                        None,
                        Duration::from_secs(6),
                    )
                    .await
                    .map_err(|e| {
                        self.circuit
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .record_failure(id::now_ms(), e.to_string());
                        ApiError::new(
                            ErrorCode::Unavailable,
                            format!("ssh {} session_files grep failed: {e}", self.host_id),
                        )
                    })?
                    .into_utf8_lossy();
                self.circuit
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .record_success();
                let (matches, truncated, is_none) =
                    crate::core::workspace_files::parse_remote_grep_output(&out.stdout, eff_limit)?;
                return Ok(SessionFilesResponse {
                    session_id: sid,
                    host_id,
                    is_remote: true,
                    root: if is_none { None } else { Some(root) },
                    query: String::new(),
                    grep: Some(pattern.clone()),
                    total_indexed: matches.len(),
                    truncated,
                    source: if is_none {
                        "none".to_string()
                    } else {
                        "remote_grep".to_string()
                    },
                    items: Vec::new(),
                    matches,
                });
            }

            let script = crate::core::workspace_files::build_remote_files_script_with_prefix(
                &root,
                clean_prefix.as_deref(),
                crate::core::workspace_files::MAX_INDEXED_PATHS,
            );
            let out = self
                .exec_conduit_idempotent(
                    ConduitLane::Interactive,
                    &script,
                    None,
                    Duration::from_secs(6),
                )
                .await
                .map_err(|e| {
                    self.circuit
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .record_failure(id::now_ms(), e.to_string());
                    ApiError::new(
                        ErrorCode::Unavailable,
                        format!("ssh {} session_files failed: {e}", self.host_id),
                    )
                })?;
            self.circuit
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .record_success();
            let capped = &out.stdout[..out.stdout.len().min(2 * 1024 * 1024)];
            let text = String::from_utf8_lossy(capped);
            let ws = crate::core::workspace_files::parse_remote_files_output(
                &text,
                crate::core::workspace_files::MAX_INDEXED_PATHS,
            );
            let items = crate::core::workspace_files::rank_workspace_files(
                &ws.entries,
                &clean_query,
                eff_limit,
            );
            Ok(SessionFilesResponse {
                session_id: sid,
                host_id,
                is_remote: true,
                root: Some(root),
                query: clean_query,
                grep: None,
                total_indexed: ws.entries.len(),
                truncated: ws.truncated,
                source: ws.source,
                items,
                matches: Vec::new(),
            })
        })
    }

    fn read_session_file<'a>(
        &'a self,
        session: &'a SessionRecord,
        path: &'a str,
        line_start: Option<usize>,
        line_end: Option<usize>,
        max_bytes: usize,
    ) -> BoxFuture<'a, Result<SessionFileReadResponse, ApiError>> {
        let sid = session.session_id.clone();
        let host_id = self.host_id.0.clone();
        let roots = resolve_remote_session_roots(session);
        let path_owned = path.to_string();
        Box::pin(async move {
            let script = build_remote_session_file_read_script(
                &roots,
                &path_owned,
                line_start,
                line_end,
                max_bytes,
            )?;
            {
                let cb = self.circuit.lock().unwrap_or_else(|p| p.into_inner());
                cb.fast_fail_if_offline(&self.host_id, id::now_ms())?;
            }
            let _permit = self
                .io_sem
                .clone()
                .acquire_owned()
                .await
                .map_err(|_| ApiError::internal("ssh semaphore closed"))?;

            let out = self
                .exec_conduit_idempotent(
                    ConduitLane::Interactive,
                    &script,
                    None,
                    Duration::from_secs(6),
                )
                .await
                .map_err(|e| {
                    self.circuit
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .record_failure(id::now_ms(), e.to_string());
                    ApiError::new(
                        ErrorCode::Unavailable,
                        format!("ssh {} read_session_file failed: {e}", self.host_id),
                    )
                })?;
            self.circuit
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .record_success();

            parse_remote_session_file_read_output(
                &out.stdout,
                &out.stderr,
                sid,
                host_id,
                &path_owned,
            )
        })
    }

    fn session_git_diff<'a>(
        &'a self,
        session: &'a SessionRecord,
        file: Option<&'a str>,
        context: usize,
        stat_only: bool,
        exclude_secrets: bool,
    ) -> BoxFuture<'a, Result<SessionGitDiffResponse, ApiError>> {
        let sid = session.session_id.clone();
        let host_id = self.host_id.0.clone();
        let workdir_opt = resolve_remote_session_roots(session).into_iter().next();
        let file_owned = file.map(str::to_string);
        Box::pin(async move {
            let Some(workdir) = workdir_opt else {
                return Ok(crate::core::git_diff::not_git_repo_response(
                    sid.as_str(),
                    &host_id,
                ));
            };
            {
                let cb = self.circuit.lock().unwrap_or_else(|p| p.into_inner());
                cb.fast_fail_if_offline(&self.host_id, id::now_ms())?;
            }
            let _permit = self
                .io_sem
                .clone()
                .acquire_owned()
                .await
                .map_err(|_| ApiError::internal("ssh semaphore closed"))?;

            let script = crate::core::git_diff::build_remote_git_diff_script(
                &workdir,
                file_owned.as_deref(),
                context,
                stat_only,
                exclude_secrets,
            );
            let out = self
                .exec_conduit_idempotent(
                    ConduitLane::Interactive,
                    &script,
                    None,
                    crate::core::git_diff::REMOTE_GIT_TIMEOUT,
                )
                .await
                .map_err(|e| {
                    self.circuit
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .record_failure(id::now_ms(), e.to_string());
                    ApiError::new(
                        ErrorCode::Unavailable,
                        format!("ssh {} git-diff failed: {e}", self.host_id),
                    )
                })?;
            self.circuit
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .record_success();

            let stdout_owned = out.stdout;
            let sid_owned = sid.as_str().to_string();
            let hid_owned = host_id;
            tokio::task::spawn_blocking(move || {
                let snap_opt = crate::core::git_diff::parse_remote_git_diff_output(
                    &stdout_owned,
                    stat_only,
                    exclude_secrets,
                )?;
                let Some(snap) = snap_opt else {
                    return Ok(crate::core::git_diff::not_git_repo_response(
                        &sid_owned, &hid_owned,
                    ));
                };
                Ok(crate::core::git_diff::assemble_git_diff_response(
                    sid_owned, hid_owned, snap, stat_only,
                ))
            })
            .await
            .map_err(|e| ApiError::internal(format!("remote git-diff join: {e}")))?
        })
    }
}

pub(crate) fn resolve_remote_session_roots(session: &SessionRecord) -> Vec<String> {
    let hid = session.effective_host_id();
    let mut roots = Vec::new();
    for raw_opt in [session.git_root.as_deref(), session.cwd.as_deref()] {
        let Some(raw) = raw_opt.map(str::trim).filter(|s| !s.is_empty()) else {
            continue;
        };
        let stripped = crate::core::strip_host_colon_prefix(raw, hid);
        if let Some(valid) = crate::core::workspace_files::validate_workspace_root(stripped) {
            if !roots.iter().any(|r| r == &valid) {
                roots.push(valid);
            }
        }
    }
    roots
}

pub(crate) const REMOTE_SESSION_FILE_READ_SH: &str = r#"emit_err() {
  _c="$1"
  _m=$(printf '%s' "$2" | tr '\r\n"' '   ' | sed 's/\\/\\\\/g')
  printf '{"ok":false,"code":"%s","msg":"%s"}\n' "$_c" "$_m"
  exit 0
}
is_sensitive() {
  _low=$(printf '%s' "$1" | tr '[:upper:]' '[:lower:]' | tr '\\' '/')
  case "/$_low/" in
    */.ssh/*|*/.gnupg/*|*/.aws/*|*/.kube/*|*/.docker/*|*/.netrc/*|*/.npmrc/*|*/.git-credentials/*|*/.config/starfane/*|*/.local/share/starfane/*|*/web.token/*|*/starfane.toml/*)
      return 0 ;;
  esac
  return 1
}
canon_dir() {
  [ -n "$1" ] || return 1
  (cd -P -- "$1" 2>/dev/null && pwd -P)
}
within_root() {
  _p="$1"
  _r="${2%/}"
  [ -n "$_r" ] && [ "$_r" != "/" ] || return 1
  [ "$_p" = "$_r" ] && return 0
  case "$_p" in
    "$_r"/*) return 0 ;;
    *) return 1 ;;
  esac
}
R1=$(canon_dir "$1") || emit_err gate_rejected "invalid workspace root"
[ "$R1" = "/" ] && emit_err gate_rejected "refusing root directory"
R2=""
if [ -n "$2" ]; then
  R2=$(canon_dir "$2") || R2=""
  [ "$R2" = "/" ] && R2=""
fi
TARGET="$3"
LSTART="$4"
LEND="$5"
MAXB="$6"
[ -n "$TARGET" ] || emit_err bad_request "path is empty"
case "$TARGET" in
  "~"*) emit_err gate_rejected "tilde expansion is not allowed" ;;
esac
if is_sensitive "$TARGET"; then
  emit_err gate_rejected "access to sensitive credential or config path is denied"
fi
case "$TARGET" in
  /*) CAND="$TARGET" ;;
  *)
    CAND="$R1/$TARGET"
    if [ ! -e "$CAND" ] && [ ! -L "$CAND" ] && [ -n "$R2" ]; then
      if [ -e "$R2/$TARGET" ] || [ -L "$R2/$TARGET" ]; then
        CAND="$R2/$TARGET"
      fi
    fi
    ;;
esac
if is_sensitive "$CAND"; then
  emit_err gate_rejected "access to sensitive credential or config path is denied"
fi
if [ ! -e "$CAND" ] && [ ! -L "$CAND" ]; then
  emit_err not_found "session file not found: $TARGET"
fi
if [ -L "$CAND" ] && [ ! -e "$CAND" ]; then
  emit_err not_found "session file not found: $TARGET"
fi
if command -v readlink >/dev/null 2>&1 && CANON=$(readlink -f -- "$CAND" 2>/dev/null) && [ -n "$CANON" ]; then
  :
elif command -v realpath >/dev/null 2>&1 && CANON=$(realpath -- "$CAND" 2>/dev/null) && [ -n "$CANON" ]; then
  :
else
  if [ -L "$CAND" ]; then
    emit_err gate_rejected "symlink resolution unavailable on remote host"
  fi
  _d=$(dirname -- "$CAND")
  _b=$(basename -- "$CAND")
  _cd=$(canon_dir "$_d") || emit_err gate_rejected "cannot resolve parent directory"
  CANON="$_cd/$_b"
fi
if ! within_root "$CANON" "$R1" && { [ -z "$R2" ] || ! within_root "$CANON" "$R2"; }; then
  emit_err gate_rejected "path $CANON is outside session workspace root"
fi
if is_sensitive "$CANON"; then
  emit_err gate_rejected "access to sensitive credential or config path is denied"
fi
if [ -L "$CANON" ]; then
  emit_err gate_rejected "refusing symlink after canonicalization"
fi
if [ -d "$CANON" ]; then
  emit_err bad_request "path is a directory; use session_files to list files"
fi
if [ ! -f "$CANON" ]; then
  emit_err bad_request "refusing special file (FIFO, socket, or device node)"
fi
TOTAL_BYTES=$(wc -c < "$CANON" 2>/dev/null | tr -d ' ')
[ -n "$TOTAL_BYTES" ] || TOTAL_BYTES=0
if [ "$TOTAL_BYTES" -eq 0 ] 2>/dev/null; then
  _ec=$(printf '%s' "$CANON" | sed 's/\\/\\\\/g; s/"/\\"/g')
  _end=$((LSTART - 1))
  printf '{"ok":true,"canon":"%s","line_start":%s,"line_end":%s,"total_lines":0,"total_bytes":0,"truncated":false,"len":0}\n' "$_ec" "$LSTART" "$_end"
  exit 0
fi
_raw8k=$(head -c 8192 "$CANON" 2>/dev/null | wc -c | tr -d ' ')
_tr8k=$(head -c 8192 "$CANON" 2>/dev/null | tr -d '\000' | wc -c | tr -d ' ')
if [ "$_raw8k" != "$_tr8k" ]; then
  emit_err bad_request "cannot read binary file containing NUL bytes"
fi
SLICE_TMP=$(mktemp "${TMPDIR:-/tmp}/sf-slice.XXXXXX") || emit_err internal "mktemp failed"
META_TMP=$(mktemp "${TMPDIR:-/tmp}/sf-meta.XXXXXX") || { rm -f "$SLICE_TMP"; emit_err internal "mktemp failed"; }
head -c 16777216 "$CANON" | LC_ALL=C awk -v ls="$LSTART" -v le="$LEND" -v maxb="$MAXB" -v out="$SLICE_TMP" -v mf="$META_TMP" '
BEGIN {
  kept = 0; trunc = 0; last_ln = ls - 1; total_ln = 0; hit_cap = 0;
}
{
  total_ln = NR;
  if (NR >= ls && (le == 0 || NR <= le)) {
    if (hit_cap) {
      trunc = 1;
    } else {
      line = $0 "\n";
      llen = length(line);
      if (kept + llen <= maxb) {
        printf "%s", line > out;
        kept += llen;
        last_ln = NR;
      } else {
        rem = maxb - kept;
        if (rem > 0) {
          printf "%s", substr(line, 1, rem) > out;
          kept += rem;
          last_ln = NR;
        }
        hit_cap = 1;
        trunc = 1;
      }
    }
  }
}
END {
  close(out);
  printf "%d %d %d\n", last_ln, total_ln, trunc > mf;
  close(mf);
}
'
if [ ! -f "$META_TMP" ]; then
  rm -f "$SLICE_TMP" "$META_TMP"
  emit_err internal "awk slice failed"
fi
read -r LAST_LN TOTAL_LN TRUNC < "$META_TMP"
rm -f "$META_TMP"
_sraw=$(wc -c < "$SLICE_TMP" 2>/dev/null | tr -d ' ')
_str=$(tr -d '\000' < "$SLICE_TMP" 2>/dev/null | wc -c | tr -d ' ')
if [ "$_sraw" != "$_str" ]; then
  rm -f "$SLICE_TMP"
  emit_err bad_request "cannot read binary file containing NUL bytes"
fi
if [ "$TOTAL_BYTES" -gt 16777216 ] 2>/dev/null; then
  if [ "$TOTAL_LN" -lt "$LSTART" ] 2>/dev/null; then
    rm -f "$SLICE_TMP"
    emit_err bad_request "line_start exceeds 16 MiB scan limit"
  fi
  TOTAL_JSON="null"
else
  TOTAL_JSON="$TOTAL_LN"
fi
if [ "$TRUNC" = "1" ]; then TRUNC_JSON="true"; else TRUNC_JSON="false"; fi
_ec=$(printf '%s' "$CANON" | sed 's/\\/\\\\/g; s/"/\\"/g')
printf '{"ok":true,"canon":"%s","line_start":%s,"line_end":%s,"total_lines":%s,"total_bytes":%s,"truncated":%s,"len":%s}\n' \
  "$_ec" "$LSTART" "$LAST_LN" "$TOTAL_JSON" "$TOTAL_BYTES" "$TRUNC_JSON" "$_sraw"
cat "$SLICE_TMP"
rm -f "$SLICE_TMP"
"#;

pub(crate) fn build_remote_session_file_read_script(
    roots: &[String],
    raw_path: &str,
    line_start: Option<usize>,
    line_end: Option<usize>,
    max_bytes: usize,
) -> Result<String, ApiError> {
    let (clean_path, frag_s, frag_e) =
        crate::core::local_files::parse_session_file_path_and_fragment(raw_path)?;
    if crate::core::local_files::is_sensitive_rel_str(&clean_path)
        || crate::core::local_files::is_sensitive_path(Path::new(&clean_path))
    {
        return Err(ApiError::new(
            ErrorCode::GateRejected,
            "access to sensitive credential or config path is denied",
        ));
    }
    let eff_start = line_start.or(frag_s).unwrap_or(1).max(1);
    let eff_end = line_end.or(frag_e);
    if let Some(le) = eff_end {
        if le < eff_start {
            return Err(ApiError::bad_request("line_end must be >= line_start"));
        }
    }
    let Some(r1) = roots.first().map(String::as_str) else {
        return Err(ApiError::new(
            ErrorCode::GateRejected,
            "session has no valid remote workspace root (git_root/cwd)",
        ));
    };
    let r2 = roots.get(1).map(String::as_str).unwrap_or("");
    let eff_max_bytes = max_bytes.clamp(1, crate::core::local_files::MAX_SESSION_FILE_READ_BYTES);
    let req_json = serde_json::json!({
        "strict_workspace": true,
        "path": clean_path,
        "roots": roots,
        "line_start": eff_start,
        "line_end": eff_end,
        "max_bytes": eff_max_bytes,
        "max_scan_bytes": crate::core::local_files::MAX_SESSION_FILE_SCAN_BYTES,
    });
    let req_q = shell_single_quote(&serde_json::to_string(&req_json).unwrap_or_default());
    let py_q = shell_single_quote(REMOTE_FILE_READ_PY);
    let r1_q = shell_single_quote(r1);
    let r2_q = shell_single_quote(r2);
    let path_q = shell_single_quote(&clean_path);
    let end_num = eff_end.unwrap_or(0);
    Ok(format!(
        concat!(
            "{bootstrap}\n",
            "if command -v python3 >/dev/null 2>&1; then\n",
            "  printf '%s' {req_q} | python3 -c {py_q}\n",
            "elif command -v python >/dev/null 2>&1; then\n",
            "  printf '%s' {req_q} | python -c {py_q}\n",
            "else\n",
            "  sh -s -- {r1_q} {r2_q} {path_q} {eff_start} {end_num} {eff_max_bytes} <<'__SF_SH_FALLBACK__'\n",
            "{sh_fallback}",
            "__SF_SH_FALLBACK__\n",
            "fi\n",
        ),
        bootstrap = REMOTE_PATH_BOOTSTRAP,
        req_q = req_q,
        py_q = py_q,
        r1_q = r1_q,
        r2_q = r2_q,
        path_q = path_q,
        eff_start = eff_start,
        end_num = end_num,
        eff_max_bytes = eff_max_bytes,
        sh_fallback = REMOTE_SESSION_FILE_READ_SH,
    ))
}

pub(crate) fn parse_remote_session_file_read_output(
    stdout: &[u8],
    stderr: &str,
    session_id: SessionId,
    host_id: String,
    req_path: &str,
) -> Result<SessionFileReadResponse, ApiError> {
    let Some(nl_pos) = stdout.iter().position(|&b| b == b'\n') else {
        let preview = if stderr.trim().is_empty() {
            String::from_utf8_lossy(stdout).trim().to_string()
        } else {
            stderr.trim().to_string()
        };
        return Err(ApiError::internal(format!(
            "malformed remote session file response: {preview}"
        )));
    };
    let hdr_bytes = &stdout[..nl_pos];
    let body_bytes = &stdout[nl_pos + 1..];
    let hdr: serde_json::Value = serde_json::from_slice(hdr_bytes)
        .map_err(|e| ApiError::internal(format!("invalid remote file header JSON: {e}")))?;
    if hdr.get("ok").and_then(|v| v.as_bool()) != Some(true) {
        let code = hdr
            .get("code")
            .and_then(|v| v.as_str())
            .unwrap_or("internal");
        let msg = hdr
            .get("msg")
            .and_then(|v| v.as_str())
            .unwrap_or("remote session file error")
            .to_string();
        return Err(match code {
            "not_found" => ApiError::not_found(msg),
            "gate_rejected" => ApiError::new(ErrorCode::GateRejected, msg),
            "bad_request" => ApiError::bad_request(msg),
            "unavailable" => ApiError::new(ErrorCode::Unavailable, msg),
            _ => ApiError::internal(msg),
        });
    }

    let canonical_path = hdr
        .get("canon")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let line_start = hdr.get("line_start").and_then(|v| v.as_u64()).unwrap_or(1) as usize;
    let line_end = hdr.get("line_end").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
    let total_lines = hdr
        .get("total_lines")
        .and_then(|v| v.as_u64())
        .map(|n| n as usize);
    let total_bytes = hdr.get("total_bytes").and_then(|v| v.as_u64());
    let truncated = hdr
        .get("truncated")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let declared_len = hdr
        .get("len")
        .and_then(|v| v.as_u64())
        .unwrap_or(body_bytes.len() as u64)
        .min(body_bytes.len() as u64) as usize;
    let slice = &body_bytes[..declared_len];
    if slice.contains(&0) {
        return Err(ApiError::bad_request(
            "cannot read binary file containing NUL bytes",
        ));
    }
    let content = match std::str::from_utf8(slice) {
        Ok(s) => s.to_string(),
        Err(e) if truncated && e.error_len().is_none() => {
            std::str::from_utf8(&slice[..e.valid_up_to()])
                .map_err(|_| ApiError::bad_request("file is not valid UTF-8 text"))?
                .to_string()
        }
        Err(_) => return Err(ApiError::bad_request("file is not valid UTF-8 text")),
    };
    Ok(SessionFileReadResponse {
        session_id,
        host_id,
        path: req_path.to_string(),
        canonical_path,
        line_start,
        line_end,
        total_lines,
        total_bytes,
        truncated,
        content,
    })
}

pub(crate) const REMOTE_FILE_READ_PY: &str = r#"import json, os, stat, sys
raw_in = sys.stdin.buffer.read()
req = json.loads(raw_in.decode("utf-8"))
target = req.get("path", "")
extra_roots = req.get("roots") or []
offset = max(0, int(req.get("offset") or 0))
max_bytes = max(0, int(req.get("max_bytes") or 0))
list_dir = bool(req.get("list_dir"))
strict_workspace = bool(req.get("strict_workspace"))
line_start = req.get("line_start")
line_end = req.get("line_end")
max_scan_bytes = max(1, int(req.get("max_scan_bytes") or (16 * 1024 * 1024)))

SENSITIVE_COMPONENTS = {
    ".ssh", ".gnupg", ".aws", ".kube", ".docker",
    ".netrc", ".npmrc", ".git-credentials", "web.token", "starfane.toml",
}
SENSITIVE_SEQUENCES = (
    (".config", "starfane"),
    (".local", "share", "starfane"),
)

def emit_err(code, msg):
    hdr = json.dumps({"ok": False, "code": code, "msg": msg}, ensure_ascii=True)
    sys.stdout.buffer.write((hdr + "\n").encode("utf-8"))
    sys.exit(0)

def is_sensitive_path(p):
    segs = [s.lower() for s in p.replace("\\", "/").split("/") if s and s != "."]
    if any(s in SENSITIVE_COMPONENTS for s in segs):
        return True
    for seq in SENSITIVE_SEQUENCES:
        n = len(seq)
        for i in range(max(0, len(segs) - n + 1)):
            if tuple(segs[i:i+n]) == seq:
                return True
    return False

def within(p, root):
    if not root or root == "/":
        return False
    r = root.rstrip("/")
    return p == r or p.startswith(r + "/")

if strict_workspace:
    if not target or "\x00" in target or any(ord(c) < 32 for c in target):
        emit_err("bad_request", "invalid session file path")
    if target.startswith("~"):
        emit_err("gate_rejected", "tilde expansion is not allowed")
    if is_sensitive_path(target):
        emit_err("gate_rejected", "access to sensitive credential or config path is denied")
    strict_roots = []
    for cand in list(extra_roots):
        if cand:
            try:
                rc = os.path.realpath(cand)
                if rc != "/" and os.path.isdir(rc) and rc not in strict_roots:
                    strict_roots.append(rc)
            except Exception:
                pass
    if not strict_roots:
        emit_err("gate_rejected", "session has no valid workspace root")
    if target.startswith("/"):
        cand_path = target
    else:
        cand_path = os.path.join(strict_roots[0], target)
        if not os.path.lexists(cand_path) and len(strict_roots) > 1:
            alt_path = os.path.join(strict_roots[1], target)
            if os.path.lexists(alt_path):
                cand_path = alt_path
    if is_sensitive_path(cand_path):
        emit_err("gate_rejected", "access to sensitive credential or config path is denied")
    if not os.path.exists(cand_path):
        emit_err("not_found", f"session file not found: {target}")
    try:
        canon = os.path.realpath(cand_path)
    except Exception as e:
        emit_err("bad_request", f"realpath failed: {e}")
    if not any(within(canon, r) for r in strict_roots):
        emit_err("gate_rejected", f"path {canon} is outside session workspace root")
    if is_sensitive_path(canon):
        emit_err("gate_rejected", "access to sensitive credential or config path is denied")
    try:
        lmeta = os.lstat(canon)
    except FileNotFoundError:
        emit_err("not_found", f"session file not found: {target}")
    except PermissionError:
        emit_err("gate_rejected", f"permission denied: {canon}")
    except Exception as e:
        emit_err("internal", f"stat {canon}: {e}")
    if stat.S_ISLNK(lmeta.st_mode):
        emit_err("gate_rejected", "refusing symlink after canonicalization")
    if stat.S_ISDIR(lmeta.st_mode):
        emit_err("bad_request", "path is a directory; use session_files to list files")
    if not stat.S_ISREG(lmeta.st_mode):
        emit_err("bad_request", "refusing special file (FIFO, socket, or device node)")

    eff_start = max(1, int(line_start or 1))
    eff_end = int(line_end) if line_end is not None else None
    if eff_end is not None and eff_end < eff_start:
        emit_err("bad_request", "line_end must be >= line_start")
    eff_max_bytes = max(1, min(131072, int(max_bytes or 131072)))

    flags = os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0) | getattr(os, "O_NONBLOCK", 0)
    try:
        fd = os.open(canon, flags)
    except PermissionError:
        emit_err("gate_rejected", f"permission denied: {canon}")
    except FileNotFoundError:
        emit_err("not_found", f"session file not found: {target}")
    except Exception as e:
        emit_err("gate_rejected", f"open {canon}: {e}")

    try:
        fmeta = os.fstat(fd)
        if not stat.S_ISREG(fmeta.st_mode):
            emit_err("bad_request", "refusing special file (FIFO, socket, or device node)")
        if (fmeta.st_dev, fmeta.st_ino) != (lmeta.st_dev, lmeta.st_ino):
            emit_err("gate_rejected", "file changed concurrently during open")
        st_size = int(fmeta.st_size)
        if st_size == 0:
            hdr = json.dumps({
                "ok": True, "canon": canon, "line_start": eff_start,
                "line_end": eff_start - 1, "total_lines": 0, "total_bytes": 0,
                "truncated": False, "len": 0,
            }, ensure_ascii=True)
            sys.stdout.buffer.write((hdr + "\n").encode("utf-8"))
            sys.exit(0)

        scanned = 0
        cur_line = 1
        prev_nl = False
        saw_any = False
        buf = bytearray()
        hit_cap = False
        hit_scan = False
        more_in_range = False
        last_ln = None

        while True:
            rem_scan = max_scan_bytes - scanned
            if rem_scan <= 0:
                hit_scan = True
                break
            chunk = os.read(fd, min(65536, rem_scan))
            if not chunk:
                break
            if b"\x00" in chunk:
                emit_err("bad_request", "cannot read binary file containing NUL bytes")
            scanned += len(chunk)
            pos = 0
            clen = len(chunk)
            while pos < clen:
                saw_any = True
                if prev_nl:
                    cur_line += 1
                    prev_nl = False
                nl = chunk.find(b"\n", pos)
                if nl != -1:
                    seg_end = nl + 1
                    prev_nl = True
                else:
                    seg_end = clen
                if cur_line >= eff_start and (eff_end is None or cur_line <= eff_end):
                    if hit_cap:
                        more_in_range = True
                    else:
                        last_ln = cur_line
                        seg = chunk[pos:seg_end]
                        rem_b = (eff_max_bytes + 4) - len(buf)
                        if rem_b > 0:
                            buf.extend(seg[:rem_b])
                        if len(seg) > rem_b or len(buf) > eff_max_bytes:
                            hit_cap = True
                            more_in_range = True
                pos = seg_end
            if eff_end is not None and (cur_line > eff_end or (cur_line == eff_end and prev_nl)) and st_size > max_scan_bytes:
                hit_scan = True
                break
    finally:
        os.close(fd)

    if not saw_any:
        hdr = json.dumps({
            "ok": True, "canon": canon, "line_start": eff_start,
            "line_end": eff_start - 1, "total_lines": 0, "total_bytes": st_size,
            "truncated": False, "len": 0,
        }, ensure_ascii=True)
        sys.stdout.buffer.write((hdr + "\n").encode("utf-8"))
        sys.exit(0)

    total_lines = None if (hit_scan or st_size > scanned) else cur_line
    if cur_line < eff_start and hit_scan:
        emit_err("bad_request", f"line_start {eff_start} exceeds 16 MiB scan limit")

    out_bytes = bytes(buf)
    truncated = bool(more_in_range or hit_cap or len(out_bytes) > eff_max_bytes)
    if len(out_bytes) > eff_max_bytes:
        out_bytes = out_bytes[:eff_max_bytes]
        truncated = True
    if truncated:
        for trim in range(4):
            cand_b = out_bytes[:len(out_bytes) - trim] if trim else out_bytes
            try:
                cand_b.decode("utf-8")
                out_bytes = cand_b
                break
            except UnicodeDecodeError as ue:
                if ue.reason != "unexpected end of data":
                    emit_err("bad_request", "file is not valid UTF-8 text")
    else:
        try:
            out_bytes.decode("utf-8")
        except UnicodeDecodeError:
            emit_err("bad_request", "file is not valid UTF-8 text")

    actual_end = last_ln if last_ln is not None else (eff_start - 1)
    hdr = json.dumps({
        "ok": True,
        "canon": canon,
        "line_start": eff_start,
        "line_end": actual_end,
        "total_lines": total_lines,
        "total_bytes": st_size,
        "truncated": truncated,
        "len": len(out_bytes),
    }, ensure_ascii=True)
    sys.stdout.buffer.write((hdr + "\n").encode("utf-8"))
    if out_bytes:
        sys.stdout.buffer.write(out_bytes)
    sys.stdout.buffer.flush()
    sys.exit(0)

if not target or not target.startswith("/") or "\x00" in target:
    emit_err("bad_request", "remote path must be an absolute path")

if not os.path.exists(target):
    emit_err("not_found", f"remote path not found: {target}")

try:
    canon = os.path.realpath(target)
except Exception as e:
    emit_err("bad_request", f"realpath failed: {e}")

allowed = []
for cand in [os.path.expanduser("~"), "/tmp", "/private/tmp", "/Volumes"] + list(extra_roots):
    if cand:
        try:
            rc = os.path.realpath(cand)
            if rc != "/" and os.path.exists(rc) and rc not in allowed:
                allowed.append(rc)
        except Exception:
            pass

if not any(within(canon, r) for r in allowed):
    emit_err("gate_rejected", f"remote path {canon} is outside allowed user/workspace directories")

if os.path.isdir(canon):
    entries = []
    if list_dir:
        try:
            with os.scandir(canon) as it:
                for idx, entry in enumerate(it):
                    if idx >= 500:
                        break
                    try:
                        st = entry.stat(follow_symlinks=True)
                        is_d = entry.is_dir(follow_symlinks=True)
                        sz = 0 if is_d else int(st.st_size)
                    except Exception:
                        is_d = False
                        sz = 0
                    entries.append({
                        "is_dir": is_d,
                        "name": entry.name,
                        "path": os.path.join(canon, entry.name),
                        "size": sz,
                    })
        except PermissionError:
            emit_err("gate_rejected", f"permission denied: {canon}")
        except Exception as e:
            emit_err("internal", f"read_dir {canon}: {e}")
        entries.sort(key=lambda x: (0 if x["is_dir"] else 1, x["name"]))
    hdr = json.dumps({
        "ok": True,
        "canon": canon,
        "is_dir": True,
        "size": 0,
        "offset": 0,
        "len": 0,
        "entries": entries,
    }, ensure_ascii=True)
    sys.stdout.buffer.write((hdr + "\n").encode("utf-8"))
    sys.exit(0)

try:
    lmeta = os.lstat(canon)
except Exception as e:
    emit_err("internal", f"stat {canon}: {e}")

if not stat.S_ISREG(lmeta.st_mode):
    emit_err("bad_request", f"unsupported special file: {canon}")

try:
    st_size = int(lmeta.st_size)
    chunk = b""
    if max_bytes > 0 and offset < st_size:
        flags = os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0) | getattr(os, "O_NONBLOCK", 0)
        fd = os.open(canon, flags)
        try:
            fmeta = os.fstat(fd)
            if not stat.S_ISREG(fmeta.st_mode):
                emit_err("bad_request", f"unsupported special file: {canon}")
            if offset > 0:
                os.lseek(fd, offset, os.SEEK_SET)
            chunk = os.read(fd, max_bytes)
        finally:
            os.close(fd)
except PermissionError:
    emit_err("gate_rejected", f"permission denied: {canon}")
except Exception as e:
    emit_err("internal", f"read {canon}: {e}")

hdr = json.dumps({
    "ok": True,
    "canon": canon,
    "is_dir": False,
    "size": st_size,
    "offset": offset,
    "len": len(chunk),
    "entries": [],
}, ensure_ascii=True)
sys.stdout.buffer.write((hdr + "\n").encode("utf-8"))
if chunk:
    sys.stdout.buffer.write(chunk)
sys.stdout.buffer.flush()
"#;

pub(crate) fn parse_remote_file_read_output(
    stdout: &[u8],
    stderr: &str,
) -> Result<RemoteFileRead, ApiError> {
    let Some(nl_pos) = stdout.iter().position(|&b| b == b'\n') else {
        let preview = if stderr.trim().is_empty() {
            String::from_utf8_lossy(stdout).trim().to_string()
        } else {
            stderr.trim().to_string()
        };
        return Err(ApiError::internal(format!(
            "malformed remote file response: {preview}"
        )));
    };
    let hdr_bytes = &stdout[..nl_pos];
    let body_bytes = &stdout[nl_pos + 1..];
    let hdr: serde_json::Value = serde_json::from_slice(hdr_bytes)
        .map_err(|e| ApiError::internal(format!("invalid remote file header JSON: {e}")))?;
    if hdr.get("ok").and_then(|v| v.as_bool()) != Some(true) {
        let code = hdr
            .get("code")
            .and_then(|v| v.as_str())
            .unwrap_or("internal");
        let msg = hdr
            .get("msg")
            .and_then(|v| v.as_str())
            .unwrap_or("remote file error")
            .to_string();
        return Err(match code {
            "not_found" => ApiError::not_found(msg),
            "gate_rejected" => ApiError::new(ErrorCode::GateRejected, msg),
            "bad_request" => ApiError::bad_request(msg),
            "unavailable" => ApiError::new(ErrorCode::Unavailable, msg),
            _ => ApiError::internal(msg),
        });
    }
    let canonical_path = hdr
        .get("canon")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let is_dir = hdr.get("is_dir").and_then(|v| v.as_bool()).unwrap_or(false);
    let total_size = hdr.get("size").and_then(|v| v.as_u64()).unwrap_or(0);
    let offset = hdr.get("offset").and_then(|v| v.as_u64()).unwrap_or(0);
    let declared_len = hdr
        .get("len")
        .and_then(|v| v.as_u64())
        .unwrap_or(0)
        .min(body_bytes.len() as u64) as usize;
    let entries: Vec<RemoteDirEntry> = hdr
        .get("entries")
        .cloned()
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default();
    Ok(RemoteFileRead {
        canonical_path,
        is_dir,
        total_size,
        offset,
        data: body_bytes[..declared_len].to_vec(),
        entries,
    })
}

/// Extract lines strictly between sentinel markers, stripping only `\r`/`\n` boundaries so
/// leading/trailing TAB fields (such as an empty `#{client_tty}` on `tmux -C` control-mode
/// clients) are NEVER eaten by `.trim()`.
fn extract_delimited_lines<'a>(raw: &'a str, begin: &str, end: &str) -> Option<&'a str> {
    let start_idx = raw.find(begin)? + begin.len();
    let tail = &raw[start_idx..];
    let end_idx = tail.find(end)?;
    Some(tail[..end_idx].trim_matches(|c| c == '\r' || c == '\n'))
}

/// Parse output of the lightweight SSH tmux pane+client watch probe.
/// Fail-closed: returns `true` whenever output is incomplete, errored, or pane cannot be verified.
pub(crate) fn parse_ssh_watch_probe(
    stdout: &str,
    expected_pane: &PaneId,
    inactive_secs: u64,
) -> bool {
    use crate::core::quota::extract_delimited_section;

    let Some(now_sec) =
        extract_delimited_section(stdout, "__SF_WATCH_NOW_BEGIN__", "__SF_WATCH_NOW_END__")
            .and_then(|s| s.trim().parse::<u64>().ok())
            .filter(|&v| v > 0)
    else {
        log::warn!("ssh watch probe ({expected_pane}): missing/invalid NOW section (fail-closed)");
        return true;
    };
    let pane_rc = stdout
        .lines()
        .find_map(|l| l.strip_prefix("__SF_WATCH_PANE_RC__"))
        .and_then(|s| s.trim().parse::<i32>().ok());
    if pane_rc != Some(0) {
        log::warn!("ssh watch probe ({expected_pane}): list-panes rc={pane_rc:?} (fail-closed)");
        return true;
    }
    let Some(panes_raw) =
        extract_delimited_lines(stdout, "__SF_WATCH_PANE_BEGIN__", "__SF_WATCH_PANE_END__")
    else {
        log::warn!("ssh watch probe ({expected_pane}): missing PANE section (fail-closed)");
        return true;
    };
    let panes = match parse_panes(panes_raw) {
        Ok(p) => p,
        Err(e) => {
            log::warn!("ssh watch probe ({expected_pane}): parse_panes failed (fail-closed): {e}");
            return true;
        }
    };
    let Some(pane) = panes.into_iter().find(|p| &p.pane_id == expected_pane) else {
        log::warn!("ssh watch probe ({expected_pane}): target pane absent (fail-closed)");
        return true;
    };
    let clients_rc = stdout
        .lines()
        .find_map(|l| l.strip_prefix("__SF_WATCH_CLIENTS_RC__"))
        .and_then(|s| s.trim().parse::<i32>().ok());
    if clients_rc != Some(0) {
        log::warn!(
            "ssh watch probe ({expected_pane}): list-clients rc={clients_rc:?} (fail-closed)"
        );
        return true;
    }
    let Some(clients_raw) = extract_delimited_lines(
        stdout,
        "__SF_WATCH_CLIENTS_BEGIN__",
        "__SF_WATCH_CLIENTS_END__",
    ) else {
        log::warn!("ssh watch probe ({expected_pane}): missing CLIENTS section (fail-closed)");
        return true;
    };
    let clients = match parse_clients(clients_raw) {
        Ok(c) => c,
        Err(e) => {
            log::warn!(
                "ssh watch probe ({expected_pane}): parse_clients failed (fail-closed): {e}"
            );
            return true;
        }
    };
    is_user_watching(&pane, &clients, now_sec, inactive_secs)
}

// ---------------------------------------------------------------------------
// PeerDaemonNodeProvider (multi-candidate failover + Split Ownership)
// ---------------------------------------------------------------------------

pub struct PeerDaemonNodeProvider {
    host_id: HostId,
    default_display_name: String,
    last_display_name: Mutex<String>,
    ownership: NotifyOwnership,
    push_watch: bool,
    endpoints: Vec<String>,
    token: Option<String>,
    active_endpoint_idx: Mutex<usize>,
    pool: Arc<PeerKeepAlivePool>,
    tunnel: Option<Arc<SshLoopbackTunnel>>,
    last_sync_ms: AtomicU64,
    circuit: Arc<Mutex<HostCircuitBreaker>>,
    staged_cache: Mutex<StagedFileCache>,
}

impl PeerDaemonNodeProvider {
    pub fn new(cfg: &NodeConfig) -> Self {
        let fallback_state = std::env::temp_dir().join("starfane-peer-state");
        Self::with_state_dir(cfg, &fallback_state)
    }

    pub fn with_state_dir(cfg: &NodeConfig, state_dir: &Path) -> Self {
        let host_id = HostId::new(cfg.id.trim());
        let display = cfg
            .display_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(host_id.as_str())
            .to_string();
        let token = if !cfg.token.trim().is_empty() {
            Some(cfg.token.trim().to_string())
        } else if !cfg.token_env.trim().is_empty() {
            std::env::var(cfg.token_env.trim())
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        } else {
            None
        };
        let endpoints: Vec<String> = cfg
            .endpoints
            .iter()
            .map(|u| u.trim().trim_end_matches('/').to_string())
            .filter(|u| !u.is_empty())
            .collect();
        let tunnel = {
            let ssh_target = cfg.ssh_target.trim();
            if ssh_target.is_empty() {
                None
            } else {
                let ssh_dir = state_dir.join("ssh-cm");
                let control_path = ssh_dir.join(format!(
                    "cm-peer-{}.sock",
                    sanitize_sock_name(host_id.as_str())
                ));
                let ssh_exec = SshExec::new(ssh_target, control_path)
                    .with_ssh_bin(cfg.ssh_bin_override())
                    .with_connect_timeout_secs(cfg.effective_connect_timeout_secs())
                    .with_compression(cfg.compression)
                    .with_extra_args(cfg.ssh_args.clone());
                Some(Arc::new(SshLoopbackTunnel::new(ssh_exec)))
            }
        };
        Self {
            circuit: Arc::new(Mutex::new(HostCircuitBreaker::new(host_id.as_str()))),
            host_id,
            last_display_name: Mutex::new(display.clone()),
            default_display_name: display,
            ownership: cfg.effective_ownership(),
            push_watch: cfg.push_watch,
            endpoints,
            token,
            active_endpoint_idx: Mutex::new(0),
            pool: Arc::new(PeerKeepAlivePool::new()),
            tunnel,
            last_sync_ms: AtomicU64::new(RTT_UNSET),
            staged_cache: Mutex::new(StagedFileCache::default()),
        }
    }

    pub fn keep_alive_pool(&self) -> &Arc<PeerKeepAlivePool> {
        &self.pool
    }

    fn ordered_candidates(&self) -> Vec<(usize, String)> {
        if self.endpoints.is_empty() {
            return Vec::new();
        }
        let start = *self
            .active_endpoint_idx
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            % self.endpoints.len();
        (0..self.endpoints.len())
            .map(|offset| {
                let idx = (start + offset) % self.endpoints.len();
                (idx, self.endpoints[idx].clone())
            })
            .collect()
    }

    /// Execute an HTTP request across optional SSH loopback tunnel + multi-candidate outbound
    /// endpoints via `PeerKeepAlivePool` with sticky failover.
    /// Transport errors and 5xx responses fail over to the next candidate; authoritative 4xx
    /// application responses (400/404/409/422) from a live peer are returned immediately.
    async fn request_json(
        &self,
        method: &str,
        path_and_query: &str,
        body: Option<&serde_json::Value>,
    ) -> Result<(String, serde_json::Value), PeerHttpError> {
        struct PeerCandidate {
            idx: Option<usize>,
            base: String,
            host_override: Option<String>,
            token: Option<String>,
        }
        let mut candidates: Vec<PeerCandidate> = Vec::new();
        let mut last_err = PeerHttpError::Transport("no peer endpoints configured".into());

        if let Some(ref tun) = self.tunnel {
            match tun.ensure_endpoint().await {
                Ok(ep) => {
                    let tok = self.token.clone().or(ep.token);
                    candidates.push(PeerCandidate {
                        idx: None,
                        base: ep.local_endpoint,
                        host_override: Some(ep.host_header),
                        token: tok,
                    });
                }
                Err(e) => {
                    last_err = e.with_prefix("ssh-tunnel");
                }
            }
        }
        for (idx, base) in self.ordered_candidates() {
            candidates.push(PeerCandidate {
                idx: Some(idx),
                base,
                host_override: None,
                token: self.token.clone(),
            });
        }
        if candidates.is_empty() {
            return Err(last_err);
        }

        let is_idempotent =
            method.eq_ignore_ascii_case("GET") || method.eq_ignore_ascii_case("HEAD");
        for PeerCandidate {
            idx: idx_opt,
            base,
            host_override,
            token: tok,
        } in candidates
        {
            let url = format!("{base}{path_and_query}");
            let started = Instant::now();
            let res = self
                .pool
                .request_json_with_host(
                    method,
                    &url,
                    host_override.as_deref(),
                    tok.as_deref(),
                    body,
                )
                .await;
            match res {
                Ok(val) => {
                    let sample = started.elapsed().as_millis().min((RTT_UNSET - 1) as u128) as u64;
                    self.pool.record_rtt_sample(sample);
                    if let Some(idx) = idx_opt {
                        *self
                            .active_endpoint_idx
                            .lock()
                            .unwrap_or_else(|p| p.into_inner()) = idx;
                    }
                    return Ok((base, val));
                }
                Err(PeerHttpError::Http { status, body })
                    if matches!(status, 400 | 404 | 409 | 422) =>
                {
                    let sample = started.elapsed().as_millis().min((RTT_UNSET - 1) as u128) as u64;
                    self.pool.record_rtt_sample(sample);
                    if let Some(idx) = idx_opt {
                        *self
                            .active_endpoint_idx
                            .lock()
                            .unwrap_or_else(|p| p.into_inner()) = idx;
                    }
                    return Err(PeerHttpError::Http { status, body });
                }
                Err(e) => {
                    // If the active SSH loopback tunnel transport broke on an idempotent call,
                    // bounce the tunnel once and retry before failing over.
                    if idx_opt.is_none()
                        && is_idempotent
                        && matches!(e, PeerHttpError::Transport(_))
                    {
                        if let Some(ref tun) = self.tunnel {
                            self.pool.clear_idle();
                            if let Ok(fresh_ep) = tun.reconnect().await {
                                let fresh_tok = self.token.clone().or(fresh_ep.token);
                                let fresh_url =
                                    format!("{}{path_and_query}", fresh_ep.local_endpoint);
                                let retry_start = Instant::now();
                                if let Ok(val) = self
                                    .pool
                                    .request_json_with_host(
                                        method,
                                        &fresh_url,
                                        Some(&fresh_ep.host_header),
                                        fresh_tok.as_deref(),
                                        body,
                                    )
                                    .await
                                {
                                    let sample = retry_start
                                        .elapsed()
                                        .as_millis()
                                        .min((RTT_UNSET - 1) as u128)
                                        as u64;
                                    self.pool.record_rtt_sample(sample);
                                    return Ok((fresh_ep.local_endpoint, val));
                                }
                            }
                        }
                    }
                    last_err = e.with_prefix(&base);
                }
            }
        }
        Err(last_err)
    }

    async fn request_json_with_headers(
        &self,
        method: &str,
        path_and_query: &str,
        body: Option<&serde_json::Value>,
        extra_headers: &[(&str, &str)],
    ) -> Result<(String, serde_json::Value), PeerHttpError> {
        if extra_headers.is_empty() {
            return self.request_json(method, path_and_query, body).await;
        }
        struct PeerCandidate {
            idx: Option<usize>,
            base: String,
            host_override: Option<String>,
            token: Option<String>,
        }
        let mut candidates: Vec<PeerCandidate> = Vec::new();
        let mut last_err = PeerHttpError::Transport("no peer endpoints configured".into());

        if let Some(ref tun) = self.tunnel {
            match tun.ensure_endpoint().await {
                Ok(ep) => {
                    let tok = self.token.clone().or(ep.token);
                    candidates.push(PeerCandidate {
                        idx: None,
                        base: ep.local_endpoint,
                        host_override: Some(ep.host_header),
                        token: tok,
                    });
                }
                Err(e) => {
                    last_err = e.with_prefix("ssh-tunnel");
                }
            }
        }
        for (idx, base) in self.ordered_candidates() {
            candidates.push(PeerCandidate {
                idx: Some(idx),
                base,
                host_override: None,
                token: self.token.clone(),
            });
        }
        if candidates.is_empty() {
            return Err(last_err);
        }

        let is_idempotent =
            method.eq_ignore_ascii_case("GET") || method.eq_ignore_ascii_case("HEAD");
        for PeerCandidate {
            idx: idx_opt,
            base,
            host_override,
            token: tok,
        } in candidates
        {
            let url = format!("{base}{path_and_query}");
            let started = Instant::now();
            let res = peer_http_json_with_headers(
                method,
                &url,
                host_override.as_deref(),
                tok.as_deref(),
                extra_headers,
                body,
                Duration::from_secs(6),
            )
            .await;
            match res {
                Ok(val) => {
                    let sample = started.elapsed().as_millis().min((RTT_UNSET - 1) as u128) as u64;
                    self.pool.record_rtt_sample(sample);
                    if let Some(idx) = idx_opt {
                        *self
                            .active_endpoint_idx
                            .lock()
                            .unwrap_or_else(|p| p.into_inner()) = idx;
                    }
                    return Ok((base, val));
                }
                Err(PeerHttpError::Http { status, body })
                    if matches!(status, 400 | 404 | 405 | 409 | 422) =>
                {
                    let sample = started.elapsed().as_millis().min((RTT_UNSET - 1) as u128) as u64;
                    self.pool.record_rtt_sample(sample);
                    if let Some(idx) = idx_opt {
                        *self
                            .active_endpoint_idx
                            .lock()
                            .unwrap_or_else(|p| p.into_inner()) = idx;
                    }
                    return Err(PeerHttpError::Http { status, body });
                }
                Err(e) => {
                    if idx_opt.is_none()
                        && is_idempotent
                        && matches!(e, PeerHttpError::Transport(_))
                    {
                        if let Some(ref tun) = self.tunnel {
                            self.pool.clear_idle();
                            if let Ok(fresh_ep) = tun.reconnect().await {
                                let fresh_tok = self.token.clone().or(fresh_ep.token);
                                let fresh_url =
                                    format!("{}{path_and_query}", fresh_ep.local_endpoint);
                                let retry_start = Instant::now();
                                if let Ok(val) = peer_http_json_with_headers(
                                    method,
                                    &fresh_url,
                                    Some(&fresh_ep.host_header),
                                    fresh_tok.as_deref(),
                                    extra_headers,
                                    body,
                                    Duration::from_secs(6),
                                )
                                .await
                                {
                                    let sample = retry_start
                                        .elapsed()
                                        .as_millis()
                                        .min((RTT_UNSET - 1) as u128)
                                        as u64;
                                    self.pool.record_rtt_sample(sample);
                                    return Ok((fresh_ep.local_endpoint, val));
                                }
                            }
                        }
                    }
                    last_err = e.with_prefix(&base);
                }
            }
        }
        Err(last_err)
    }

    async fn run_sync_inner(
        &self,
        display_name: &str,
        bypass_backoff: bool,
    ) -> Result<NodeSnapshot, String> {
        *self
            .last_display_name
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = display_name.to_string();
        let now_before = id::now_ms();
        if !bypass_backoff {
            let cb = self.circuit.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(until) = cb.active_backoff_until(now_before) {
                let rem = until.saturating_sub(now_before).div_ceil(1_000);
                return Err(cb
                    .last_error()
                    .map(|e| format!("{e} (backoff {rem}s)"))
                    .unwrap_or_else(|| format!("host {} in backoff ({rem}s)", self.host_id)));
            }
        }

        let sync_started = Instant::now();
        let (active_ep, env) = match self.request_json("GET", "/api/state", None).await {
            Ok(v) => v,
            Err(e) => {
                let msg = e.to_string();
                self.circuit
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .record_failure(id::now_ms(), msg.clone());
                return Err(msg);
            }
        };
        let data = env.get("data").unwrap_or(&env);
        let raw_sessions = data
            .get("sessions")
            .cloned()
            .unwrap_or(serde_json::Value::Array(Vec::new()));
        let parsed: Vec<SessionRecord> = match serde_json::from_value(raw_sessions) {
            Ok(p) => p,
            Err(e) => {
                let msg = format!("parse peer sessions: {e}");
                self.circuit
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .record_failure(id::now_ms(), msg.clone());
                return Err(msg);
            }
        };
        self.circuit
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .record_success();

        let mut qualified = Vec::with_capacity(parsed.len());
        for mut s in parsed {
            // Only import sessions local to that peer (prevent federation loops).
            if !s.is_local_host() {
                continue;
            }
            s.session_id = qualify_host_session(&self.host_id, &s.session_id);
            s.pane = s.pane.as_ref().map(|p| qualify_host_pane(&self.host_id, p));
            s.parent_session_id = s
                .parent_session_id
                .as_ref()
                .map(|p| qualify_host_session(&self.host_id, p));
            s.host_id = Some(self.host_id.clone());
            s.host_display_name = Some(display_name.to_string());
            qualified.push(s);
        }
        let elapsed_sync_ms = sync_started
            .elapsed()
            .as_millis()
            .min((RTT_UNSET - 1) as u128) as u64;
        self.last_sync_ms.store(elapsed_sync_ms, Ordering::Release);
        let now = id::now_ms();
        let count = qualified
            .iter()
            .filter(|s| !s.is_subagent && s.state != SessionState::Ended)
            .count();
        let live_pane_ids: HashSet<PaneId> = qualified
            .iter()
            .filter(|s| s.state != SessionState::Ended)
            .filter_map(|s| s.pane.clone())
            .collect();
        let peer_auto_suspend = data
            .get("hosts")
            .and_then(|v| v.as_array())
            .and_then(|arr| {
                arr.iter()
                    .find(|h| h.get("id").and_then(|x| x.as_str()) == Some(LOCAL_HOST_ID))
            })
            .and_then(|h| h.get("auto_suspend_idle_mins"))
            .and_then(|v| v.as_u64())
            .filter(|&m| m > 0);
        let handoff_statuses: BTreeMap<HandoffId, HandoffStatusEntry> = data
            .get("handoff_statuses")
            .cloned()
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default();
        Ok(NodeSnapshot {
            host: HostRecord {
                id: self.host_id.clone(),
                display_name: display_name.to_string(),
                kind: HostKind::Peer,
                status: HostStatus::Online,
                active_endpoint: Some(active_ep),
                last_seen_ms: Some(now),
                error: None,
                session_count: count,
                rtt_ms: self.pool.rtt_ms(),
                sync_ms: Some(elapsed_sync_ms),
                next_retry_ms: None,
                retry_paused: false,
                has_ssh_target: self.tunnel.is_some(),
                auto_suspend_idle_mins: peer_auto_suspend,
                available_agents: Vec::new(),
            },
            sessions: qualified,
            live_pane_ids,
            events: Vec::new(),
            output_deltas: Vec::new(),
            handoff_statuses,
        })
    }
}

impl NodeProvider for PeerDaemonNodeProvider {
    fn host_id(&self) -> &HostId {
        &self.host_id
    }
    fn kind(&self) -> HostKind {
        HostKind::Peer
    }
    fn default_display_name(&self) -> &str {
        &self.default_display_name
    }
    fn notify_ownership(&self) -> NotifyOwnership {
        self.ownership
    }

    fn sync_with_claimed<'a>(
        &'a self,
        display_name: &'a str,
        _claimed_external_ids: &'a HashSet<String>,
    ) -> BoxFuture<'a, Result<NodeSnapshot, String>> {
        Box::pin(async move { self.run_sync_inner(display_name, false).await })
    }

    fn list_tmux_sessions(&self) -> BoxFuture<'_, Result<Vec<String>, ApiError>> {
        Box::pin(async move {
            {
                let cb = self.circuit.lock().unwrap_or_else(|p| p.into_inner());
                cb.fast_fail_if_offline(&self.host_id, id::now_ms())?;
            }
            let (_, env) = self
                .request_json("GET", "/api/tmux/sessions", None)
                .await
                .map_err(|e| e.into_api_error("peer list_tmux_sessions failed"))?;
            let data = env.get("data").unwrap_or(&env);
            let raw = data
                .get("sessions")
                .cloned()
                .unwrap_or(serde_json::Value::Array(Vec::new()));
            serde_json::from_value(raw)
                .map_err(|e| ApiError::internal(format!("decode peer tmux sessions: {e}")))
        })
    }

    fn spawn_session<'a>(
        &'a self,
        display_name: &'a str,
        req: &'a RemoteSpawnReq,
    ) -> BoxFuture<'a, Result<RemoteSpawnOutcome, ApiError>> {
        Box::pin(async move {
            // Proxy to peer `/api/sessions/spawn` strictly WITHOUT `host_id` to prevent federation loops.
            let mut body = serde_json::Map::new();
            body.insert(
                "agent".into(),
                serde_json::to_value(req.agent)
                    .map_err(|e| ApiError::internal(format!("encode agent: {e}")))?,
            );
            if let Some(pr) = req
                .project_root
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                body.insert("project_root".into(), Value::String(pr.to_string()));
            }
            if !req.tmux_session.trim().is_empty() {
                body.insert(
                    "tmux_session".into(),
                    Value::String(req.tmux_session.trim().to_string()),
                );
            }
            if let Some(m) = req
                .model
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                body.insert("model".into(), Value::String(m.to_string()));
            }
            if let Some(e) = req.effort {
                body.insert("effort".into(), Value::String(e.as_str().to_string()));
            }
            if let Some(st) = req
                .service_tier
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                body.insert("service_tier".into(), Value::String(st.to_string()));
            }
            if let Some(ref orch) = req.agy_orchestrator {
                body.insert(
                    "agy_orchestrator".into(),
                    serde_json::to_value(orch)
                        .map_err(|e| ApiError::internal(format!("encode agy_orchestrator: {e}")))?,
                );
            }
            if let Some(pm) = req
                .permission_mode
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                body.insert("permission_mode".into(), Value::String(pm.to_string()));
            }
            if let Some(sb) = req
                .codex_sandbox
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                body.insert("codex_sandbox".into(), Value::String(sb.to_string()));
            }
            if let Some(ap) = req
                .codex_approval
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                body.insert("codex_approval".into(), Value::String(ap.to_string()));
            }
            if req.codex_web_search {
                body.insert("codex_web_search".into(), Value::Bool(true));
            }
            if let Some(p) = req
                .prompt
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                body.insert("prompt".into(), Value::String(p.to_string()));
            }
            if let Some(n) = req
                .window_name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                body.insert("name".into(), Value::String(n.to_string()));
            }
            if req.create_dir {
                body.insert("create_dir".into(), Value::Bool(true));
            }
            if req.auto_spawned {
                body.insert("auto_spawned".into(), Value::Bool(true));
            }

            let (_, env) = self
                .request_json("POST", "/api/sessions/spawn", Some(&Value::Object(body)))
                .await
                .map_err(|e| e.into_api_error("peer spawn failed"))?;
            self.circuit
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .record_success();
            let mut data = env.get("data").cloned().unwrap_or(env);
            let raw_sid = data
                .get("session_id")
                .and_then(Value::as_str)
                .ok_or_else(|| ApiError::internal("peer spawn response missing session_id"))?
                .to_string();
            let raw_pane = data
                .get("pane_id")
                .and_then(Value::as_str)
                .map(str::to_string);
            let qualified_sid = qualify_host_session(&self.host_id, &SessionId::new(&raw_sid));
            let qualified_pane = raw_pane
                .as_deref()
                .map(|p| qualify_host_pane(&self.host_id, &PaneId::new(p)));

            if let Some(obj) = data.as_object_mut() {
                obj.insert("session_id".into(), Value::String(qualified_sid.0.clone()));
                if let Some(ref qp) = qualified_pane {
                    obj.insert("pane_id".into(), Value::String(qp.0.clone()));
                }
                obj.insert("host_id".into(), Value::String(self.host_id.0.clone()));
            }

            let now = id::now_ms();
            let session = SessionRecord {
                session_id: qualified_sid,
                agent: req.agent,
                custom_agent: None,
                pane: qualified_pane,
                pane_resolution: PaneResolution::Env,
                cwd: data.get("cwd").and_then(Value::as_str).map(str::to_string),
                git_root: None,
                model: data
                    .get("model")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                effort: data
                    .get("effort")
                    .and_then(Value::as_str)
                    .map(str::to_string),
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
                tmux_target: data
                    .get("tmux_target")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                tmux_label: data
                    .get("tmux_label")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                discovered_only: true,
                transcript_path: None,
                metrics: None,
                host_id: Some(self.host_id.clone()),
                host_display_name: Some(display_name.to_string()),
                mux_kind: Some("tmux".to_string()),
                resume_id: None,
                suspended_at_ms: None,
                recovery: None,
                service_tier: data
                    .get("service_tier")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .or_else(|| {
                        (req.agent == AgentKind::Codex)
                            .then(|| {
                                req.service_tier
                                    .as_deref()
                                    .and_then(starfane_adapters::normalize_codex_service_tier)
                                    .map(str::to_string)
                            })
                            .flatten()
                    }),
                agy_orchestrator: data
                    .get("agy_orchestrator")
                    .cloned()
                    .and_then(|v| serde_json::from_value(v).ok())
                    .or_else(|| {
                        (req.agent == AgentKind::Agy)
                            .then(|| req.agy_orchestrator.clone())
                            .flatten()
                    }),
                rollover_from: None,
                rollover_to: None,
            };
            Ok(RemoteSpawnOutcome {
                session,
                response: data,
            })
        })
    }

    fn stage_input_files<'a>(
        &'a self,
        files: &'a [(String, PathBuf)],
    ) -> BoxFuture<'a, Result<HashMap<PathBuf, String>, ApiError>> {
        Box::pin(async move {
            let mut mapped = HashMap::with_capacity(files.len());
            for (raw_name, local_path) in files {
                let safe_name = validate_stage_filename(raw_name)?;
                let lp = local_path.clone();
                let bytes = tokio::task::spawn_blocking(move || std::fs::read(&lp))
                    .await
                    .map_err(|e| ApiError::internal(format!("read peer upload join: {e}")))?
                    .map_err(|e| {
                        ApiError::bad_request(format!(
                            "cannot read input file {}: {e}",
                            local_path.display()
                        ))
                    })?;
                if bytes.is_empty() || bytes.len() > MAX_IMAGE_BYTES {
                    return Err(ApiError::bad_request(format!(
                        "input file {} has invalid size ({} bytes)",
                        local_path.display(),
                        bytes.len()
                    )));
                }
                let Some((mime, _ext)) = detect_image_magic(&bytes) else {
                    // Peer `/api/uploads/image` handles images; skip non-image files cleanly.
                    continue;
                };
                let cache_key = (safe_name.clone(), bytes.len() as u64, fnv1a_64(&bytes));
                if let Some(hit) = self
                    .staged_cache
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .get(&cache_key)
                {
                    mapped.insert(local_path.clone(), hit.to_string());
                    continue;
                }
                let data_base64 = encode_base64(&bytes);
                let body = serde_json::json!({
                    "filename": safe_name,
                    "mime": mime,
                    "data_base64": data_base64,
                });
                let (_, env) = self
                    .request_json("POST", "/api/uploads/image", Some(&body))
                    .await
                    .map_err(|e| e.into_api_error("peer image upload failed"))?;
                let data = env.get("data").unwrap_or(&env);
                let peer_path = data
                    .get("path")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| ApiError::internal("peer image upload missing path"))?
                    .to_string();
                self.staged_cache
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .insert(cache_key, peer_path.clone());
                mapped.insert(local_path.clone(), peer_path);
            }
            Ok(mapped)
        })
    }

    fn probe_now(&self) -> BoxFuture<'_, Result<HostProbeOutcome, ApiError>> {
        Box::pin(async move {
            self.circuit
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .reset_for_probe();
            let display = self
                .last_display_name
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone();
            match self.run_sync_inner(&display, true).await {
                Ok(snap) => Ok(HostProbeOutcome {
                    host_id: self.host_id.clone(),
                    status: snap.host.status,
                    rtt_ms: snap.host.rtt_ms,
                    next_retry_ms: snap.host.next_retry_ms,
                    retry_paused: snap.host.retry_paused,
                    error: None,
                    snapshot: Some(snap),
                }),
                Err(err) => {
                    let cb = self.circuit.lock().unwrap_or_else(|p| p.into_inner());
                    Ok(HostProbeOutcome {
                        host_id: self.host_id.clone(),
                        status: cb.status(),
                        rtt_ms: self.rtt_ms(),
                        next_retry_ms: cb.next_retry_ms(),
                        retry_paused: cb.is_retry_paused(),
                        error: Some(err),
                        snapshot: None,
                    })
                }
            }
        })
    }

    fn rtt_ms(&self) -> Option<u64> {
        self.pool.rtt_ms()
    }

    fn sync_ms(&self) -> Option<u64> {
        let v = self.last_sync_ms.load(Ordering::Acquire);
        (v != RTT_UNSET).then_some(v)
    }

    fn next_retry_ms(&self) -> Option<u64> {
        self.circuit
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .next_retry_ms()
    }

    fn circuit_status(&self) -> HostStatus {
        self.circuit
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .status()
    }

    fn is_retry_paused(&self) -> bool {
        self.circuit
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_retry_paused()
    }

    fn set_retry_paused(&self, paused: bool) {
        let mut cb = self.circuit.lock().unwrap_or_else(|p| p.into_inner());
        if paused {
            cb.pause_retry();
        } else {
            cb.reset_for_probe();
        }
    }

    fn spawn_push_watcher(
        &self,
        tx: tokio::sync::mpsc::UnboundedSender<HostPushSignal>,
    ) -> Option<tokio::task::JoinHandle<()>> {
        if !self.push_watch || (self.endpoints.is_empty() && self.tunnel.is_none()) {
            return None;
        }
        let host_id = self.host_id.clone();
        let static_endpoints = self.endpoints.clone();
        let cfg_token = self.token.clone();
        let tunnel = self.tunnel.clone();
        let circuit = self.circuit.clone();
        let pool = self.pool.clone();

        Some(tokio::spawn(async move {
            const TUNNEL_BACKOFF_SECS: &[u64] = &[1, 2, 5, 15];
            let mut tun_backoff_idx = 0usize;
            let mut last_event_id: Option<String> = None;

            while !tx.is_closed() {
                if circuit
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .is_retry_paused()
                {
                    return;
                }
                let mut sse_endpoints: Vec<PeerSseEndpoint> = Vec::new();
                let mut using_tunnel = false;
                if let Some(ref tun) = tunnel {
                    match tun.ensure_endpoint().await {
                        Ok(ep) => {
                            tun_backoff_idx = 0;
                            using_tunnel = true;
                            let tok = cfg_token.clone().or(ep.token);
                            sse_endpoints.push(
                                PeerSseEndpoint::new(ep.local_endpoint, tok)
                                    .with_host_override(Some(ep.host_header)),
                            );
                        }
                        Err(e) => {
                            log::debug!("peer {host_id} SSH tunnel bootstrap pending: {e}");
                        }
                    }
                }
                for base in &static_endpoints {
                    sse_endpoints.push(PeerSseEndpoint::new(base.clone(), cfg_token.clone()));
                }
                if sse_endpoints.is_empty() {
                    let delay = Duration::from_secs(
                        TUNNEL_BACKOFF_SECS
                            .get(tun_backoff_idx)
                            .copied()
                            .unwrap_or(15),
                    );
                    if tun_backoff_idx + 1 < TUNNEL_BACKOFF_SECS.len() {
                        tun_backoff_idx += 1;
                    }
                    tokio::select! {
                        _ = tokio::time::sleep(delay) => continue,
                        _ = tx.closed() => return,
                    }
                }

                let subscriber = PeerSseSubscriber::with_endpoints(sse_endpoints)
                    .with_initial_last_event_id(last_event_id.clone());
                let sub_ref = subscriber.clone();
                let (sig_tx, mut sig_rx) = tokio::sync::mpsc::unbounded_channel();
                let runner = subscriber.spawn_signals(sig_tx);

                let mut consecutive_disconnects = 0u32;
                let mut need_tunnel_bounce = false;
                while let Some(sig) = tokio::select! {
                    s = sig_rx.recv() => s,
                    _ = tx.closed() => None,
                } {
                    match sig {
                        PeerSseSignal::Connected { reconnected, .. } => {
                            consecutive_disconnects = 0;
                            circuit
                                .lock()
                                .unwrap_or_else(|p| p.into_inner())
                                .record_success();
                            let push = if reconnected {
                                HostPushSignal::Reconnect
                            } else {
                                HostPushSignal::FullSync
                            };
                            if tx.send(push).is_err() {
                                break;
                            }
                        }
                        PeerSseSignal::Frame(frame) => {
                            if let Some(ref fid) = frame.id {
                                last_event_id = Some(fid.clone());
                            }
                            if frame.is_ping() {
                                continue;
                            }
                            if frame.is_resync() {
                                if tx.send(HostPushSignal::FullSync).is_err() {
                                    break;
                                }
                                continue;
                            }
                            match frame.parse_daemon_event() {
                                Ok(ev) => {
                                    // Filter out federated (non-local) sessions on the peer to prevent loops.
                                    if let DaemonEvent::Session { ref session, .. } = ev {
                                        if !session.is_local_host() {
                                            continue;
                                        }
                                    }
                                    if tx.send(HostPushSignal::PeerEvent(ev)).is_err() {
                                        break;
                                    }
                                }
                                Err(e) => {
                                    log::debug!(
                                        "peer {host_id} ignored unparsed SSE frame event={:?}: {e}",
                                        frame.event
                                    );
                                }
                            }
                        }
                        PeerSseSignal::Disconnected { error, .. } => {
                            consecutive_disconnects = consecutive_disconnects.saturating_add(1);
                            log::debug!(
                                "peer {host_id} SSE disconnected (#{consecutive_disconnects}): {error}"
                            );
                            if using_tunnel && consecutive_disconnects >= 2 {
                                need_tunnel_bounce = true;
                                break;
                            }
                        }
                    }
                }

                if let Some(lid) = sub_ref.last_event_id() {
                    last_event_id = Some(lid);
                }
                runner.abort();
                if tx.is_closed() {
                    return;
                }
                if need_tunnel_bounce {
                    if let Some(ref tun) = tunnel {
                        pool.clear_idle();
                        let _ = tun.reconnect().await;
                    }
                }
            }
        }))
    }

    fn capture_pane<'a>(
        &'a self,
        local_pane: &'a PaneId,
        req: &'a CaptureRequest,
    ) -> BoxFuture<'a, Result<PanePreview, ApiError>> {
        let mut qs = format!("lines={}", req.lines);
        if req.all {
            qs.push_str("&all=1");
        }
        if let Some(before) = req.before_line {
            qs.push_str(&format!("&before_line={before}"));
        }
        let encoded_pane = pct_encode(local_pane.as_str());
        let path = format!("/api/panes/{encoded_pane}/preview?{qs}");
        let host_id = self.host_id.clone();
        Box::pin(async move {
            {
                let cb = self.circuit.lock().unwrap_or_else(|p| p.into_inner());
                cb.fast_fail_if_offline(&self.host_id, id::now_ms())?;
            }
            let (_, env) = self
                .request_json("GET", &path, None)
                .await
                .map_err(|e| e.into_api_error("peer preview failed"))?;
            let data = env.get("data").cloned().unwrap_or(env);
            let mut preview: PanePreview = serde_json::from_value(data)
                .map_err(|e| ApiError::internal(format!("decode peer preview: {e}")))?;
            preview.pane_id = qualify_host_pane(&host_id, &preview.pane_id);
            Ok(preview)
        })
    }

    fn resize_pane<'a>(
        &'a self,
        local_pane: &'a PaneId,
        cols: u16,
        rows: Option<u16>,
    ) -> BoxFuture<'a, Result<starfane_tmux::PaneResizeOutcome, ApiError>> {
        let encoded_pane = pct_encode(local_pane.as_str());
        let path = format!("/api/panes/{encoded_pane}/resize");
        let cols = cols.clamp(60, 240);
        let rows = rows.map(|r| r.clamp(20, 80));
        Box::pin(async move {
            {
                let cb = self.circuit.lock().unwrap_or_else(|p| p.into_inner());
                cb.fast_fail_if_offline(&self.host_id, id::now_ms())?;
            }
            let body = serde_json::json!({ "cols": cols, "rows": rows });
            let (_, env) = self
                .request_json("POST", &path, Some(&body))
                .await
                .map_err(|e| e.into_api_error("peer resize failed"))?;
            let data = env.get("data").cloned().unwrap_or(env);
            serde_json::from_value(data)
                .map_err(|e| ApiError::internal(format!("decode peer resize: {e}")))
        })
    }

    fn list_codex_threads<'a>(
        &'a self,
        query: Option<&'a str>,
        limit: usize,
        include_archived: bool,
    ) -> BoxFuture<'a, Result<Vec<crate::core::codex_history::CodexThreadItem>, ApiError>> {
        let mut qs = format!("limit={}", limit.clamp(1, 100));
        if let Some(q) = query.map(str::trim).filter(|s| !s.is_empty()) {
            qs.push_str(&format!("&q={}", pct_encode(q)));
        }
        if include_archived {
            qs.push_str("&include_archived=1");
        }
        let path = format!("/api/codex/threads?{qs}");
        Box::pin(async move {
            {
                let cb = self.circuit.lock().unwrap_or_else(|p| p.into_inner());
                cb.fast_fail_if_offline(&self.host_id, id::now_ms())?;
            }
            let (_, env) = self
                .request_json("GET", &path, None)
                .await
                .map_err(|e| e.into_api_error("peer codex threads failed"))?;
            let data = env.get("data").cloned().unwrap_or(env);
            let resp: crate::core::codex_history::CodexThreadsResponse =
                serde_json::from_value(data)
                    .map_err(|e| ApiError::internal(format!("decode peer codex threads: {e}")))?;
            Ok(resp.threads)
        })
    }

    fn resume_codex_thread<'a>(
        &'a self,
        _host_display_name: &'a str,
        req: &'a crate::core::codex_history::ResumeCodexThreadRequest,
    ) -> BoxFuture<'a, Result<RemoteResumeCodexOutcome, ApiError>> {
        let mut body_req = req.clone();
        body_req.host_id = None;
        let host_id = self.host_id.clone();
        Box::pin(async move {
            {
                let cb = self.circuit.lock().unwrap_or_else(|p| p.into_inner());
                cb.fast_fail_if_offline(&self.host_id, id::now_ms())?;
            }
            let body = serde_json::to_value(&body_req)
                .map_err(|e| ApiError::internal(format!("encode peer codex resume: {e}")))?;
            let (_, env) = self
                .request_json("POST", "/api/codex/threads/resume", Some(&body))
                .await
                .map_err(|e| e.into_api_error("peer codex resume failed"))?;
            let mut data = env.get("data").cloned().unwrap_or(env);
            if let Some(obj) = data.as_object_mut() {
                if let Some(sid) = obj
                    .get("session_id")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                {
                    if !sid.starts_with(&format!("{}:", host_id.as_str())) {
                        obj.insert(
                            "session_id".into(),
                            Value::String(format!("{}:{sid}", host_id.as_str())),
                        );
                    }
                }
                obj.insert("host_id".into(), Value::String(host_id.0.clone()));
            }
            Ok(RemoteResumeCodexOutcome {
                session: None,
                response: data,
            })
        })
    }

    fn codex_doctor(
        &self,
    ) -> BoxFuture<'_, Result<crate::core::codex_history::CodexDoctorResponse, ApiError>> {
        let host_id = self.host_id.0.clone();
        Box::pin(async move {
            {
                let cb = self.circuit.lock().unwrap_or_else(|p| p.into_inner());
                cb.fast_fail_if_offline(&self.host_id, id::now_ms())?;
            }
            let (_, env) = self
                .request_json("GET", "/api/doctor/codex", None)
                .await
                .map_err(|e| e.into_api_error("peer codex doctor failed"))?;
            let data = env.get("data").cloned().unwrap_or(env);
            let mut resp: crate::core::codex_history::CodexDoctorResponse =
                serde_json::from_value(data)
                    .map_err(|e| ApiError::internal(format!("decode peer codex doctor: {e}")))?;
            resp.host_id = host_id;
            Ok(resp)
        })
    }

    fn fetch_transcript<'a>(
        &'a self,
        remote_session: &'a SessionId,
        query: &'a TranscriptQuery,
    ) -> BoxFuture<'a, Result<TranscriptResponse, ApiError>> {
        let mut qs = format!("limit={}", query.limit);
        if query.all {
            qs.push_str("&all=1");
        }
        if let Some(before) = query.before {
            qs.push_str(&format!("&before={before}"));
        }
        let encoded_sid = pct_encode(remote_session.as_str());
        let path = format!("/api/sessions/{encoded_sid}/transcript?{qs}");
        Box::pin(async move {
            {
                let cb = self.circuit.lock().unwrap_or_else(|p| p.into_inner());
                cb.fast_fail_if_offline(&self.host_id, id::now_ms())?;
            }
            let (_, env) = self
                .request_json("GET", &path, None)
                .await
                .map_err(|e| e.into_api_error("peer transcript failed"))?;
            let data = env.get("data").cloned().unwrap_or(env);
            serde_json::from_value(data)
                .map_err(|e| ApiError::internal(format!("decode peer transcript: {e}")))
        })
    }

    fn dispatch_interactive<'a>(
        &'a self,
        remote_session: Option<&'a SessionId>,
        local_pane: &'a PaneId,
        text: &'a str,
        settle_ms: u64,
    ) -> BoxFuture<'a, Result<DeliveryReport, ApiError>> {
        self.dispatch_interactive_with_attachments(remote_session, local_pane, text, &[], settle_ms)
    }

    fn dispatch_interactive_with_attachments<'a>(
        &'a self,
        remote_session: Option<&'a SessionId>,
        local_pane: &'a PaneId,
        text: &'a str,
        attachments: &'a [starfane_proto::PasteAttachment],
        _settle_ms: u64,
    ) -> BoxFuture<'a, Result<DeliveryReport, ApiError>> {
        let target = match remote_session {
            Some(sid) => serde_json::json!({
                "type": "session",
                "id": sid.as_str(),
            }),
            None => serde_json::json!({
                "type": "pane",
                "id": local_pane.as_str(),
            }),
        };
        let mut body = serde_json::json!({
            "target": target,
            "text": text,
            "interactive": true,
        });
        if !attachments.is_empty() {
            if let Some(obj) = body.as_object_mut() {
                obj.insert(
                    "attachments".into(),
                    serde_json::to_value(attachments).unwrap_or(Value::Array(Vec::new())),
                );
            }
        }
        let host_id = self.host_id.clone();
        let qualified_pane = qualify_host_pane(&self.host_id, local_pane);
        Box::pin(async move {
            let (_, env) = self
                .request_json("POST", "/api/dispatch", Some(&body))
                .await
                .map_err(|e| e.into_api_error("peer dispatch failed"))?;
            let data = env.get("data").cloned().unwrap_or(env);
            let mut report: DeliveryReport = serde_json::from_value(data)
                .map_err(|e| ApiError::internal(format!("decode peer dispatch report: {e}")))?;
            report.pane = Some(match report.pane {
                Some(p) => qualify_host_pane(&host_id, &p),
                None => qualified_pane,
            });
            Ok(report)
        })
    }

    fn fetch_model_catalog(
        &self,
    ) -> BoxFuture<'_, Result<crate::core::models::ModelCatalog, ApiError>> {
        self.fetch_model_catalog_with_refresh(false)
    }

    fn fetch_model_catalog_with_refresh(
        &self,
        force_refresh: bool,
    ) -> BoxFuture<'_, Result<crate::core::models::ModelCatalog, ApiError>> {
        let path = if force_refresh {
            "/api/models?refresh=1"
        } else {
            "/api/models"
        };
        Box::pin(async move {
            {
                let cb = self.circuit.lock().unwrap_or_else(|p| p.into_inner());
                cb.fast_fail_if_offline(&self.host_id, id::now_ms())?;
            }
            let (_, env) = self
                .request_json("GET", path, None)
                .await
                .map_err(|e| e.into_api_error("peer model catalog failed"))?;
            let data = env.get("data").cloned().unwrap_or(env);
            serde_json::from_value(data)
                .map_err(|e| ApiError::internal(format!("decode peer model catalog: {e}")))
        })
    }

    fn fetch_slash_commands(
        &self,
        agent: Option<AgentKind>,
    ) -> BoxFuture<'_, Result<crate::core::slash::SlashCommandsResponse, ApiError>> {
        let path = match agent {
            Some(a) => format!("/api/slash-commands?agent={}", a.as_str()),
            None => "/api/slash-commands".to_string(),
        };
        Box::pin(async move {
            {
                let cb = self.circuit.lock().unwrap_or_else(|p| p.into_inner());
                cb.fast_fail_if_offline(&self.host_id, id::now_ms())?;
            }
            let (_, env) = self
                .request_json("GET", &path, None)
                .await
                .map_err(|e| e.into_api_error("peer slash commands failed"))?;
            let data = env.get("data").cloned().unwrap_or(env);
            serde_json::from_value(data)
                .map_err(|e| ApiError::internal(format!("decode peer slash commands: {e}")))
        })
    }

    fn probe_agent_versions(
        &self,
    ) -> BoxFuture<'_, Result<crate::core::agent_upgrade::RawHostAgentProbe, ApiError>> {
        Box::pin(async move {
            {
                let cb = self.circuit.lock().unwrap_or_else(|p| p.into_inner());
                cb.fast_fail_if_offline(&self.host_id, id::now_ms())?;
            }
            let (_, env) = self
                .request_json(
                    "GET",
                    "/api/agents/versions?host=local&refresh=1&skip_upstream=1",
                    None,
                )
                .await
                .map_err(|e| e.into_api_error("peer agent versions probe failed"))?;
            let data = env.get("data").cloned().unwrap_or(env);
            let inv: crate::core::agent_upgrade::AgentVersionsInventory =
                serde_json::from_value(data)
                    .map_err(|e| ApiError::internal(format!("decode peer agent versions: {e}")))?;
            let mut out = crate::core::agent_upgrade::RawHostAgentProbe::default();
            if let Some(host) = inv.hosts.into_iter().next() {
                if let Some(err) = host.error {
                    return Err(ApiError::new(
                        ErrorCode::Unavailable,
                        format!("peer local agent probe failed: {err}"),
                    ));
                }
                out.platform = host.platform;
                for entry in host.agents {
                    let mut raw = crate::core::agent_upgrade::RawAgentProbeEntry {
                        binary_path: entry.binary_path,
                        resolved_path: entry.resolved_path,
                        version: entry.current_version,
                        shadow_paths: Vec::new(),
                    };
                    if let Some(w) = entry.duplicate_install_warning {
                        raw.shadow_paths.push(w);
                    }
                    out.entries.insert(entry.agent, raw);
                }
            } else {
                return Err(ApiError::new(
                    ErrorCode::Unavailable,
                    "peer returned empty agent inventory",
                ));
            }
            Ok(out)
        })
    }

    fn start_peer_agent_upgrade<'a>(
        &'a self,
        req: &'a crate::core::agent_upgrade::AgentUpgradeRequest,
    ) -> BoxFuture<'a, Result<crate::core::agent_upgrade::AgentUpgradeJob, ApiError>> {
        let body = serde_json::to_value(req).unwrap_or_default();
        Box::pin(async move {
            {
                let cb = self.circuit.lock().unwrap_or_else(|p| p.into_inner());
                cb.fast_fail_if_offline(&self.host_id, id::now_ms())?;
            }
            let (_, env) = self
                .request_json("POST", "/api/agents/upgrade", Some(&body))
                .await
                .map_err(|e| e.into_api_error("peer start agent upgrade failed"))?;
            let data = env.get("data").cloned().unwrap_or(env);
            serde_json::from_value(data)
                .map_err(|e| ApiError::internal(format!("decode peer agent upgrade job: {e}")))
        })
    }

    fn get_peer_agent_upgrade_job<'a>(
        &'a self,
        job_id: &'a str,
    ) -> BoxFuture<'a, Result<crate::core::agent_upgrade::AgentUpgradeJob, ApiError>> {
        let path = format!("/api/agents/upgrades/{}", pct_encode(job_id));
        Box::pin(async move {
            {
                let cb = self.circuit.lock().unwrap_or_else(|p| p.into_inner());
                cb.fast_fail_if_offline(&self.host_id, id::now_ms())?;
            }
            let (_, env) = self
                .request_json("GET", &path, None)
                .await
                .map_err(|e| e.into_api_error("peer poll agent upgrade job failed"))?;
            let data = env.get("data").cloned().unwrap_or(env);
            serde_json::from_value(data)
                .map_err(|e| ApiError::internal(format!("decode peer agent upgrade job: {e}")))
        })
    }

    fn session_metrics<'a>(
        &'a self,
        remote_session: &'a SessionId,
    ) -> BoxFuture<'a, Result<Option<SessionMetrics>, ApiError>> {
        let encoded_sid = pct_encode(remote_session.as_str());
        let path = format!("/api/sessions/{encoded_sid}/metrics");
        Box::pin(async move {
            {
                let cb = self.circuit.lock().unwrap_or_else(|p| p.into_inner());
                cb.fast_fail_if_offline(&self.host_id, id::now_ms())?;
            }
            let (_, env) = self
                .request_json("GET", &path, None)
                .await
                .map_err(|e| e.into_api_error("peer session metrics failed"))?;
            let data = env.get("data").cloned().unwrap_or(env);
            serde_json::from_value(data)
                .map_err(|e| ApiError::internal(format!("decode peer session metrics: {e}")))
        })
    }

    fn focus_pane<'a>(
        &'a self,
        remote_session: &'a SessionId,
        _local_pane: &'a PaneId,
    ) -> BoxFuture<'a, Result<serde_json::Value, ApiError>> {
        let encoded_sid = pct_encode(remote_session.as_str());
        let path = format!("/api/sessions/{encoded_sid}/focus");
        Box::pin(async move {
            let (_, env) = self
                .request_json("POST", &path, Some(&serde_json::json!({})))
                .await
                .map_err(|e| e.into_api_error("peer focus failed"))?;
            Ok(env.get("data").cloned().unwrap_or(env))
        })
    }

    fn close_pane<'a>(
        &'a self,
        remote_session: &'a SessionId,
        _local_pane: &'a PaneId,
    ) -> BoxFuture<'a, Result<serde_json::Value, ApiError>> {
        let encoded_sid = pct_encode(remote_session.as_str());
        let path = format!("/api/sessions/{encoded_sid}/close");
        Box::pin(async move {
            let (_, env) = self
                .request_json("POST", &path, Some(&serde_json::json!({})))
                .await
                .map_err(|e| e.into_api_error("peer close failed"))?;
            Ok(env.get("data").cloned().unwrap_or(env))
        })
    }

    fn send_key<'a>(
        &'a self,
        remote_session: &'a SessionId,
        local_pane: &'a PaneId,
        key: &'a str,
    ) -> BoxFuture<'a, Result<(), ApiError>> {
        let keys_owned = vec![key.to_string()];
        Box::pin(async move {
            self.send_keys_and_text(remote_session, local_pane, &keys_owned, None, false)
                .await
        })
    }

    fn send_keys_and_text<'a>(
        &'a self,
        remote_session: &'a SessionId,
        _local_pane: &'a PaneId,
        keys: &'a [String],
        text: Option<&'a str>,
        submit_text: bool,
    ) -> BoxFuture<'a, Result<(), ApiError>> {
        let encoded_sid = pct_encode(remote_session.as_str());
        let path = format!("/api/sessions/{encoded_sid}/key");
        let keys_owned = keys.to_vec();
        let text_owned = text
            .map(|raw| raw.replace('\r', ""))
            .filter(|t| !t.is_empty());
        Box::pin(async move {
            if keys_owned.len() > 16 {
                return Err(ApiError::bad_request(format!(
                    "too many interactive keys in batch ({}); max is 16",
                    keys_owned.len()
                )));
            }
            if keys_owned.is_empty() && text_owned.is_none() {
                return Err(ApiError::bad_request(
                    "interactive key request requires at least one key or non-empty text",
                ));
            }
            for k in &keys_owned {
                validate_interactive_key(k).map_err(|e| ApiError::bad_request(e.to_string()))?;
            }
            if let Some(ref t) = text_owned {
                validate_interactive_text(t).map_err(|e| ApiError::bad_request(e.to_string()))?;
                if t.chars().count() > 2000 {
                    return Err(ApiError::bad_request(
                        "interactive Write-in text exceeds 2000 chars",
                    ));
                }
            }
            let body = if keys_owned.len() == 1 && text_owned.is_none() {
                serde_json::json!({ "key": keys_owned[0] })
            } else {
                serde_json::json!({
                    "keys": keys_owned,
                    "text": text_owned,
                    "submit_text": submit_text,
                })
            };
            let _ = self
                .request_json("POST", &path, Some(&body))
                .await
                .map_err(|e| e.into_api_error("peer send_key failed"))?;
            Ok(())
        })
    }

    fn suspend_pane<'a>(
        &'a self,
        remote_session: &'a SessionId,
        local_pane: &'a PaneId,
        _cwd: Option<&'a str>,
        _waiter_script: &'a str,
        allow_fresh: bool,
    ) -> BoxFuture<'a, Result<PaneId, ApiError>> {
        let encoded_sid = pct_encode(remote_session.as_str());
        let path = format!("/api/sessions/{encoded_sid}/suspend");
        let fallback_pane = local_pane.clone();
        Box::pin(async move {
            let (_, env) = self
                .request_json(
                    "POST",
                    &path,
                    Some(&serde_json::json!({ "allow_fresh": allow_fresh })),
                )
                .await
                .map_err(|e| e.into_api_error("peer suspend failed"))?;
            let pane_str = env
                .pointer("/data/pane")
                .or_else(|| env.pointer("/data/session/pane"))
                .or_else(|| env.get("pane"))
                .and_then(Value::as_str)
                .map(|s| starfane_tmux::split_host_prefix(s).1.to_string());
            Ok(pane_str.map(PaneId::new).unwrap_or(fallback_pane))
        })
    }

    fn wake_suspended_pane<'a>(
        &'a self,
        remote_session: &'a SessionId,
        local_pane: &'a PaneId,
    ) -> BoxFuture<'a, Result<PaneId, ApiError>> {
        let encoded_sid = pct_encode(remote_session.as_str());
        let path = format!("/api/sessions/{encoded_sid}/resume");
        let fallback_pane = local_pane.clone();
        Box::pin(async move {
            let (_, env) = self
                .request_json("POST", &path, Some(&serde_json::json!({})))
                .await
                .map_err(|e| e.into_api_error("peer resume failed"))?;
            let pane_str = env
                .pointer("/data/pane")
                .or_else(|| env.pointer("/data/session/pane"))
                .or_else(|| env.get("pane"))
                .and_then(Value::as_str)
                .map(|s| starfane_tmux::split_host_prefix(s).1.to_string());
            Ok(pane_str.map(PaneId::new).unwrap_or(fallback_pane))
        })
    }

    fn switch_session_model<'a>(
        &'a self,
        remote_session: &'a SessionId,
        req: &'a crate::core::model_switch::SwitchModelRequest,
    ) -> BoxFuture<'a, Result<crate::core::model_switch::SwitchModelResponse, ApiError>> {
        let encoded_sid = pct_encode(remote_session.as_str());
        let path = format!("/api/sessions/{encoded_sid}/model");
        let req_clone = req.clone();
        Box::pin(async move {
            let body = serde_json::to_value(&req_clone)
                .map_err(|e| ApiError::internal(format!("encode switch_model request: {e}")))?;
            let (_, env) = self
                .request_json("POST", &path, Some(&body))
                .await
                .map_err(|e| e.into_api_error("peer model switch failed"))?;
            let data = env.get("data").cloned().unwrap_or(env);
            serde_json::from_value(data)
                .map_err(|e| ApiError::internal(format!("decode peer model switch response: {e}")))
        })
    }

    fn fetch_quota<'a>(
        &'a self,
        agent: AgentKind,
    ) -> BoxFuture<'a, Result<crate::core::quota::AgentQuotaReport, ApiError>> {
        Box::pin(async move {
            use crate::core::quota::{
                error_report, not_configured_report, not_implemented_report, QuotaSnapshotResponse,
            };

            let host = self.host_id.as_str();
            if !matches!(agent, AgentKind::Agy | AgentKind::Codex | AgentKind::Dsh) {
                return Ok(not_implemented_report(agent, host));
            }
            {
                let cb = self.circuit.lock().unwrap_or_else(|p| p.into_inner());
                if let Err(err) = cb.fast_fail_if_offline(&self.host_id, id::now_ms()) {
                    return Ok(error_report(agent, host, "peer_daemon", err.message, None));
                }
            }

            let started = Instant::now();
            let body = serde_json::json!({
                "host_id": LOCAL_HOST_ID,
                "agent": agent,
            });
            match self
                .request_json("POST", "/api/quota/refresh", Some(&body))
                .await
            {
                Ok((_, env)) => {
                    let elapsed_ms = started.elapsed().as_millis() as u64;
                    let data = env.get("data").cloned().unwrap_or(env);
                    match serde_json::from_value::<QuotaSnapshotResponse>(data) {
                        Ok(snap) => {
                            if let Some(mut rep) =
                                snap.agents.into_iter().find(|r| r.agent == agent)
                            {
                                rep.host_id = host.to_string();
                                rep.source = "peer_daemon".to_string();
                                rep.cached = false;
                                Ok(rep)
                            } else {
                                Ok(error_report(
                                    agent,
                                    host,
                                    "peer_daemon",
                                    "对端返回额度响应缺少目标 Agent 记录",
                                    Some(elapsed_ms),
                                ))
                            }
                        }
                        Err(e) => Ok(error_report(
                            agent,
                            host,
                            "peer_daemon",
                            format!("解析对端额度响应失败：{e}"),
                            Some(elapsed_ms),
                        )),
                    }
                }
                Err(PeerHttpError::Http {
                    status: 404 | 405, ..
                }) => {
                    let elapsed_ms = started.elapsed().as_millis() as u64;
                    Ok(not_configured_report(
                        agent,
                        host,
                        "peer_daemon",
                        "对端 starfane 版本暂不支持 /api/quota/refresh，请升级对端后重试",
                        Some(elapsed_ms),
                    ))
                }
                Err(e) => {
                    let elapsed_ms = started.elapsed().as_millis() as u64;
                    Ok(error_report(
                        agent,
                        host,
                        "peer_daemon",
                        format!("请求对端额度接口失败：{e}"),
                        Some(elapsed_ms),
                    ))
                }
            }
        })
    }

    fn consume_quota_reset_credit<'a>(
        &'a self,
        agent: AgentKind,
        credit_id: Option<String>,
        idempotency_key: String,
    ) -> BoxFuture<'a, Result<crate::core::quota::QuotaResetCreditOutcomeResponse, ApiError>> {
        Box::pin(async move {
            use crate::core::quota::QuotaResetCreditOutcomeResponse;

            if agent != AgentKind::Codex {
                return Err(ApiError::bad_request(
                    "quota reset credits are only supported for codex",
                ));
            }
            {
                let cb = self.circuit.lock().unwrap_or_else(|p| p.into_inner());
                cb.fast_fail_if_offline(&self.host_id, id::now_ms())?;
            }
            let mut body = serde_json::Map::new();
            body.insert("host_id".into(), Value::String(LOCAL_HOST_ID.to_string()));
            body.insert(
                "agent".into(),
                serde_json::to_value(agent)
                    .map_err(|e| ApiError::internal(format!("encode agent: {e}")))?,
            );
            body.insert("idempotency_key".into(), Value::String(idempotency_key));
            if let Some(cid) = credit_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                body.insert("credit_id".into(), Value::String(cid.to_string()));
            }
            let (_, env) = self
                .request_json(
                    "POST",
                    "/api/quota/reset-credit",
                    Some(&Value::Object(body)),
                )
                .await
                .map_err(|e| e.into_api_error("peer quota reset-credit failed"))?;
            self.circuit
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .record_success();
            let data = env.get("data").cloned().unwrap_or(env);
            let mut parsed: QuotaResetCreditOutcomeResponse = serde_json::from_value(data)
                .map_err(|e| {
                    ApiError::internal(format!("parse peer quota reset-credit response: {e}"))
                })?;
            parsed.host_id = self.host_id.to_string();
            if let Some(ref mut rep) = parsed.report {
                rep.host_id = self.host_id.to_string();
                rep.source = "peer_daemon".to_string();
                rep.cached = false;
            }
            Ok(parsed)
        })
    }

    fn session_files<'a>(
        &'a self,
        session: &'a SessionRecord,
        query: Option<&'a str>,
        grep: Option<&'a str>,
        regex: bool,
        path_prefix: Option<&'a str>,
        limit: usize,
    ) -> BoxFuture<'a, Result<SessionFilesResponse, ApiError>> {
        let raw_sid = unqualify_host_session(&self.host_id, &session.session_id);
        let encoded_sid = pct_encode(raw_sid.as_str());
        let eff_limit = limit.clamp(1, crate::core::workspace_files::MAX_WORKSPACE_FILES_LIMIT);
        let mut qs = format!("limit={eff_limit}");
        if let Some(q) = query.map(str::trim).filter(|s| !s.is_empty()) {
            qs.push_str("&q=");
            qs.push_str(&pct_encode(q));
        }
        if let Some(g) = grep.filter(|s| !s.is_empty()) {
            qs.push_str("&grep=");
            qs.push_str(&pct_encode(g));
        }
        if regex {
            qs.push_str("&regex=true");
        }
        if let Some(p) = path_prefix.map(str::trim).filter(|s| !s.is_empty()) {
            qs.push_str("&path_prefix=");
            qs.push_str(&pct_encode(p));
        }
        let path = format!("/api/sessions/{encoded_sid}/files?{qs}");
        Box::pin(async move {
            {
                let cb = self.circuit.lock().unwrap_or_else(|p| p.into_inner());
                cb.fast_fail_if_offline(&self.host_id, id::now_ms())?;
            }
            let (_, env) = match self
                .request_json_with_headers("GET", &path, None, &[("x-starfane-peer-hop", "1")])
                .await
            {
                Ok(v) => v,
                Err(e) => {
                    if !matches!(
                        e,
                        PeerHttpError::Http { status, .. }
                            if matches!(status, 400 | 404 | 405 | 409 | 422)
                    ) {
                        self.circuit
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .record_failure(id::now_ms(), e.to_string());
                    }
                    return Err(e.into_api_error("peer session_files failed"));
                }
            };
            self.circuit
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .record_success();
            let data = env.get("data").cloned().unwrap_or(env);
            let mut resp: SessionFilesResponse = serde_json::from_value(data)
                .map_err(|e| ApiError::internal(format!("decode peer session_files: {e}")))?;
            let unq = unqualify_host_session(&self.host_id, &resp.session_id);
            resp.session_id = qualify_host_session(&self.host_id, &unq);
            resp.host_id = self.host_id.0.clone();
            resp.is_remote = true;
            Ok(resp)
        })
    }

    fn read_session_file<'a>(
        &'a self,
        session: &'a SessionRecord,
        path: &'a str,
        line_start: Option<usize>,
        line_end: Option<usize>,
        max_bytes: usize,
    ) -> BoxFuture<'a, Result<SessionFileReadResponse, ApiError>> {
        let raw_sid = unqualify_host_session(&self.host_id, &session.session_id);
        let encoded_sid = pct_encode(raw_sid.as_str());
        let eff_max = max_bytes.clamp(1, crate::core::local_files::MAX_SESSION_FILE_READ_BYTES);
        let mut qs = format!("path={}&max_bytes={eff_max}", pct_encode(path));
        if let Some(ls) = line_start {
            qs.push_str(&format!("&line_start={ls}"));
        }
        if let Some(le) = line_end {
            qs.push_str(&format!("&line_end={le}"));
        }
        let url_path = format!("/api/sessions/{encoded_sid}/file-read?{qs}");
        Box::pin(async move {
            {
                let cb = self.circuit.lock().unwrap_or_else(|p| p.into_inner());
                cb.fast_fail_if_offline(&self.host_id, id::now_ms())?;
            }
            let (_, env) = match self
                .request_json_with_headers("GET", &url_path, None, &[("x-starfane-peer-hop", "1")])
                .await
            {
                Ok(v) => v,
                Err(e) => {
                    if !matches!(
                        e,
                        PeerHttpError::Http { status, .. }
                            if matches!(status, 400 | 404 | 405 | 409 | 422)
                    ) {
                        self.circuit
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .record_failure(id::now_ms(), e.to_string());
                    }
                    return Err(e.into_api_error("peer read_session_file failed"));
                }
            };
            self.circuit
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .record_success();
            let data = env.get("data").cloned().unwrap_or(env);
            let mut resp: SessionFileReadResponse = serde_json::from_value(data)
                .map_err(|e| ApiError::internal(format!("decode peer read_session_file: {e}")))?;
            let unq = unqualify_host_session(&self.host_id, &resp.session_id);
            resp.session_id = qualify_host_session(&self.host_id, &unq);
            resp.host_id = self.host_id.0.clone();
            Ok(resp)
        })
    }

    fn session_git_diff<'a>(
        &'a self,
        session: &'a SessionRecord,
        file: Option<&'a str>,
        context: usize,
        stat_only: bool,
        exclude_secrets: bool,
    ) -> BoxFuture<'a, Result<SessionGitDiffResponse, ApiError>> {
        let raw_sid = unqualify_host_session(&self.host_id, &session.session_id);
        let encoded_sid = pct_encode(raw_sid.as_str());
        let eff_ctx = context.min(crate::core::git_diff::MAX_DIFF_CONTEXT);
        let mut qs = format!("context={eff_ctx}");
        if let Some(f) = file.map(str::trim).filter(|s| !s.is_empty()) {
            qs.push_str("&file=");
            qs.push_str(&pct_encode(f));
        }
        if stat_only {
            qs.push_str("&stat_only=true");
        }
        let url_path = format!("/api/sessions/{encoded_sid}/git-diff?{qs}");
        Box::pin(async move {
            {
                let cb = self.circuit.lock().unwrap_or_else(|p| p.into_inner());
                cb.fast_fail_if_offline(&self.host_id, id::now_ms())?;
            }
            let (_, env) = match self
                .request_json_with_headers("GET", &url_path, None, &[("x-starfane-peer-hop", "1")])
                .await
            {
                Ok(v) => v,
                Err(e) => {
                    if !matches!(
                        e,
                        PeerHttpError::Http { status, .. }
                            if matches!(status, 400 | 404 | 405 | 409 | 422)
                    ) {
                        self.circuit
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .record_failure(id::now_ms(), e.to_string());
                    }
                    return Err(e.into_api_error("peer session_git_diff failed"));
                }
            };
            self.circuit
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .record_success();
            let data = env.get("data").cloned().unwrap_or(env);
            let mut resp: SessionGitDiffResponse = serde_json::from_value(data)
                .map_err(|e| ApiError::internal(format!("decode peer session_git_diff: {e}")))?;
            if exclude_secrets {
                let before = resp.files.len();
                resp.files
                    .retain(|f| !crate::core::git_diff::is_secret_untracked_path(&f.path));
                if resp.files.len() != before {
                    resp.summary.files_changed = resp.files.len();
                    resp.summary.insertions = resp.files.iter().map(|f| f.insertions).sum();
                    resp.summary.deletions = resp.files.iter().map(|f| f.deletions).sum();
                }
            }
            let unq = unqualify_host_session(&self.host_id, &SessionId::new(&resp.session_id));
            resp.session_id = qualify_host_session(&self.host_id, &unq).0;
            resp.host_id = self.host_id.0.clone();
            Ok(resp)
        })
    }

    fn deliver_handoff<'a>(
        &'a self,
        req: &'a PeerHandoffDeliverRequest,
    ) -> BoxFuture<'a, Result<PeerHandoffDeliverResponse, ApiError>> {
        let mut outbound = req.clone();
        outbound.target_session_id = unqualify_host_session(&self.host_id, &req.target_session_id);
        Box::pin(async move {
            {
                let cb = self.circuit.lock().unwrap_or_else(|p| p.into_inner());
                cb.fast_fail_if_offline(&self.host_id, id::now_ms())?;
            }
            let body = serde_json::to_value(&outbound)
                .map_err(|e| ApiError::internal(format!("encode peer handoff deliver: {e}")))?;
            let (_, env) = match self
                .request_json_with_headers(
                    "POST",
                    "/api/peer/handoffs/deliver",
                    Some(&body),
                    &[("x-starfane-peer-hop", "1")],
                )
                .await
            {
                Ok(v) => v,
                Err(e) => {
                    if !matches!(
                        e,
                        PeerHttpError::Http { status, .. }
                            if matches!(status, 400 | 404 | 405 | 409 | 422)
                    ) {
                        self.circuit
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .record_failure(id::now_ms(), e.to_string());
                    }
                    return Err(e.into_api_error("peer deliver_handoff failed"));
                }
            };
            self.circuit
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .record_success();
            let data = env.get("data").cloned().unwrap_or(env);
            let mut resp: PeerHandoffDeliverResponse = serde_json::from_value(data)
                .map_err(|e| ApiError::internal(format!("decode peer deliver_handoff: {e}")))?;
            let prefix = format!("{}:", self.host_id);
            resp.delivery.pane = resp.delivery.pane.map(|p| {
                if p.as_str().starts_with(&prefix) {
                    p
                } else {
                    qualify_host_pane(&self.host_id, &p)
                }
            });
            Ok(resp)
        })
    }
}

async fn peer_http_json_with_headers(
    method: &str,
    url: &str,
    host_override: Option<&str>,
    token: Option<&str>,
    extra_headers: &[(&str, &str)],
    body: Option<&Value>,
    timeout: Duration,
) -> Result<Value, PeerHttpError> {
    if url.contains(['\r', '\n', '\0']) {
        return Err(PeerHttpError::Transport("invalid peer URL".into()));
    }
    if let Some(tok) = token {
        if tok.contains(['\r', '\n', '\0']) {
            return Err(PeerHttpError::Transport("invalid bearer token".into()));
        }
    }
    if let Some(h) = host_override {
        if h.contains(['\r', '\n', '\0']) {
            return Err(PeerHttpError::Transport("invalid Host header".into()));
        }
    }
    for (k, v) in extra_headers {
        if k.contains(['\r', '\n', '\0', ':']) || v.contains(['\r', '\n', '\0']) {
            return Err(PeerHttpError::Transport("invalid extra header".into()));
        }
    }

    if let Some(without_scheme) = url.strip_prefix("http://") {
        let (host_port, path) = match without_scheme.find('/') {
            Some(idx) => (&without_scheme[..idx], &without_scheme[idx..]),
            None => (without_scheme, "/"),
        };
        if host_port.is_empty() {
            return Err(PeerHttpError::Transport("empty peer host".into()));
        }
        let connect_addr = if host_port.starts_with('[') {
            if host_port.contains("]:") {
                host_port.to_string()
            } else {
                format!("{host_port}:80")
            }
        } else if host_port.contains(':') {
            host_port.to_string()
        } else {
            format!("{host_port}:80")
        };
        let host_header = host_override
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(host_port);
        let body_bytes = match body {
            Some(v) => serde_json::to_vec(v)
                .map_err(|e| PeerHttpError::Transport(format!("encode body: {e}")))?,
            None => Vec::new(),
        };
        let mut req = format!(
            "{method} {path} HTTP/1.1\r\nHost: {host_header}\r\nConnection: close\r\nAccept: application/json\r\n"
        );
        if let Some(tok) = token {
            req.push_str(&format!("Authorization: Bearer {tok}\r\n"));
        }
        for (k, v) in extra_headers {
            req.push_str(&format!("{k}: {v}\r\n"));
        }
        let is_non_get =
            !method.eq_ignore_ascii_case("GET") && !method.eq_ignore_ascii_case("HEAD");
        if body.is_some() {
            req.push_str("Content-Type: application/json\r\n");
            req.push_str(&format!("Content-Length: {}\r\n", body_bytes.len()));
            req.push_str(&format!("Origin: http://{host_header}\r\n"));
        } else if is_non_get {
            req.push_str("Content-Length: 0\r\n");
            req.push_str(&format!("Origin: http://{host_header}\r\n"));
        }
        req.push_str("\r\n");
        let mut wire = req.into_bytes();
        wire.extend_from_slice(&body_bytes);

        let fut = async move {
            let mut stream = tokio::net::TcpStream::connect(&connect_addr)
                .await
                .map_err(|e| PeerHttpError::Transport(format!("connect {connect_addr}: {e}")))?;
            let _ = stream.set_nodelay(true);
            stream
                .write_all(&wire)
                .await
                .map_err(|e| PeerHttpError::Transport(format!("write request: {e}")))?;
            let mut raw = Vec::new();
            let mut limited = stream.take(32 * 1024 * 1024);
            limited
                .read_to_end(&mut raw)
                .await
                .map_err(|e| PeerHttpError::Transport(format!("read response: {e}")))?;
            let Some(hdr_end) = raw.windows(4).position(|w| w == b"\r\n\r\n") else {
                return Err(PeerHttpError::Transport(
                    "malformed HTTP response (missing header terminator)".into(),
                ));
            };
            let hdr_str = std::str::from_utf8(&raw[..hdr_end])
                .map_err(|e| PeerHttpError::Transport(format!("response header utf8: {e}")))?;
            let mut lines = hdr_str.split("\r\n");
            let status_line = lines.next().unwrap_or("");
            let status = status_line
                .split_whitespace()
                .nth(1)
                .and_then(|c| c.parse::<u16>().ok())
                .ok_or_else(|| {
                    PeerHttpError::Transport(format!("malformed HTTP status line: {status_line:?}"))
                })?;
            let mut is_chunked = false;
            let mut content_length: Option<usize> = None;
            for line in lines {
                if let Some((name, value)) = line.split_once(':') {
                    if name.trim().eq_ignore_ascii_case("transfer-encoding")
                        && value
                            .split(',')
                            .any(|t| t.trim().eq_ignore_ascii_case("chunked"))
                    {
                        is_chunked = true;
                    } else if name.trim().eq_ignore_ascii_case("content-length") {
                        if let Ok(cl) = value.trim().parse::<usize>() {
                            content_length = Some(cl);
                        }
                    }
                }
            }
            let raw_body = &raw[hdr_end + 4..];
            let body_bytes = if is_chunked {
                decode_chunked(raw_body).map_err(PeerHttpError::Transport)?
            } else if let Some(cl) = content_length {
                raw_body[..raw_body.len().min(cl)].to_vec()
            } else {
                raw_body.to_vec()
            };
            if !(200..300).contains(&status) {
                return Err(PeerHttpError::Http {
                    status,
                    body: String::from_utf8_lossy(&body_bytes).trim().to_string(),
                });
            }
            serde_json::from_slice(&body_bytes)
                .map_err(|e| PeerHttpError::Transport(format!("parse JSON: {e}")))
        };

        return tokio::time::timeout(timeout, fut).await.map_err(|_| {
            PeerHttpError::Transport(format!("timeout after {}s", timeout.as_secs()))
        })?;
    }

    if url.starts_with("https://") {
        let esc = |s: &str| -> String {
            s.replace('\\', "\\\\")
                .replace('"', "\\\"")
                .replace('\n', "\\n")
                .replace('\r', "\\r")
                .replace('\t', "\\t")
        };
        let mut cfg_stdin = format!("url = \"{}\"\n", esc(url));
        if let Some(h) = host_override.map(str::trim).filter(|s| !s.is_empty()) {
            cfg_stdin.push_str(&format!("header = \"Host: {}\"\n", esc(h)));
        }
        if let Some(tok) = token {
            cfg_stdin.push_str(&format!(
                "header = \"Authorization: Bearer {}\"\n",
                esc(tok)
            ));
        }
        for (k, v) in extra_headers {
            cfg_stdin.push_str(&format!("header = \"{}: {}\"\n", esc(k), esc(v)));
        }
        if let Some(val) = body {
            let body_str = serde_json::to_string(val)
                .map_err(|e| PeerHttpError::Transport(format!("encode body: {e}")))?;
            let origin_host = host_override
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    url.strip_prefix("https://")
                        .and_then(|rest| rest.split('/').next())
                        .filter(|h| !h.is_empty())
                });
            if let Some(oh) = origin_host {
                cfg_stdin.push_str(&format!("header = \"Origin: https://{}\"\n", esc(oh)));
            }
            cfg_stdin.push_str("header = \"Content-Type: application/json\"\n");
            cfg_stdin.push_str(&format!("data-raw = \"{}\"\n", esc(&body_str)));
        }
        let max_time = timeout.as_secs().max(1).to_string();
        let mut child = tokio::process::Command::new("curl")
            .args([
                "-sS",
                "--max-time",
                &max_time,
                "-X",
                method,
                "-w",
                "\n%{http_code}",
                "-K",
                "-",
            ])
            .kill_on_drop(true)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| PeerHttpError::Transport(format!("spawn curl: {e}")))?;
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(cfg_stdin.as_bytes()).await;
        }
        let out = child
            .wait_with_output()
            .await
            .map_err(|e| PeerHttpError::Transport(format!("wait curl: {e}")))?;
        if !out.status.success() {
            return Err(PeerHttpError::Transport(format!(
                "curl failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        let full = String::from_utf8_lossy(&out.stdout);
        let (body_part, code_part) = full.rsplit_once('\n').unwrap_or(("", full.as_ref()));
        let status = code_part.trim().parse::<u16>().unwrap_or(0);
        if !(200..300).contains(&status) {
            return Err(PeerHttpError::Http {
                status,
                body: body_part.trim().to_string(),
            });
        }
        return serde_json::from_str(body_part)
            .map_err(|e| PeerHttpError::Transport(format!("parse curl JSON: {e}")));
    }

    Err(PeerHttpError::Transport(format!(
        "unsupported peer endpoint scheme: {url}"
    )))
}

// ---------------------------------------------------------------------------
// Utility helpers (chunked parser, Base64, socket-name & URL encoding)
// ---------------------------------------------------------------------------

fn decode_chunked(mut src: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut saw_terminator = false;
    while let Some(pos) = src.windows(2).position(|w| w == b"\r\n") {
        let size_line = std::str::from_utf8(&src[..pos])
            .map_err(|e| format!("chunk size utf8: {e}"))?
            .split(';')
            .next()
            .unwrap_or("")
            .trim();
        let size = usize::from_str_radix(size_line, 16)
            .map_err(|e| format!("chunk size hex {size_line:?}: {e}"))?;
        src = &src[pos + 2..];
        if size == 0 {
            saw_terminator = true;
            break;
        }
        if src.len() < size + 2 || &src[size..size + 2] != b"\r\n" {
            return Err("truncated chunked body".into());
        }
        out.extend_from_slice(&src[..size]);
        src = &src[size + 2..];
    }
    if !saw_terminator {
        return Err("incomplete chunked response (missing 0 terminator)".into());
    }
    Ok(out)
}

pub(crate) fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = if chunk.len() > 1 {
            u32::from(chunk[1])
        } else {
            0
        };
        let b2 = if chunk.len() > 2 {
            u32::from(chunk[2])
        } else {
            0
        };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn sanitize_sock_name(id: &str) -> String {
    id.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn pct_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 2);
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Split a possibly host-prefixed session id (e.g. `"tencent:tmux-%1"` or `"mac-xiling:uuid"`).
pub fn split_session_host(sid: &str, known_hosts: &HashSet<HostId>) -> Option<(HostId, SessionId)> {
    let (prefix, rest) = sid.split_once(':')?;
    let hid = HostId::new(prefix);
    if known_hosts.contains(&hid) && !rest.is_empty() {
        Some((hid, SessionId::new(rest)))
    } else {
        None
    }
}

#[derive(Default)]
struct SshModelCatalogParts {
    cx_cfg: Option<String>,
    cx_cache: Option<String>,
    cx_catalog: Option<String>,
    agy_cfg: Option<String>,
    agy_models: Option<String>,
    dsh_profile: Option<String>,
    dsh_cred: Option<String>,
    dsh_models: Option<String>,
}

fn parse_ssh_model_catalog_output(stdout: &str) -> SshModelCatalogParts {
    let extract = |start: &str, end: &str| -> Option<String> {
        let (_, after) = stdout.split_once(start)?;
        let body = after
            .split_once(end)
            .map(|(a, _)| a)
            .unwrap_or(after)
            .trim();
        (!body.is_empty()).then(|| body.to_string())
    };
    let cx_cache_end = if stdout.contains("===SF_CX_CATALOG===") {
        "===SF_CX_CATALOG==="
    } else {
        "===SF_AGY_CFG==="
    };
    let agy_models_end = if stdout.contains("===SF_DSH_PROFILE===") {
        "===SF_DSH_PROFILE==="
    } else {
        "===SF_CX_END==="
    };
    SshModelCatalogParts {
        cx_cfg: extract("===SF_CX_CFG===\n", "===SF_CX_CACHE==="),
        cx_cache: extract("===SF_CX_CACHE===\n", cx_cache_end),
        cx_catalog: extract("===SF_CX_CATALOG===\n", "===SF_AGY_CFG==="),
        agy_cfg: extract("===SF_AGY_CFG===\n", "===SF_AGY_MODELS==="),
        agy_models: extract("===SF_AGY_MODELS===\n", agy_models_end),
        dsh_profile: extract("===SF_DSH_PROFILE===\n", "===SF_DSH_CRED==="),
        dsh_cred: extract("===SF_DSH_CRED===\n", "===SF_DSH_MODELS==="),
        dsh_models: extract("===SF_DSH_MODELS===\n", "===SF_CX_END==="),
    }
}

pub(crate) fn remote_quota_err_source(transport_tag: &str, agent: AgentKind) -> String {
    match agent {
        AgentKind::Codex => format!("{transport_tag}_codex_app_server"),
        AgentKind::Dsh => format!("{transport_tag}_dsh_account"),
        _ => format!("{transport_tag}_agy_cli"),
    }
}

pub(crate) fn build_remote_quota_script(
    agent: AgentKind,
    raw_agent_bin: &str,
) -> Option<(String, Duration, String)> {
    use crate::core::quota::{AGY_PRINT_TIMEOUT_ARG, CODEX_QUOTA_RPC_REQUESTS};

    match agent {
        AgentKind::Codex => {
            let trimmed = raw_agent_bin.trim();
            let bin = if trimmed.is_empty() { "codex" } else { trimmed };
            let bin_q = shell_single_quote(bin);
            let rpc_q = shell_single_quote(CODEX_QUOTA_RPC_REQUESTS);
            let rpc_py = serde_json::to_string(CODEX_QUOTA_RPC_REQUESTS).unwrap_or_default();
            let script = format!(
                concat!(
                    "_sfq=$(mktemp -d \"${{TMPDIR:-/tmp}}/sfq.XXXXXX\") || exit 1\n",
                    "trap 'rm -rf \"$_sfq\"' EXIT INT TERM\n",
                    "cat <<'__SFQ_EOF__' > \"$_sfq/run.sh\"\n",
                    "set +e\n",
                    "{bootstrap}",
                    "_bin=\"${{_SFQ_BIN:-codex}}\"\n",
                    "if [ ! -x \"$_bin\" ] && ! command -v \"$_bin\" >/dev/null 2>&1; then\n",
                    "  printf '__SF_QUOTA_NOT_FOUND__\\n%s\\n' \"$_bin\"\n",
                    "  exit 0\n",
                    "fi\n",
                    "if command -v python3 >/dev/null 2>&1; then\n",
                    "  python3 - \"$_bin\" \"$_SFQ_DIR\" <<'__SFPY_EOF__'\n",
                    "import json, os, select, subprocess, sys, time\n",
                    "cbin, d = sys.argv[1], sys.argv[2]\n",
                    "req = {rpc_py}\n",
                    "p = subprocess.Popen([cbin, 'app-server', '--stdio'], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, bufsize=1)\n",
                    "p.stdin.write(req)\n",
                    "p.stdin.flush()\n",
                    "seen, lines, usage_dl = set(), [], None\n",
                    "dl = time.time() + 11.0\n",
                    "while time.time() < dl and not (2 in seen and 3 in seen and 4 in seen):\n",
                    "    if usage_dl is not None and time.time() >= usage_dl:\n",
                    "        break\n",
                    "    r, _, _ = select.select([p.stdout], [], [], 0.15)\n",
                    "    if not r:\n",
                    "        if p.poll() is not None:\n",
                    "            break\n",
                    "        continue\n",
                    "    ln = p.stdout.readline()\n",
                    "    if not ln:\n",
                    "        break\n",
                    "    st = ln.strip()\n",
                    "    if st:\n",
                    "        lines.append(st)\n",
                    "        try:\n",
                    "            o = json.loads(st)\n",
                    "            if 'id' in o:\n",
                    "                seen.add(o['id'])\n",
                    "                if o['id'] == 1 and 'error' in o:\n",
                    "                    break\n",
                    "                if 2 in seen and 3 in seen and usage_dl is None:\n",
                    "                    usage_dl = time.time() + 0.6\n",
                    "        except Exception:\n",
                    "            pass\n",
                    "try:\n",
                    "    p.terminate()\n",
                    "    _, err = p.communicate(timeout=2)\n",
                    "except Exception:\n",
                    "    p.kill()\n",
                    "    _, err = p.communicate()\n",
                    "open(os.path.join(d, 'c.out'), 'w').write('\\n'.join(lines))\n",
                    "open(os.path.join(d, 'c.err'), 'w').write(err or '')\n",
                    "open(os.path.join(d, 'c.rc'), 'w').write(str(p.returncode if p.returncode is not None else 0))\n",
                    "if time.time() >= dl and 3 not in seen:\n",
                    "    print('__SF_QUOTA_TIMEOUT__')\n",
                    "__SFPY_EOF__\n",
                    "else\n",
                    "  (printf '%s' {rpc_q}; sleep 4) | \"$_bin\" app-server --stdio >\"$_SFQ_DIR/c.out\" 2>\"$_SFQ_DIR/c.err\"\n",
                    "  printf '%s' \"$?\" >\"$_SFQ_DIR/c.rc\"\n",
                    "fi\n",
                    "printf '__SF_QUOTA_EXIT_BEGIN__\\n'\n",
                    "cat \"$_SFQ_DIR/c.rc\" 2>/dev/null || true\n",
                    "printf '\\n__SF_QUOTA_EXIT_END__\\n__SF_QUOTA_CODEX_BEGIN__\\n'\n",
                    "cat \"$_SFQ_DIR/c.out\" 2>/dev/null || true\n",
                    "printf '\\n__SF_QUOTA_CODEX_END__\\n__SF_QUOTA_STDERR_BEGIN__\\n'\n",
                    "cat \"$_SFQ_DIR/c.err\" 2>/dev/null || true\n",
                    "printf '\\n__SF_QUOTA_STDERR_END__\\n'\n",
                    "__SFQ_EOF__\n",
                    "export _SFQ_DIR=\"$_sfq\"\n",
                    "export _SFQ_BIN={bin_q}\n",
                    "if command -v zsh >/dev/null 2>&1; then\n",
                    "  zsh -lic 'sh \"$_SFQ_DIR/run.sh\"' </dev/null 2>/dev/null\n",
                    "elif command -v bash >/dev/null 2>&1; then\n",
                    "  bash -lc 'sh \"$_SFQ_DIR/run.sh\"' </dev/null 2>/dev/null\n",
                    "else\n",
                    "  sh \"$_sfq/run.sh\" </dev/null\n",
                    "fi\n",
                ),
                bootstrap = REMOTE_PATH_BOOTSTRAP,
                rpc_py = rpc_py,
                rpc_q = rpc_q,
                bin_q = bin_q,
            );
            Some((script, Duration::from_secs(20), bin.to_string()))
        }
        AgentKind::Dsh => {
            let script = format!(
                concat!(
                    "set +e\n",
                    "{bootstrap}",
                    "CRED=\"$HOME/.dsh/.credentials.yaml\"\n",
                    "if [ -f \"$CRED\" ]; then\n",
                    "  printf '__SF_DSH_MODE__:cred\\n'\n",
                    "  printf '__SF_DSH_CRED_BEGIN__\\n'\n",
                    "  head -c 16384 \"$CRED\" 2>/dev/null\n",
                    "  printf '\\n__SF_DSH_CRED_END__\\n'\n",
                    "elif [ -n \"${{DEEPSEEK_API_KEY:-}}\" ]; then\n",
                    "  printf '__SF_DSH_MODE__:api_key\\n'\n",
                    "  _out=$(curl -sS --max-time 8 -w '\\n__SF_HTTP_CODE__:%{{http_code}}' -H \"Authorization: Bearer $DEEPSEEK_API_KEY\" -H 'Accept: application/json' 'https://api.deepseek.com/user/balance' 2>/dev/null)\n",
                    "  printf '__SF_DSH_BAL_BEGIN__\\n%s\\n__SF_DSH_BAL_END__\\n' \"$_out\"\n",
                    "else\n",
                    "  printf '__SF_DSH_NOT_CONFIGURED__\\n'\n",
                    "fi\n",
                ),
                bootstrap = REMOTE_PATH_BOOTSTRAP,
            );
            Some((script, Duration::from_secs(18), "dsh".to_string()))
        }
        AgentKind::Agy => {
            let trimmed = raw_agent_bin.trim();
            let bin = if trimmed.is_empty() { "agy" } else { trimmed };
            let bin_q = shell_single_quote(bin);
            let timeout_q = shell_single_quote(AGY_PRINT_TIMEOUT_ARG);
            let script = format!(
                concat!(
                    "_sfq=$(mktemp -d \"${{TMPDIR:-/tmp}}/sfq.XXXXXX\") || exit 1\n",
                    "trap 'rm -rf \"$_sfq\"' EXIT INT TERM\n",
                    "cat <<'__SFQ_EOF__' > \"$_sfq/run.sh\"\n",
                    "set +e\n",
                    "{bootstrap}",
                    "_bin=\"${{_SFQ_BIN:-agy}}\"\n",
                    "if [ ! -x \"$_bin\" ] && ! command -v \"$_bin\" >/dev/null 2>&1; then\n",
                    "  printf '__SF_QUOTA_NOT_FOUND__\\n%s\\n' \"$_bin\"\n",
                    "  exit 0\n",
                    "fi\n",
                    "timeout_arg={timeout_q}\n",
                    "rm -f \"$_SFQ_DIR/u.rc\" \"$_SFQ_DIR/c.rc\"\n",
                    "(\n",
                    "  \"$_bin\" usage --json </dev/null >\"$_SFQ_DIR/u.out\" 2>\"$_SFQ_DIR/u.err\"\n",
                    "  _urc=$?\n",
                    "  if [ \"$_urc\" -ne 0 ] && grep -qiE 'unknown|subcommand|unrecognized' \"$_SFQ_DIR/u.err\" 2>/dev/null; then\n",
                    "    \"$_bin\" --output-format json --print-timeout \"$timeout_arg\" -p /usage </dev/null >\"$_SFQ_DIR/u.out\" 2>\"$_SFQ_DIR/u.err\"\n",
                    "    _urc=$?\n",
                    "  fi\n",
                    "  exit \"$_urc\"\n",
                    ") &\n",
                    "p_u=$!\n",
                    "\"$_bin\" --output-format json --print-timeout \"$timeout_arg\" -p /credits </dev/null >\"$_SFQ_DIR/c.out\" 2>\"$_SFQ_DIR/c.err\" &\n",
                    "p_c=$!\n",
                    "u_done=0\n",
                    "c_done=0\n",
                    "i=0\n",
                    "while [ \"$i\" -lt 125 ]; do\n",
                    "  if grep -qiE 'authentication required|waiting for authentication|please visit the url to log in' \"$_SFQ_DIR/u.out\" \"$_SFQ_DIR/u.err\" \"$_SFQ_DIR/c.out\" \"$_SFQ_DIR/c.err\" 2>/dev/null; then\n",
                    "    kill \"$p_u\" \"$p_c\" 2>/dev/null || true\n",
                    "    wait \"$p_u\" 2>/dev/null || true\n",
                    "    wait \"$p_c\" 2>/dev/null || true\n",
                    "    printf '__SF_QUOTA_AUTH_REQUIRED__\\n'\n",
                    "    exit 0\n",
                    "  fi\n",
                    "  if [ \"$u_done\" -eq 0 ] && ! kill -0 \"$p_u\" 2>/dev/null; then\n",
                    "    wait \"$p_u\" 2>/dev/null\n",
                    "    printf '%s' \"$?\" >\"$_SFQ_DIR/u.rc\"\n",
                    "    u_done=1\n",
                    "  fi\n",
                    "  if [ \"$c_done\" -eq 0 ] && ! kill -0 \"$p_c\" 2>/dev/null; then\n",
                    "    wait \"$p_c\" 2>/dev/null\n",
                    "    printf '%s' \"$?\" >\"$_SFQ_DIR/c.rc\"\n",
                    "    c_done=1\n",
                    "  fi\n",
                    "  if [ \"$u_done\" -eq 1 ] && [ \"$c_done\" -eq 1 ]; then\n",
                    "    if grep -qiE 'authentication required|waiting for authentication|please visit the url to log in' \"$_SFQ_DIR/u.out\" \"$_SFQ_DIR/u.err\" 2>/dev/null; then\n",
                    "      printf '__SF_QUOTA_AUTH_REQUIRED__\\n'\n",
                    "      exit 0\n",
                    "    fi\n",
                    "    break\n",
                    "  fi\n",
                    "  sleep 0.15 2>/dev/null || sleep 1\n",
                    "  i=$((i + 1))\n",
                    "done\n",
                    "if [ \"$u_done\" -eq 0 ] || [ \"$c_done\" -eq 0 ]; then\n",
                    "  kill \"$p_u\" \"$p_c\" 2>/dev/null || true\n",
                    "  wait \"$p_u\" 2>/dev/null || true\n",
                    "  wait \"$p_c\" 2>/dev/null || true\n",
                    "  if grep -qiE 'authentication required|waiting for authentication|please visit the url to log in' \"$_SFQ_DIR/u.out\" \"$_SFQ_DIR/u.err\" \"$_SFQ_DIR/c.out\" \"$_SFQ_DIR/c.err\" 2>/dev/null; then\n",
                    "    printf '__SF_QUOTA_AUTH_REQUIRED__\\n'\n",
                    "    exit 0\n",
                    "  fi\n",
                    "  if [ \"$u_done\" -eq 0 ]; then\n",
                    "    printf '__SF_QUOTA_TIMEOUT__\\n'\n",
                    "    exit 0\n",
                    "  fi\n",
                    "fi\n",
                    "printf '__SF_QUOTA_EXIT_BEGIN__\\n'\n",
                    "cat \"$_SFQ_DIR/u.rc\" 2>/dev/null || true\n",
                    "printf '\\n__SF_QUOTA_EXIT_END__\\n__SF_QUOTA_USAGE_BEGIN__\\n'\n",
                    "cat \"$_SFQ_DIR/u.out\" 2>/dev/null || true\n",
                    "printf '\\n__SF_QUOTA_USAGE_END__\\n__SF_QUOTA_STDERR_BEGIN__\\n'\n",
                    "cat \"$_SFQ_DIR/u.err\" 2>/dev/null || true\n",
                    "printf '\\n__SF_QUOTA_STDERR_END__\\n__SF_QUOTA_CREDITS_EXIT_BEGIN__\\n'\n",
                    "cat \"$_SFQ_DIR/c.rc\" 2>/dev/null || true\n",
                    "printf '\\n__SF_QUOTA_CREDITS_EXIT_END__\\n__SF_QUOTA_CREDITS_BEGIN__\\n'\n",
                    "cat \"$_SFQ_DIR/c.out\" 2>/dev/null || true\n",
                    "printf '\\n__SF_QUOTA_CREDITS_END__\\n'\n",
                    "__SFQ_EOF__\n",
                    "export _SFQ_DIR=\"$_sfq\"\n",
                    "export _SFQ_BIN={bin_q}\n",
                    "if command -v zsh >/dev/null 2>&1; then\n",
                    "  zsh -lic 'sh \"$_SFQ_DIR/run.sh\"' </dev/null 2>/dev/null\n",
                    "elif command -v bash >/dev/null 2>&1; then\n",
                    "  bash -lc 'sh \"$_SFQ_DIR/run.sh\"' </dev/null 2>/dev/null\n",
                    "else\n",
                    "  sh \"$_sfq/run.sh\" </dev/null\n",
                    "fi\n",
                ),
                bootstrap = REMOTE_PATH_BOOTSTRAP,
                timeout_q = timeout_q,
                bin_q = bin_q,
            );
            Some((script, Duration::from_secs(28), bin.to_string()))
        }
        _ => None,
    }
}

pub(crate) async fn parse_remote_quota_script_output(
    agent: AgentKind,
    bin_label: &str,
    host: &str,
    transport_tag: &str,
    out: &starfane_tmux::ExecOutput,
    elapsed_ms: u64,
) -> crate::core::quota::AgentQuotaReport {
    use crate::core::quota::{
        error_report, extract_delimited_section, fetch_dsh_account_with_grant,
        finalize_agy_usage_output, finalize_codex_quota_output, finalize_dsh_api_key_quota,
        not_configured_report, not_implemented_report, parse_dsh_credentials_yaml,
    };

    match agent {
        AgentKind::Codex => {
            let src = format!("{transport_tag}_codex_app_server");
            if out.stdout.contains("__SF_QUOTA_NOT_FOUND__") {
                return not_configured_report(
                    agent,
                    host,
                    &src,
                    format!("远程主机 {host} 未找到 codex 可执行文件（{bin_label}）"),
                    Some(elapsed_ms),
                );
            }
            if out.stdout.contains("__SF_QUOTA_TIMEOUT__") {
                return error_report(
                    agent,
                    host,
                    &src,
                    format!("远程主机 {host} 查询 `codex app-server` 额度超时（>11s）"),
                    Some(elapsed_ms),
                );
            }
            let codex_stdout = extract_delimited_section(
                &out.stdout,
                "__SF_QUOTA_CODEX_BEGIN__",
                "__SF_QUOTA_CODEX_END__",
            )
            .unwrap_or(&out.stdout);
            let codex_stderr = extract_delimited_section(
                &out.stdout,
                "__SF_QUOTA_STDERR_BEGIN__",
                "__SF_QUOTA_STDERR_END__",
            )
            .unwrap_or("");
            let codex_exit = extract_delimited_section(
                &out.stdout,
                "__SF_QUOTA_EXIT_BEGIN__",
                "__SF_QUOTA_EXIT_END__",
            )
            .and_then(|s| s.trim().parse::<i32>().ok());
            finalize_codex_quota_output(
                codex_stdout,
                codex_stderr,
                codex_exit,
                host,
                &src,
                elapsed_ms,
            )
        }
        AgentKind::Dsh => {
            let src = format!("{transport_tag}_dsh_account");
            let api_src = format!("{transport_tag}_dsh_api_key");
            if out.stdout.contains("__SF_DSH_NOT_CONFIGURED__") {
                return not_configured_report(
                    agent,
                    host,
                    &src,
                    format!("远程主机 {host} 未检测到 ~/.dsh/.credentials.yaml 登录凭证或 DEEPSEEK_API_KEY"),
                    Some(elapsed_ms),
                );
            }
            if out.stdout.contains("__SF_DSH_MODE__:api_key") {
                let raw = extract_delimited_section(
                    &out.stdout,
                    "__SF_DSH_BAL_BEGIN__",
                    "__SF_DSH_BAL_END__",
                )
                .unwrap_or("");
                let (body, code) = if let Some((b, c)) = raw.rsplit_once("\n__SF_HTTP_CODE__:") {
                    (b, c.trim().parse::<u16>().ok())
                } else {
                    (raw, None)
                };
                return finalize_dsh_api_key_quota(body, code, host, &api_src, elapsed_ms);
            }
            if let Some(yaml) = extract_delimited_section(
                &out.stdout,
                "__SF_DSH_CRED_BEGIN__",
                "__SF_DSH_CRED_END__",
            ) {
                if let Some(grant) = parse_dsh_credentials_yaml(yaml) {
                    return fetch_dsh_account_with_grant(&grant, host, &src, elapsed_ms).await;
                }
            }
            not_configured_report(
                agent,
                host,
                &src,
                format!("远程主机 {host} 未找到可用的 DeepSeek 平台授权凭证"),
                Some(elapsed_ms),
            )
        }
        AgentKind::Agy => {
            let src = format!("{transport_tag}_agy_cli");
            if out.stdout.contains("__SF_QUOTA_NOT_FOUND__") {
                return not_configured_report(
                    agent,
                    host,
                    &src,
                    format!("远程主机 {host} 未找到 agy 可执行文件（{bin_label}）"),
                    Some(elapsed_ms),
                );
            }
            if out.stdout.contains("__SF_QUOTA_AUTH_REQUIRED__") {
                return not_configured_report(
                    agent,
                    host,
                    &src,
                    format!("远程主机 {host} 上的 agy 尚未登录 Google 账号（或登录已过期），请在该主机终端执行 agy 完成登录后重试"),
                    Some(elapsed_ms),
                );
            }
            if out.stdout.contains("__SF_QUOTA_TIMEOUT__") {
                return error_report(
                    agent,
                    host,
                    &src,
                    format!("远程主机 {host} 查询 `agy -p /usage` 超时（>19s）"),
                    Some(elapsed_ms),
                );
            }
            let Some(usage_stdout) = extract_delimited_section(
                &out.stdout,
                "__SF_QUOTA_USAGE_BEGIN__",
                "__SF_QUOTA_USAGE_END__",
            ) else {
                let err_preview = if out.stderr.trim().is_empty() {
                    out.stdout.trim()
                } else {
                    out.stderr.trim()
                };
                return error_report(
                    agent,
                    host,
                    &src,
                    format!(
                        "远程主机 {host} 查询 agy 额度输出异常（exit={:?}）：{}",
                        out.code, err_preview
                    ),
                    Some(elapsed_ms),
                );
            };
            let usage_exit = extract_delimited_section(
                &out.stdout,
                "__SF_QUOTA_EXIT_BEGIN__",
                "__SF_QUOTA_EXIT_END__",
            )
            .and_then(|s| s.trim().parse::<i32>().ok());
            let usage_stderr = extract_delimited_section(
                &out.stdout,
                "__SF_QUOTA_STDERR_BEGIN__",
                "__SF_QUOTA_STDERR_END__",
            )
            .unwrap_or("");
            let credits_exit = extract_delimited_section(
                &out.stdout,
                "__SF_QUOTA_CREDITS_EXIT_BEGIN__",
                "__SF_QUOTA_CREDITS_EXIT_END__",
            )
            .and_then(|s| s.trim().parse::<i32>().ok());
            let credits_stdout = if credits_exit == Some(0) {
                extract_delimited_section(
                    &out.stdout,
                    "__SF_QUOTA_CREDITS_BEGIN__",
                    "__SF_QUOTA_CREDITS_END__",
                )
            } else {
                None
            };
            let mut rep = finalize_agy_usage_output(
                usage_stdout,
                credits_stdout,
                usage_stderr,
                usage_exit,
                host,
                elapsed_ms,
            );
            rep.source = src;
            rep
        }
        _ => not_implemented_report(agent, host),
    }
}

type SshCodexSlashEntries = Vec<(String, String)>;

fn parse_ssh_codex_slash_output(stdout: &str) -> (SshCodexSlashEntries, SshCodexSlashEntries) {
    let mut prompts: Vec<(String, String)> = Vec::new();
    let mut skills: Vec<(String, String)> = Vec::new();
    enum Kind {
        Prompt,
        Skill,
    }
    let mut cur: Option<(Kind, String, String)> = None;
    let flush = |cur: &mut Option<(Kind, String, String)>,
                 prompts: &mut Vec<(String, String)>,
                 skills: &mut Vec<(String, String)>| {
        if let Some((kind, name, body)) = cur.take() {
            match kind {
                Kind::Prompt => prompts.push((name, body)),
                Kind::Skill => skills.push((name, body)),
            }
        }
    };
    for line in stdout.lines() {
        if line == "===SF_SLASH_END===" {
            flush(&mut cur, &mut prompts, &mut skills);
            break;
        }
        if let Some(rest) = line
            .strip_prefix("===SF_PROMPT:")
            .and_then(|s| s.strip_suffix("==="))
        {
            flush(&mut cur, &mut prompts, &mut skills);
            cur = Some((Kind::Prompt, rest.to_string(), String::new()));
            continue;
        }
        if let Some(rest) = line
            .strip_prefix("===SF_SKILL:")
            .and_then(|s| s.strip_suffix("==="))
        {
            flush(&mut cur, &mut prompts, &mut skills);
            cur = Some((Kind::Skill, rest.to_string(), String::new()));
            continue;
        }
        if let Some((_, _, ref mut body)) = cur {
            body.push_str(line);
            body.push('\n');
        }
    }
    flush(&mut cur, &mut prompts, &mut skills);
    (prompts, skills)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncReadExt;
    use tokio::net::TcpListener;

    fn pane_row(pane_id: &str, pid: u32, cmd: &str, cwd: &str) -> String {
        let sep = starfane_tmux::TMUX_FIELD_SEP.to_string();
        [
            pane_id,
            "dev",
            "@1",
            "1",
            "0",
            &pid.to_string(),
            cmd,
            cwd,
            "1",
            "1",
            "1",
            "0",
            "0",
            "0",
            "0",
            "0",
            "10",
            "main",
            "",
            "500",
            "40",
        ]
        .join(&sep)
    }

    #[test]
    fn ssh_compound_output_parses_and_qualifies_host_prefix() {
        let row = pane_row("%12", 4242, "claude", "/srv/app");
        let ps_row = "4242 1 claude --model opus\n";
        let combined = format!("{row}\n{SSH_SPLIT_MARKER}\n{ps_row}");
        let host = HostId::new("tencent");
        let sessions =
            parse_ssh_compound_output(&host, "Tencent GPU", &combined, false, 12345).unwrap();
        assert_eq!(sessions.len(), 1);
        let s = &sessions[0];
        assert_eq!(s.session_id.as_str(), "tencent:tmux-%12");
        assert_eq!(s.pane.as_ref().unwrap().as_str(), "tencent:%12");
        assert_eq!(s.host_id.as_ref().unwrap().as_str(), "tencent");
        assert_eq!(s.host_display_name.as_deref(), Some("Tencent GPU"));
        assert_eq!(s.model.as_deref(), Some("opus"));
    }

    #[test]
    fn circuit_breaker_transitions_backoff_jitter_and_fast_fail() {
        let host = HostId::new("gpu-east");
        let mut cb = HostCircuitBreaker::new(host.as_str());
        assert_eq!(cb.status(), HostStatus::Online);
        assert_eq!(cb.next_retry_ms(), None);
        assert!(cb.fast_fail_if_offline(&host, 10_000).is_ok());

        // Failure #1 -> Degraded, +5s
        let (st1, r1) = cb.record_failure(100_000, "timeout 1");
        assert_eq!(st1, HostStatus::Degraded);
        assert_eq!(r1, 105_000);
        // Degraded does NOT fast-fail background reads (only Offline opens the circuit).
        assert!(cb.fast_fail_if_offline(&host, 101_000).is_ok());

        // Failure #2 -> Degraded, +10s
        let (st2, r2) = cb.record_failure(105_000, "timeout 2");
        assert_eq!(st2, HostStatus::Degraded);
        assert_eq!(r2, 115_000);

        // Failure #3 -> Offline, +15s ±10%
        let (st3, r3) = cb.record_failure(115_000, "timeout 3");
        assert_eq!(st3, HostStatus::Offline);
        let d3 = r3 - 115_000;
        assert!(
            (13_500..=16_500).contains(&d3),
            "expected 15s ±10%, got {d3}ms"
        );
        // Fast-fails immediately in Offline cooldown!
        let err = cb.fast_fail_if_offline(&host, 116_000).unwrap_err();
        assert_eq!(err.code, ErrorCode::Unavailable);
        assert!(err.message.contains("offline"));

        // Failure #4 -> Offline, +30s ±10%
        let (st4, r4) = cb.record_failure(140_000, "timeout 4");
        assert_eq!(st4, HostStatus::Offline);
        let d4 = r4 - 140_000;
        assert!(
            (27_000..=33_000).contains(&d4),
            "expected 30s ±10%, got {d4}ms"
        );

        // Failure #5 -> Offline, +60s ±10% (capped)
        let (st5, r5) = cb.record_failure(180_000, "timeout 5");
        assert_eq!(st5, HostStatus::Offline);
        let d5 = r5 - 180_000;
        assert!(
            (54_000..=66_000).contains(&d5),
            "expected 60s ±10%, got {d5}ms"
        );

        // reset_for_probe opens gate immediately without losing failure count until probe succeeds.
        cb.reset_for_probe();
        assert_eq!(cb.next_retry_ms(), None);
        assert!(cb.active_backoff_until(181_000).is_none());

        // record_success restores Online cleanly.
        cb.record_success();
        assert_eq!(cb.status(), HostStatus::Online);
        assert_eq!(cb.consecutive_failures(), 0);
        assert_eq!(cb.next_retry_ms(), None);
        assert!(!cb.is_retry_paused());
    }

    #[test]
    fn circuit_breaker_pause_retry_stops_backoff_and_resume_unpauses() {
        let host = HostId::new("gpu-paused");
        let mut cb = HostCircuitBreaker::new(host.as_str());
        for _ in 0..3 {
            cb.record_failure(200_000, "timeout");
        }
        assert_eq!(cb.status(), HostStatus::Offline);
        assert!(cb.next_retry_ms().is_some());
        assert!(!cb.is_retry_paused());

        // Pausing clears scheduled next_retry_ms and fast-fails with a paused message.
        cb.pause_retry();
        assert!(cb.is_retry_paused());
        assert_eq!(cb.next_retry_ms(), None);
        let err = cb.fast_fail_if_offline(&host, 201_000).unwrap_err();
        assert_eq!(err.code, ErrorCode::Unavailable);
        assert!(err.message.contains("paused"));

        // Further failures recorded while paused must NOT re-schedule a countdown.
        let (st, _) = cb.record_failure(202_000, "still unreachable");
        assert_eq!(st, HostStatus::Offline);
        assert!(cb.is_retry_paused());
        assert_eq!(cb.next_retry_ms(), None);

        // User-triggered reconnect unpauses cleanly.
        cb.reset_for_probe();
        assert!(!cb.is_retry_paused());
        assert_eq!(cb.next_retry_ms(), None);
        assert!(cb.fast_fail_if_offline(&host, 203_000).is_ok());
    }

    #[test]
    fn compound_v2_parses_all_sections_even_with_marker_text_in_tail() {
        let sep = starfane_tmux::FIELD_SEP;
        let p_claude = pane_row("%1", 1001, "claude", "/home/u/repo");
        let p_codex = pane_row("%2", 2002, "codex", "/home/u/app");
        let p_agy = pane_row("%3", 3003, "agy", "/home/u/ws");
        let remote_now_s = 1_760_000_000u64;
        let raw = format!(
            "{SEC_META}\n\
REMOTE_NOW_S={remote_now_s}\n\
REMOTE_HOME=/home/u\n\
\n{SEC_PANES}\n\
{p_claude}\n\
{p_codex}\n\
{p_agy}\n\
\n{SEC_PS}\n\
 1001     1    00:30 claude --model opus\n\
 2002     1    00:15 codex -m gpt-6.2-sol\n\
 3003     1    00:20 /home/u/.local/bin/agy --model gemini-4-neon-high\n\
\n{SEC_TAILS}\n\
__SF_TAIL_BEGIN__ %1\n\
editing nodes.rs with literal marker:\n\
{SEC_RESOLVE}\n\
Claude (1M context) 80% context left\n\
__SF_TAIL_END__ %1\n\
__SF_TAIL_BEGIN__ %2\n\
gpt-6.2-sol · ~/app · 90% left\n\
__SF_TAIL_END__ %2\n\
\n{SEC_RESOLVE}\n\
CLAUDE_SESS 1001 11 120 1759999980\n\
{{\"pid\":1001,\"sessionId\":\"cl-sess-1\",\"cwd\":\"/home/u/repo\",\"startedAt\":1759999972000}}\n\
AGY_LOCK 3003 /home/u/.gemini/antigravity-cli/presence/11111111-2222-3333-4444-555555555555.lock\n\
AGY_DB_SIG 99 4096 1759999990|0 -1 0\n\
AGY_DB_ROOTS_BEGIN\n\
11111111-2222-3333-4444-555555555555{sep}[\"file:///home/u/ws\"]{sep}IDLE{sep}2025-10-09T08:53:10Z{sep}2025-10-09T08:53:05Z{sep}4\n\
AGY_DB_ROOTS_END\n\
AGY_DB_CHILDREN_BEGIN\n\
child-conv-000001{sep}11111111-2222-3333-4444-555555555555{sep}reviewer{sep}RUNNING{sep}0\n\
AGY_DB_CHILDREN_END\n\
CODEX_ROLLOUT 201 512 1759999995 /home/u/.codex/sessions/2025/10/09/rollout-2025-10-09-aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee.jsonl\n\
{{\"type\":\"session_meta\",\"payload\":{{\"id\":\"aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee\",\"timestamp\":\"2025-10-09T08:53:10Z\",\"cwd\":\"/home/u/app\"}}}}\n\
\n{SEC_TR_STATS}\n\
101 1024 1759999990 /home/u/.claude/projects/-home-u-repo/cl-sess-1.jsonl\n\
201 512 1759999995 /home/u/.codex/sessions/2025/10/09/rollout-2025-10-09-aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee.jsonl\n\
301 2048 1759999992 /home/u/.gemini/antigravity-cli/brain/11111111-2222-3333-4444-555555555555/.system_generated/logs/transcript.jsonl\n"
        );

        let parsed = parse_ssh_compound_v2_output(&raw, 999).unwrap();
        assert_eq!(parsed.remote_now_ms, remote_now_s * 1_000);
        assert_eq!(parsed.remote_home, "/home/u");
        assert_eq!(parsed.panes.len(), 3);
        assert_eq!(parsed.claude_sessions.len(), 1);
        assert_eq!(parsed.codex_rollouts.len(), 1);
        assert_eq!(parsed.agy_locks_by_pid.get(&3003).unwrap().len(), 1);
        assert_eq!(parsed.tr_stats.len(), 3);

        // Reconcile into SshDiscoveryState -> verifies all 3 agents + AGY subagent + status-line metrics.
        let mut ds = SshDiscoveryState::default();
        let host = HostId::new("gpu");
        let rec = reconcile_ssh_discovery_v2(
            &mut ds,
            &host,
            "GPU",
            parsed,
            false,
            &HashSet::new(),
            500_000,
        );
        let sessions = rec.sessions;
        let need_mirror = rec.need_mirror;
        // 3 root panes + 1 AGY Swarm subagent child = 4 sessions
        assert_eq!(sessions.len(), 4);
        assert_eq!(need_mirror.len(), 3);

        let cl = sessions
            .iter()
            .find(|s| s.session_id.as_str() == "gpu:tmux-%1")
            .unwrap();
        assert_eq!(
            cl.transcript_path.as_deref(),
            Some("/home/u/.claude/projects/-home-u-repo/cl-sess-1.jsonl")
        );
        // Status line fallback picked up 20% used & 1M window!
        assert_eq!(
            cl.metrics.as_ref().and_then(|m| m.context_used_pct),
            Some(20.0)
        );
        assert_eq!(
            cl.metrics.as_ref().and_then(|m| m.context_window_tokens),
            Some(1_000_000)
        );

        let cx = sessions
            .iter()
            .find(|s| s.session_id.as_str() == "gpu:tmux-%2")
            .unwrap();
        assert!(cx
            .transcript_path
            .as_deref()
            .unwrap()
            .contains("aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee"));

        let agy = sessions
            .iter()
            .find(|s| s.session_id.as_str() == "gpu:tmux-%3")
            .unwrap();
        assert_eq!(agy.subagent_count, 1);
        assert_eq!(agy.active_subagents, 1);
        assert_eq!(agy.effort.as_deref(), Some("high"));

        let kid = sessions.iter().find(|s| s.is_subagent).unwrap();
        assert_eq!(kid.session_id.as_str(), "gpu:child-conv-000001");
        assert_eq!(
            kid.parent_session_id.as_ref().unwrap().as_str(),
            "gpu:tmux-%3"
        );
        assert_eq!(kid.state, SessionState::Working);
    }

    #[test]
    fn remote_clock_birth_isolation_blocks_skew_hijack_and_sibling_steal() {
        let host = HostId::new("remote-gpu");
        let mut ds = SshDiscoveryState::default();
        // Remote host clock is 1_760_000_000s, while Hub clock is arbitrarily 45 seconds behind!
        let remote_now_s = 1_760_000_000u64;
        let hub_now_ms = (remote_now_s - 45) * 1_000;

        // Register a freshly spawned Codex pane at remote_now_s - 2s (hub_now_ms - 2s).
        ds.spawned_panes.insert(
            PaneId::new("%10"),
            SshSpawnedPaneMeta {
                remote_spawned_at_ms: (remote_now_s - 2) * 1_000,
                hub_spawned_at_ms: hub_now_ms - 2_000,
                agent: AgentKind::Codex,
                cwd: "/home/u/.agent_session".into(),
                git_root: None,
                tmux_target: "agent-session:1.0".into(),
                tmux_label: "agent-session-codex-1".into(),
                model: Some("gpt-6.2-sol".into()),
                effort: Some("high".into()),
                service_tier: None,
                agy_orchestrator: None,
            },
        );

        // Historical rollout created 60 seconds BEFORE remote spawn (still AFTER Hub's skewed clock!).
        // If Hub clock were mistakenly used, this historical rollout would appear "post-birth"!
        let p10 = pane_row("%10", 5001, "codex", "/home/u/.agent_session");
        let raw_single = format!(
            "{SEC_META}\nREMOTE_NOW_S={remote_now_s}\nREMOTE_HOME=/home/u\n\
\n{SEC_PANES}\n{p10}\n\
\n{SEC_PS}\n 5001 1 00:02 codex -m gpt-6.2-sol\n\
\n{SEC_TAILS}\n\
\n{SEC_RESOLVE}\n\
CODEX_ROLLOUT 55 900 {} /home/u/.codex/sessions/2025/10/09/rollout-old-00000000-0000-0000-0000-000000000001.jsonl\n\
{{\"type\":\"session_meta\",\"payload\":{{\"id\":\"00000000-0000-0000-0000-000000000001\",\"timestamp\":\"2025-10-09T08:52:20Z\",\"cwd\":\"/home/u/.agent_session\"}}}}\n\
\n{SEC_TR_STATS}\n\
55 900 {} /home/u/.codex/sessions/2025/10/09/rollout-old-00000000-0000-0000-0000-000000000001.jsonl\n",
            remote_now_s - 60,
            remote_now_s - 60,
        );
        let parsed1 = parse_ssh_compound_v2_output(&raw_single, hub_now_ms).unwrap();
        let sessions1 = reconcile_ssh_discovery_v2(
            &mut ds,
            &host,
            "Remote GPU",
            parsed1,
            false,
            &HashSet::new(),
            hub_now_ms,
        )
        .sessions;
        assert_eq!(sessions1.len(), 1);
        assert_eq!(
            sessions1[0].transcript_path, None,
            "pre-birth historical rollout must NEVER be hijacked despite 45s Hub/Remote clock skew"
        );
        assert_eq!(sessions1[0].model.as_deref(), Some("gpt-6.2-sol"));
        assert_eq!(sessions1[0].effort.as_deref(), Some("high"));

        // Two sibling Codex panes in the SAME cwd (`/home/u/.agent_session`) with a post-birth rollout:
        // `unique_in_cwd == false` => NEITHER pane may guess/steal the rollout!
        let p11 = pane_row("%11", 5002, "codex", "/home/u/.agent_session");
        let raw_two = format!(
            "{SEC_META}\nREMOTE_NOW_S={remote_now_s}\nREMOTE_HOME=/home/u\n\
\n{SEC_PANES}\n{p10}\n{p11}\n\
\n{SEC_PS}\n 5001 1 00:02 codex -m gpt-6.2-sol\n 5002 1 00:01 codex -m gpt-6.2-sol\n\
\n{SEC_TAILS}\n\
\n{SEC_RESOLVE}\n\
CODEX_ROLLOUT 56 900 {remote_now_s} /home/u/.codex/sessions/2025/10/09/rollout-new-00000000-0000-0000-0000-000000000002.jsonl\n\
{{\"type\":\"session_meta\",\"payload\":{{\"id\":\"00000000-0000-0000-0000-000000000002\",\"timestamp\":\"2025-10-09T08:53:20Z\",\"cwd\":\"/home/u/.agent_session\"}}}}\n\
\n{SEC_TR_STATS}\n\
56 900 {remote_now_s} /home/u/.codex/sessions/2025/10/09/rollout-new-00000000-0000-0000-0000-000000000002.jsonl\n",
        );
        let parsed2 = parse_ssh_compound_v2_output(&raw_two, hub_now_ms + 3_000).unwrap();
        let sessions2 = reconcile_ssh_discovery_v2(
            &mut ds,
            &host,
            "Remote GPU",
            parsed2,
            false,
            &HashSet::new(),
            hub_now_ms + 3_000,
        )
        .sessions;
        assert_eq!(sessions2.len(), 2);
        assert!(
            sessions2.iter().all(|s| s.transcript_path.is_none()),
            "sibling unlocked Codex panes in same cwd must not hijack each other's rollout"
        );
    }

    #[test]
    fn remote_codex_multi_pane_same_cwd_resume_title_match_blank_isolation_and_new_clear() {
        let host = HostId::new("mac-xiling");
        let mut ds = SshDiscoveryState::default();
        let remote_now_s = 1_795_620_000u64;
        let hub_now_ms = remote_now_s * 1_000;

        // Reproduces live `mac-xiling`:
        // - `%20` (blank) & `%21` (resumed Nov 10 thread) share `/Users/xiling/Work/chatgpt-register`
        // - `%33` (resumed Oct 24 thread, NOT in `tr_stats`!) & `%34` (resumed Nov 8 thread) & `%37` (blank)
        //   all share `/Users/xiling/Work/Einsia`
        // - `%31` is Claude stuck on project MCP confirmation prompt (`NeedsPermission`)
        let p20 = pane_row("%20", 1001, "codex", "/Users/xiling/Work/chatgpt-register");
        let p21 = pane_row("%21", 1002, "codex", "/Users/xiling/Work/chatgpt-register");
        let p33 = pane_row("%33", 1003, "codex", "/Users/xiling/Work/Einsia");
        let p34 = pane_row("%34", 1004, "codex", "/Users/xiling/Work/Einsia");
        let p37 = pane_row("%37", 1005, "codex", "/Users/xiling/Work/Einsia");
        let p31 = pane_row(
            "%31",
            1006,
            "claude",
            "/Users/xiling/Work/openkernelchallenge",
        );

        let us = '\x1f';
        let raw_t1 = format!(
            "{SEC_META}\nREMOTE_NOW_S={remote_now_s}\nREMOTE_HOME=/Users/xiling\n\
\n{SEC_PANES}\n{p20}\n{p21}\n{p33}\n{p34}\n{p37}\n{p31}\n\
\n{SEC_PS}\n\
 1001 1 00:10 codex\n\
 1002 1 00:10 codex\n\
 1003 1 00:10 codex\n\
 1004 1 00:10 codex\n\
 1005 1 00:10 codex\n\
 1006 1 00:10 claude --allow-dangerously-skip-permissions\n\
\n{SEC_TAILS}\n\
__SF_TAIL_BEGIN__ %20\n› Ask Codex to do anything\n  GPT-6.1-Sol low · ~/Work/chatgpt-register\n  ← for agents · ? for shortcuts\n__SF_TAIL_END__ %20\n\
__SF_TAIL_BEGIN__ %21\n› Ask Codex to do anything\n  GPT-6.1-Sol high · ~/Work/chatgpt-register · 新增 zjc API 并按本地样式打包\n  ← for agents · ? for shortcuts\n__SF_TAIL_END__ %21\n\
__SF_TAIL_BEGIN__ %33\n› Ask Codex to do anything\n  GPT-6.1-Sol medium · ~/Work/Einsia · 测试该出口访问网站是否需要代理\n  ← for agents · ? for shortcuts\n__SF_TAIL_END__ %33\n\
__SF_TAIL_BEGIN__ %34\n› Ask Codex to do anything\n  GPT-6.1-Sol high · ~/Work/Einsia · 只读查看 vm2api+magpie 项目及连接方式\n  ← for agents · ? for shortcuts\n__SF_TAIL_END__ %34\n\
__SF_TAIL_BEGIN__ %37\n› Ask Codex to do anything\n  GPT-6.1-Sol low · ~/Work/Einsia\n  ← for agents · ? for shortcuts\n__SF_TAIL_END__ %37\n\
__SF_TAIL_BEGIN__ %31\n  New MCP server found in this project: ida-pro\n  Use this and all future MCP servers in this project\n  ❯ Continue without using this MCP server\n  Enter to confirm · Esc to cancel\n__SF_TAIL_END__ %31\n\
\n{SEC_RESOLVE}\n\
CODEX_DB_SIG 1:1:1|0:0:0\n\
CODEX_DB_BEGIN\n\
01a1c31c{us}/Users/xiling/.codex/sessions/2026/11/10/r-21.jsonl{us}/Users/xiling/Work/chatgpt-register{us}新增 zjc API 并按本地样式打包{us}1794300000{us}1795550000\n\
01a1bb5d{us}/Users/xiling/.codex/sessions/2026/11/08/r-34.jsonl{us}/Users/xiling/Work/Einsia{us}只读查看 vm2api+magpie 项目及连接方式{us}1794100000{us}1795200000\n\
01a16c82{us}/Users/xiling/.codex/sessions/2026/10/24/r-33.jsonl{us}/Users/xiling/Work/Einsia{us}测试该出口访问网站是否需要代理{us}1792800000{us}1794900000\n\
CODEX_DB_END\n\
\n{SEC_TR_STATS}\n\
101 2970000 1795550000 /Users/xiling/.codex/sessions/2026/11/10/r-21.jsonl\n\
102 20100000 1795200000 /Users/xiling/.codex/sessions/2026/11/08/r-34.jsonl\n"
        );
        // Note: `%33` (`r-33.jsonl`) is deliberately OMITTED from `SEC_TR_STATS` to prove tick-1
        // mirror scheduling works even for older resumed threads below top-30 SQLite rows!
        let parsed1 = parse_ssh_compound_v2_output(&raw_t1, hub_now_ms).unwrap();
        let res1 = reconcile_ssh_discovery_v2(
            &mut ds,
            &host,
            "mac-xiling",
            parsed1,
            false,
            &HashSet::new(),
            hub_now_ms,
        );
        let find_s = |res: &SshReconcileResult, pane: &str| -> SessionRecord {
            res.sessions
                .iter()
                .find(|s| s.session_id.as_str() == format!("mac-xiling:tmux-{pane}"))
                .unwrap()
                .clone()
        };

        let s20 = find_s(&res1, "%20");
        assert_eq!(s20.transcript_path, None);
        assert_eq!(s20.model.as_deref(), Some("gpt-6.1-sol"));
        assert_eq!(s20.effort.as_deref(), Some("low"));

        let s21 = find_s(&res1, "%21");
        assert_eq!(
            s21.transcript_path.as_deref(),
            Some("/Users/xiling/.codex/sessions/2026/11/10/r-21.jsonl")
        );
        assert_eq!(s21.model.as_deref(), Some("gpt-6.1-sol"));
        assert_eq!(s21.effort.as_deref(), Some("high"));

        let s33 = find_s(&res1, "%33");
        assert_eq!(
            s33.transcript_path.as_deref(),
            Some("/Users/xiling/.codex/sessions/2026/10/24/r-33.jsonl")
        );
        assert_eq!(s33.model.as_deref(), Some("gpt-6.1-sol"));
        assert_eq!(s33.effort.as_deref(), Some("medium"));
        // Tick-1 mirror scheduled even though `r-33.jsonl` was absent from `SEC_TR_STATS`!
        assert!(
            res1.need_mirror
                .iter()
                .any(|(p, _, path, st)| p.as_str() == "%33"
                    && path.ends_with("r-33.jsonl")
                    && st.is_none()),
            "expected tick-1 mirror entry with stat=None for %33: {:?}",
            res1.need_mirror
        );

        let s34 = find_s(&res1, "%34");
        assert_eq!(
            s34.transcript_path.as_deref(),
            Some("/Users/xiling/.codex/sessions/2026/11/08/r-34.jsonl")
        );
        assert_eq!(s34.model.as_deref(), Some("gpt-6.1-sol"));
        assert_eq!(s34.effort.as_deref(), Some("high"));

        let s37 = find_s(&res1, "%37");
        assert_eq!(s37.transcript_path, None);
        assert_eq!(s37.model.as_deref(), Some("gpt-6.1-sol"));
        assert_eq!(s37.effort.as_deref(), Some("low"));

        let s31 = find_s(&res1, "%31");
        assert_eq!(s31.state, SessionState::NeedsPermission);

        // Tick 2: user runs `/new` inside `%21` (status bar becomes blank `GPT-6.1-Sol low · ~/Work/chatgpt-register`)
        // -> stale title binding is dropped cleanly, while `%33` & `%34` stay authoritatively bound!
        let raw_t2 = format!(
            "{SEC_META}\nREMOTE_NOW_S={}\nREMOTE_HOME=/Users/xiling\n\
\n{SEC_PANES}\n{p20}\n{p21}\n{p33}\n{p34}\n{p37}\n{p31}\n\
\n{SEC_PS}\n\
 1001 1 00:20 codex\n\
 1002 1 00:20 codex\n\
 1003 1 00:20 codex\n\
 1004 1 00:20 codex\n\
 1005 1 00:20 codex\n\
 1006 1 00:20 claude --allow-dangerously-skip-permissions\n\
\n{SEC_TAILS}\n\
__SF_TAIL_BEGIN__ %21\n› Ask Codex to do anything\n  GPT-6.1-Sol low · ~/Work/chatgpt-register\n  ← for agents · ? for shortcuts\n__SF_TAIL_END__ %21\n\
\n{SEC_RESOLVE}\n\
CODEX_DB_SIG 1:1:1|0:0:0\n\
\n{SEC_TR_STATS}\n\
102 20100000 1795200000 /Users/xiling/.codex/sessions/2026/11/08/r-34.jsonl\n",
            remote_now_s + 10
        );
        let parsed2 = parse_ssh_compound_v2_output(&raw_t2, hub_now_ms + 10_000).unwrap();
        let res2 = reconcile_ssh_discovery_v2(
            &mut ds,
            &host,
            "mac-xiling",
            parsed2,
            false,
            &HashSet::new(),
            hub_now_ms + 10_000,
        );
        let s21_after = find_s(&res2, "%21");
        assert_eq!(
            s21_after.transcript_path, None,
            "switching %21 to blank /new prompt must clear stale title binding"
        );
        assert_eq!(s21_after.model.as_deref(), Some("gpt-6.1-sol"));
        assert_eq!(s21_after.effort.as_deref(), Some("low"));
        assert_eq!(
            find_s(&res2, "%34").transcript_path.as_deref(),
            Some("/Users/xiling/.codex/sessions/2026/11/08/r-34.jsonl")
        );
        assert_eq!(
            find_s(&res2, "%33").transcript_path.as_deref(),
            Some("/Users/xiling/.codex/sessions/2026/10/24/r-33.jsonl")
        );
    }

    #[test]
    fn remote_heuristic_tail_state_transitions_trust_update_and_turn_complete() {
        let mut watch = HashMap::new();
        let pane = PaneId::new("%7");
        let qsid = SessionId::new("gpu:tmux-%7");
        let qpane = PaneId::new("gpu:%7");

        // 1. Folder trust prompt -> NeedsPermission + heuristic event
        let (st, _, _, err, ev) = apply_ssh_pane_tail_watch(
            &mut watch,
            &pane,
            &qsid,
            &qpane,
            AgentKind::Codex,
            Some("/home/u/repo"),
            None,
            "Folder access\nTrust this folder?\n› 1. Trust and continue",
            SessionState::Starting,
            1_000,
        );
        assert_eq!(st, SessionState::NeedsPermission);
        assert!(err.is_some());
        assert_eq!(ev.unwrap().kind, EventKind::NeedsPermission);

        // 2. Output changes -> Working
        let (st, _, _, err, ev) = apply_ssh_pane_tail_watch(
            &mut watch,
            &pane,
            &qsid,
            &qpane,
            AgentKind::Codex,
            Some("/home/u/repo"),
            None,
            "Working on your request...\nThinking...",
            SessionState::Idle,
            4_000,
        );
        assert_eq!(st, SessionState::Working);
        assert_eq!(err, None);
        assert!(ev.is_none());

        // 3. Three unchanged ticks -> Idle + TurnComplete heuristic event
        for tick in 1..=2 {
            let (st, _, _, _, ev) = apply_ssh_pane_tail_watch(
                &mut watch,
                &pane,
                &qsid,
                &qpane,
                AgentKind::Codex,
                Some("/home/u/repo"),
                None,
                "Working on your request...\nThinking...",
                SessionState::Idle,
                4_000 + tick * 3_000,
            );
            assert_eq!(st, SessionState::Working);
            assert!(ev.is_none());
        }
        let (st, _, _, _, ev) = apply_ssh_pane_tail_watch(
            &mut watch,
            &pane,
            &qsid,
            &qpane,
            AgentKind::Codex,
            Some("/home/u/repo"),
            None,
            "Working on your request...\nThinking...",
            SessionState::Idle,
            13_000,
        );
        assert_eq!(st, SessionState::Idle);
        assert_eq!(ev.unwrap().kind, EventKind::TurnComplete);

        // 4. Interactive multi-choice question prompt on remote SSH pane -> NeedsInput + recovers on completion.
        let codex_q = "\
Question 1/2
Pick deployment mode?
› 1. Docker Compose (Recommended)
  2. Native
tab or esc to add notes · enter to submit
gpt-5.4 high · 90% context left · ~/repo
";
        let (st, _, _, err, ev) = apply_ssh_pane_tail_watch(
            &mut watch,
            &pane,
            &qsid,
            &qpane,
            AgentKind::Codex,
            Some("/home/u/repo"),
            None,
            codex_q,
            SessionState::Idle,
            16_000,
        );
        assert_eq!(st, SessionState::NeedsInput);
        assert_eq!(
            err.as_deref(),
            Some("interactive question awaiting selection in Codex")
        );
        assert_eq!(ev.unwrap().kind, EventKind::NeedsInput);

        let (st, _, _, err, _) = apply_ssh_pane_tail_watch(
            &mut watch,
            &pane,
            &qsid,
            &qpane,
            AgentKind::Codex,
            Some("/home/u/repo"),
            None,
            "Applying Docker Compose setup...\n› Ask Codex to do anything\n? for shortcuts\n",
            SessionState::NeedsInput,
            19_000,
        );
        assert_eq!(st, SessionState::Working);
        assert_eq!(err, None);

        let frozen_compacting = "⣽  Compacting conversation… (23s · esc to cancel)\n────────────────────────────────────────\nesc to cancel\n";
        for ts in [22_000, 25_000, 28_000, 31_000] {
            let (st_busy, _, _, _, ev_busy) = apply_ssh_pane_tail_watch(
                &mut watch,
                &pane,
                &qsid,
                &qpane,
                AgentKind::Agy,
                Some("/home/u/repo"),
                None,
                frozen_compacting,
                SessionState::Idle,
                ts,
            );
            assert_eq!(st_busy, SessionState::Working);
            assert!(ev_busy.is_none());
        }
    }

    #[test]
    fn parse_capture_and_dispatch_rtt1_helpers() {
        let host = HostId::new("gpu");
        let pane = PaneId::new("%5");
        for sep in ["\t", "\x1f", "\\037"] {
            let cap_raw = format!(
                "META:100{sep}24{sep}0{sep}0\nSTART_IDX:120\n__SF_CAP_BODY__\nline1\nline2\nline3\n"
            );
            let pv = parse_capture_pane_output(&host, &pane, &CaptureRequest::tail(4), &cap_raw)
                .unwrap();
            assert_eq!(pv.pane_id.as_str(), "gpu:%5");
            assert_eq!(pv.total_lines, 124);
            assert_eq!(pv.start_line, 120);
            assert!(pv.has_more);
            assert_eq!(pv.next_before_line, Some(120));
            assert_eq!(pv.text, "line1\nline2\nline3");

            let disp_raw = format!(
                "STATUS:OK:1:codex\nPOST_META:0{sep}0{sep}10\n__SF_PRE__\n› \n__SF_PRE_END__\n__SF_POST__\nWorking...\n__SF_POST_END__\n"
            );
            match parse_dispatch_rtt1_output(&disp_raw).unwrap() {
                ParsedDispatchRtt1::Ok {
                    exited_copy_mode,
                    pane_cmd,
                    post_meta,
                    pre_screen,
                    post_screen,
                } => {
                    assert!(exited_copy_mode);
                    assert_eq!(pane_cmd, "codex");
                    assert_eq!(parse_post_meta(&post_meta), Some((false, false, 10)));
                    assert_eq!(pre_screen.trim(), "›");
                    assert_eq!(post_screen.trim(), "Working...");
                }
                other => panic!("unexpected parse result: {other:?}"),
            }
        }

        // Base64 roundtrip matches uploads::decode_base64.
        let sample = b"\x89PNG\r\n\x1a\nhello-world-123";
        let b64 = encode_base64(sample);
        assert_eq!(crate::core::uploads::decode_base64(&b64).unwrap(), sample);

        // 7-field META populates pane geometry + detached single-pane can_resize cleanly.
        let raw_detached = "META:120\t40\t0\t0\t80\t1\t0\nSTART_IDX:156\n__SF_CAP_BODY__\na\nb\n";
        let pv_detached =
            parse_capture_pane_output(&host, &pane, &CaptureRequest::tail(10), raw_detached)
                .unwrap();
        assert_eq!(pv_detached.pane_width, Some(80));
        assert_eq!(pv_detached.pane_height, Some(40));
        assert_eq!(pv_detached.can_resize, Some(true));

        let raw_attached = "META:120\t24\t0\t0\t80\t1\t1\nSTART_IDX:140\n__SF_CAP_BODY__\na\nb\n";
        let pv_attached =
            parse_capture_pane_output(&host, &pane, &CaptureRequest::tail(10), raw_attached)
                .unwrap();
        assert_eq!(pv_attached.pane_width, Some(80));
        assert_eq!(pv_attached.pane_height, Some(24));
        assert_eq!(pv_attached.can_resize, Some(false));
    }

    #[test]
    fn compound_v2_parses_tab_and_tmux35a_octal_037_panes() {
        let tmux35a_line = "%1\\037ai-codex\\037@1\\0370\\0370\\0379436\\037zsh\\037/Users/xiling\\0371\\0370\\0370\\0370\\0370\\0370\\0370\\0378\\03746\\037arxiv-chrome-exten\\037\\037774\\03748";
        let tab_line = tmux35a_line.replace("\\037", "\t");
        for pane_line in [&tab_line, &tmux35a_line.to_string()] {
            let raw = format!(
                "{SEC_META}\nREMOTE_NOW_S=1760000000\nREMOTE_HOME=/Users/xiling\n\n\
                 {SEC_PANES}\n{pane_line}\n\n\
                 {SEC_PS}\n 9436 1 05:00 -zsh\n\n\
                 {SEC_TAILS}\n\n{SEC_RESOLVE}\n\n{SEC_TR_STATS}\n"
            );
            let parsed = parse_ssh_compound_v2_output(&raw, 999).unwrap();
            assert_eq!(parsed.panes.len(), 1);
            let p = &parsed.panes[0];
            assert_eq!(p.pane_id.as_str(), "%1");
            assert_eq!(p.session_name, "ai-codex");
            assert_eq!(p.window_name, "arxiv-chrome-exten");
            assert_eq!(p.session_group, "");
            assert_eq!(p.history_size, 774);
            assert_eq!(p.pane_height, 48);
        }
    }

    #[tokio::test]
    async fn peer_provider_fails_over_across_candidate_endpoints_and_prefixes_sessions() {
        // Bind an ephemeral local TCP listener serving a minimal `/api/state` response.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let live_addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 2048];
            let _ = sock.read(&mut buf).await;
            let body = serde_json::json!({
                "ok": true,
                "data": {
                    "sessions": [{
                        "session_id": "sess-99",
                        "agent": "codex",
                        "pane": "%4",
                        "pane_resolution": "env",
                        "cwd": "/Users/xiling/app",
                        "state": "idle",
                        "state_since_ms": 100,
                        "last_event_ms": 200,
                        "confidence": "exact",
                        "tmux_target": "work:1.0",
                        "tmux_label": "work-app"
                    }]
                }
            })
            .to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        });

        let cfg = NodeConfig {
            id: "mac-xiling".into(),
            display_name: Some("Mac Xiling".into()),
            kind: NodeKindConfig::Peer,
            enabled: true,
            // First endpoint is closed/unreachable; second endpoint is our live server -> failover!
            endpoints: vec!["http://127.0.0.1:1".into(), format!("http://{live_addr}")],
            ..NodeConfig::default()
        };
        let provider = PeerDaemonNodeProvider::new(&cfg);
        assert_eq!(provider.notify_ownership(), NotifyOwnership::NodeLocal);

        let snap = provider.sync("Mac Xiling").await.unwrap();
        assert_eq!(snap.host.status, HostStatus::Online);
        assert!(provider.rtt_ms().is_some());
        assert_eq!(
            snap.host.active_endpoint.as_deref(),
            Some(format!("http://{live_addr}").as_str())
        );
        assert_eq!(snap.sessions.len(), 1);
        assert_eq!(snap.sessions[0].session_id.as_str(), "mac-xiling:sess-99");
        assert_eq!(
            snap.sessions[0].pane.as_ref().unwrap().as_str(),
            "mac-xiling:%4"
        );
        assert_eq!(
            snap.sessions[0].host_id.as_ref().unwrap().as_str(),
            "mac-xiling"
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn peer_provider_proxies_tmux_sessions_spawn_and_image_upload() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let live_addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            for _ in 0..4 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 8192];
                let n = sock.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                let body = if first_line.starts_with("GET /api/tmux/sessions") {
                    serde_json::json!({
                        "ok": true,
                        "data": { "sessions": ["agent-session", "work"] }
                    })
                } else if first_line.starts_with("POST /api/sessions/spawn") {
                    // Verify `host_id` is NOT forwarded to peer (prevents federation loops!).
                    let json_body = req.split("\r\n\r\n").nth(1).unwrap_or("{}");
                    let parsed: Value = serde_json::from_str(json_body).unwrap();
                    assert!(parsed.get("host_id").is_none());
                    let expected_auto = parsed.get("tmux_session").and_then(Value::as_str)
                        == Some(starfane_tmux::DEFAULT_AGENT_AUTO_SESSION);
                    assert_eq!(
                        parsed
                            .get("auto_spawned")
                            .and_then(Value::as_bool)
                            .unwrap_or(false),
                        expected_auto
                    );
                    serde_json::json!({
                        "ok": true,
                        "data": {
                            "session_id": "tmux-%8",
                            "pane_id": "%8",
                            "tmux_target": "work:2.0",
                            "tmux_label": "work-codex-1",
                            "agent": "codex",
                            "model": "gpt-6.2-sol",
                            "effort": "high",
                            "cwd": "/srv/peer/.agent_session"
                        }
                    })
                } else if first_line.starts_with("POST /api/uploads/image") {
                    serde_json::json!({
                        "ok": true,
                        "data": {
                            "id": "img-1",
                            "path": "/srv/peer/.starfane/inputs/img-1.png",
                            "filename": "shot.png",
                            "mime": "image/png",
                            "size_bytes": 67,
                            "preview_url": "/api/uploads/img-1"
                        }
                    })
                } else {
                    serde_json::json!({ "ok": false, "error": "unexpected path" })
                }
                .to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let cfg = NodeConfig {
            id: "peer-a".into(),
            kind: NodeKindConfig::Peer,
            enabled: true,
            endpoints: vec![format!("http://{live_addr}")],
            ..NodeConfig::default()
        };
        let provider = PeerDaemonNodeProvider::new(&cfg);

        let sessions = provider.list_tmux_sessions().await.unwrap();
        assert_eq!(sessions, vec!["agent-session", "work"]);

        let outcome = provider
            .spawn_session(
                "Peer A",
                &RemoteSpawnReq {
                    agent: AgentKind::Codex,
                    project_root: None,
                    tmux_session: "work".into(),
                    window_name: None,
                    model: Some("gpt-6.2-sol".into()),
                    effort: Some(Effort::High),
                    service_tier: None,
                    agy_orchestrator: None,
                    permission_mode: None,
                    codex_sandbox: None,
                    codex_approval: None,
                    codex_web_search: false,
                    prompt: None,
                    known_host_projects: Vec::new(),
                    create_dir: false,
                    auto_spawned: false,
                },
            )
            .await
            .unwrap();
        let auto_outcome = provider
            .spawn_session(
                "Peer A",
                &RemoteSpawnReq {
                    agent: AgentKind::Codex,
                    project_root: None,
                    tmux_session: starfane_tmux::DEFAULT_AGENT_AUTO_SESSION.into(),
                    window_name: None,
                    model: None,
                    effort: None,
                    service_tier: None,
                    agy_orchestrator: None,
                    permission_mode: None,
                    codex_sandbox: None,
                    codex_approval: None,
                    codex_web_search: false,
                    prompt: None,
                    known_host_projects: Vec::new(),
                    create_dir: false,
                    auto_spawned: true,
                },
            )
            .await
            .unwrap();
        assert_eq!(auto_outcome.session.session_id.as_str(), "peer-a:tmux-%8");
        assert_eq!(outcome.session.session_id.as_str(), "peer-a:tmux-%8");
        assert_eq!(outcome.session.pane.as_ref().unwrap().as_str(), "peer-a:%8");
        assert_eq!(outcome.response["session_id"], "peer-a:tmux-%8");
        assert_eq!(outcome.response["pane_id"], "peer-a:%8");
        assert_eq!(outcome.response["host_id"], "peer-a");

        // Stage a real 1x1 PNG file to peer `/api/uploads/image`.
        let tmp_img = std::env::temp_dir().join(format!("sf-peer-stage-{}.png", id::new_id("T")));
        let png_bytes = crate::core::uploads::decode_base64(
            "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==",
        )
        .unwrap();
        std::fs::write(&tmp_img, &png_bytes).unwrap();
        let staged = provider
            .stage_input_files(&[("shot.png".into(), tmp_img.clone())])
            .await
            .unwrap();
        assert_eq!(
            staged.get(&tmp_img).map(String::as_str),
            Some("/srv/peer/.starfane/inputs/img-1.png")
        );
        let _ = std::fs::remove_file(&tmp_img);
        server.await.unwrap();
    }

    #[test]
    fn decode_chunked_parses_valid_and_rejects_truncated_streams() {
        let valid = b"5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n";
        assert_eq!(decode_chunked(valid).unwrap(), b"hello world");

        let truncated_no_zero = b"5\r\nhello\r\n";
        assert!(decode_chunked(truncated_no_zero).is_err());

        let truncated_mid = b"5\r\nhel";
        assert!(decode_chunked(truncated_mid).is_err());
    }

    #[tokio::test]
    async fn peer_provider_handles_chunked_response_and_missing_confidence_field() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let live_addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 2048];
            let _ = sock.read(&mut buf).await;
            // Hand-crafted older peer payload omitting `confidence`, `pane_resolution`, `state_since_ms`
            let body = serde_json::json!({
                "ok": true,
                "data": {
                    "sessions": [{
                        "session_id": "legacy-peer-1",
                        "agent": "claude",
                        "pane": "%7",
                        "state": "idle"
                    }]
                }
            })
            .to_string();
            let chunk = format!("{:x}\r\n{}\r\n0\r\n\r\n", body.len(), body);
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{chunk}"
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        });

        let cfg = NodeConfig {
            id: "old-peer".into(),
            kind: NodeKindConfig::Peer,
            enabled: true,
            endpoints: vec![format!("http://{live_addr}")],
            ..NodeConfig::default()
        };
        let provider = PeerDaemonNodeProvider::new(&cfg);
        let snap = provider.sync("Old Peer").await.unwrap();
        assert_eq!(snap.sessions.len(), 1);
        assert_eq!(snap.sessions[0].confidence, Confidence::Heuristic);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn ssh_provider_stages_files_atomically_and_mirrors_remote_transcript_with_zero_rtt_cache(
    ) {
        let root = std::env::temp_dir().join(format!("sf-nodes-ssh-test-{}", id::new_id("T")));
        let state_dir = root.join("state");
        let remote_home = root.join("remote_home");
        let fake_ssh = root.join("fake-ssh");
        let calls_log = root.join("ssh_calls.log");
        std::fs::create_dir_all(&state_dir).unwrap();
        std::fs::create_dir_all(remote_home.join(".claude/projects/-home-u-demo")).unwrap();

        let tr_path = remote_home.join(".claude/projects/-home-u-demo/cl-e2e-1.jsonl");
        let tr_body = concat!(
            r#"{"type":"user","timestamp":"2026-11-25T10:00:00Z","message":{"role":"user","content":"hello remote ssh"}}"#,
            "\n",
            r#"{"type":"assistant","timestamp":"2026-11-25T10:00:05Z","message":{"id":"m1","model":"claude-opus-4-6","stop_reason":"end_turn","content":[{"type":"text","text":"remote reply ok"}],"usage":{"input_tokens":1200,"cache_read_input_tokens":800,"cache_creation_input_tokens":0,"output_tokens":300}}}"#,
            "\n"
        );
        std::fs::write(&tr_path, tr_body).unwrap();

        let script_body = format!(
            r#"#!/bin/sh
printf 'CALL\n' >> "{log}"
if [ "$1" = "-O" ] && [ "$2" = "exit" ]; then
  exit 0
fi
while [ "$#" -gt 0 ]; do
  if [ "$1" = "--" ]; then
    shift
    break
  fi
  shift
done
export HOME="{rhome}"
exec /bin/sh -c "$1"
"#,
            log = calls_log.display(),
            rhome = remote_home.display()
        );
        std::fs::write(&fake_ssh, script_body).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&fake_ssh, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        let cfg = NodeConfig {
            id: "ssh-box".into(),
            display_name: Some("SSH Box".into()),
            kind: NodeKindConfig::Ssh,
            enabled: true,
            ssh_target: "demo@ssh-box".into(),
            ssh_bin: fake_ssh.to_string_lossy().into_owned(),
            ..NodeConfig::default()
        };
        let provider = SshMuxNodeProvider::with_shared_caches(
            &cfg,
            &state_dir,
            Arc::new(RemoteTranscriptMirror::new(state_dir.clone())),
            Arc::new(TranscriptIndexCache::default()),
        );

        // 1. Stage a local file via ControlMaster stdin -> 0600 atomic write + dedup cache hit.
        let local_input = root.join("paste-1.md");
        std::fs::write(&local_input, b"hello remote staged paste").unwrap();
        let staged1 = provider
            .stage_input_files(&[("paste-1.md".into(), local_input.clone())])
            .await
            .unwrap();
        let remote_dst = staged1.get(&local_input).unwrap();
        assert_eq!(
            remote_dst,
            &format!(
                "{}/.cache/starfane/inputs/paste-1.md",
                remote_home.display()
            )
        );
        assert_eq!(
            std::fs::read(remote_dst).unwrap(),
            b"hello remote staged paste"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(remote_dst).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let calls_after_stage1 = std::fs::read_to_string(&calls_log).unwrap().lines().count();
        assert_eq!(calls_after_stage1, 1);

        // Second stage of the exact same file hits `staged_cache` -> 0 SSH calls!
        let staged2 = provider
            .stage_input_files(&[("paste-1.md".into(), local_input.clone())])
            .await
            .unwrap();
        assert_eq!(staged2.get(&local_input).unwrap(), remote_dst);
        let calls_after_stage2 = std::fs::read_to_string(&calls_log).unwrap().lines().count();
        assert_eq!(calls_after_stage2, 1);

        // 2. Seed SshDiscoveryState session_lookup with the remote Claude transcript and call
        //    `fetch_transcript`: first call mirrors in 1 SSH RTT; second call with matching stat uses 0 SSH RTTs!
        #[cfg(unix)]
        let tr_stat = {
            use std::os::unix::fs::MetadataExt;
            let meta = std::fs::metadata(&tr_path).unwrap();
            RemoteFileStat {
                ino: meta.ino(),
                size: meta.len(),
                mtime_s: meta.mtime(),
            }
        };
        #[cfg(not(unix))]
        let tr_stat = RemoteFileStat {
            ino: 1,
            size: tr_body.len() as u64,
            mtime_s: 1_760_000_000,
        };
        {
            let mut ds = provider.discovery.lock().unwrap();
            ds.remote_home = Some(remote_home.to_string_lossy().into_owned());
            ds.session_lookup.insert(
                SessionId::new("tmux-%9"),
                RemoteSessionLookup {
                    agent: AgentKind::Claude,
                    remote_path: tr_path.to_string_lossy().into_owned(),
                    latest_stat: Some(tr_stat),
                    metrics: None,
                },
            );
        }

        let resp1 = provider
            .fetch_transcript(&SessionId::new("tmux-%9"), &TranscriptQuery::tail(20))
            .await
            .unwrap();
        assert_eq!(resp1.source, "transcript");
        assert_eq!(resp1.messages.len(), 2);
        assert_eq!(resp1.messages[0].text, "hello remote ssh");
        assert_eq!(resp1.messages[1].text, "remote reply ok");
        assert_eq!(
            resp1.metrics.as_ref().and_then(|m| m.context_used_tokens),
            Some(2_000)
        );
        let calls_after_tr1 = std::fs::read_to_string(&calls_log).unwrap().lines().count();

        let resp2 = provider
            .fetch_transcript(&SessionId::new("tmux-%9"), &TranscriptQuery::tail(20))
            .await
            .unwrap();
        assert_eq!(resp2.messages.len(), 2);
        let calls_after_tr2 = std::fs::read_to_string(&calls_log).unwrap().lines().count();
        assert_eq!(
            calls_after_tr2, calls_after_tr1,
            "unchanged remote transcript must hit 0-RTT cache"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn remote_pid_restart_recycled_claude_pid_and_spawn_grace_protection() {
        let host = HostId::new("gpu");
        let mut ds = SshDiscoveryState::default();
        let remote_now_s = 1_760_000_000u64;
        let hub_now_ms = 900_000u64;

        // 1. Freshly spawned pane running `bash` while CLI is still initializing:
        //    LEGACY_SPAWN_GRACE_MS (15s on hub_spawned_at_ms) preserves `Starting` session.
        ds.spawned_panes.insert(
            PaneId::new("%20"),
            SshSpawnedPaneMeta {
                remote_spawned_at_ms: remote_now_s * 1_000,
                hub_spawned_at_ms: hub_now_ms - 3_000,
                agent: AgentKind::Claude,
                cwd: "/home/u/.agent_session".into(),
                git_root: None,
                tmux_target: "agent-session:1.0".into(),
                tmux_label: "agent-session-claude-1".into(),
                model: Some("opus".into()),
                effort: Some("high".into()),
                service_tier: None,
                agy_orchestrator: None,
            },
        );
        let p20_shell = pane_row("%20", 8001, "bash", "/home/u/.agent_session");
        let raw_grace = format!(
            "{SEC_META}\nREMOTE_NOW_S={remote_now_s}\nREMOTE_HOME=/home/u\n\
\n{SEC_PANES}\n{p20_shell}\n\
\n{SEC_PS}\n 8001 1 00:03 bash\n\
\n{SEC_TAILS}\n\n{SEC_RESOLVE}\n\n{SEC_TR_STATS}\n"
        );
        let parsed_grace = parse_ssh_compound_v2_output(&raw_grace, hub_now_ms).unwrap();
        let res_grace = reconcile_ssh_discovery_v2(
            &mut ds,
            &host,
            "GPU",
            parsed_grace,
            false,
            &HashSet::new(),
            hub_now_ms,
        );
        assert_eq!(res_grace.sessions.len(), 1);
        assert_eq!(res_grace.sessions[0].state, SessionState::Starting);
        assert_eq!(res_grace.sessions[0].model.as_deref(), Some("opus"));

        // 2. Recycled Claude PID: `<pid>.json` has `startedAt` 10 minutes older than OS pid birth
        //    (> 120s skew) -> MUST be rejected so stale dead Claude transcript is not attached!
        let p21 = pane_row("%21", 9001, "claude", "/home/u/repo");
        let stale_started_ms = (remote_now_s - 600) * 1_000;
        let raw_recycled = format!(
            "{SEC_META}\nREMOTE_NOW_S={remote_now_s}\nREMOTE_HOME=/home/u\n\
\n{SEC_PANES}\n{p21}\n\
\n{SEC_PS}\n 9001 1 00:05 claude --model opus\n\
\n{SEC_TAILS}\n\
\n{SEC_RESOLVE}\n\
CLAUDE_SESS 9001 12 100 {}\n\
{{\"pid\":9001,\"sessionId\":\"stale-cl\",\"cwd\":\"/home/u/repo\",\"startedAt\":{stale_started_ms}}}\n\
\n{SEC_TR_STATS}\n\
77 500 {} /home/u/.claude/projects/-home-u-repo/stale-cl.jsonl\n",
            remote_now_s - 600,
            remote_now_s - 600,
        );
        let parsed_recycled =
            parse_ssh_compound_v2_output(&raw_recycled, hub_now_ms + 2_000).unwrap();
        let res_recycled = reconcile_ssh_discovery_v2(
            &mut ds,
            &host,
            "GPU",
            parsed_recycled,
            false,
            &HashSet::new(),
            hub_now_ms + 2_000,
        );
        let s21 = res_recycled
            .sessions
            .iter()
            .find(|s| s.session_id.as_str() == "gpu:tmux-%21")
            .unwrap();
        assert_eq!(
            s21.transcript_path, None,
            "recycled PID stale Claude session file must be rejected"
        );

        // 3. Valid Claude session attached to %21 (PID 9001), then PID restarts to 9002 in same pane
        //    -> old transcript & metrics MUST be scrubbed!
        let valid_started_ms = (remote_now_s - 5) * 1_000;
        let raw_valid = format!(
            "{SEC_META}\nREMOTE_NOW_S={remote_now_s}\nREMOTE_HOME=/home/u\n\
\n{SEC_PANES}\n{p21}\n\
\n{SEC_PS}\n 9001 1 00:05 claude --model opus\n\
\n{SEC_TAILS}\n\
\n{SEC_RESOLVE}\n\
CLAUDE_SESS 9001 13 100 {remote_now_s}\n\
{{\"pid\":9001,\"sessionId\":\"live-cl\",\"cwd\":\"/home/u/repo\",\"startedAt\":{valid_started_ms}}}\n\
\n{SEC_TR_STATS}\n\
78 500 {remote_now_s} /home/u/.claude/projects/-home-u-repo/live-cl.jsonl\n",
        );
        let parsed_valid = parse_ssh_compound_v2_output(&raw_valid, hub_now_ms + 4_000).unwrap();
        let res_valid = reconcile_ssh_discovery_v2(
            &mut ds,
            &host,
            "GPU",
            parsed_valid,
            false,
            &HashSet::new(),
            hub_now_ms + 4_000,
        );
        assert_eq!(
            res_valid.sessions[0].transcript_path.as_deref(),
            Some("/home/u/.claude/projects/-home-u-repo/live-cl.jsonl")
        );

        let p21_restarted = pane_row("%21", 9002, "claude", "/home/u/repo");
        let raw_restarted = format!(
            "{SEC_META}\nREMOTE_NOW_S={}\nREMOTE_HOME=/home/u\n\
\n{SEC_PANES}\n{p21_restarted}\n\
\n{SEC_PS}\n 9002 1 00:01 claude --model sonnet\n\
\n{SEC_TAILS}\n\n{SEC_RESOLVE}\n\n{SEC_TR_STATS}\n",
            remote_now_s + 10
        );
        let parsed_restarted =
            parse_ssh_compound_v2_output(&raw_restarted, hub_now_ms + 14_000).unwrap();
        let res_restarted = reconcile_ssh_discovery_v2(
            &mut ds,
            &host,
            "GPU",
            parsed_restarted,
            false,
            &HashSet::new(),
            hub_now_ms + 14_000,
        );
        assert_eq!(
            res_restarted.sessions[0].transcript_path, None,
            "PID restart in same pane must scrub stale transcript"
        );
        assert_eq!(res_restarted.sessions[0].model.as_deref(), Some("sonnet"));
    }

    #[test]
    fn compound_v3_wrap_safe_awk_batched_stat_shell_skip_and_inline_hot_delta() {
        // 1. Test `parse_ssh_compound_v3_output` with inline `__SF_HOT_DELTA__` payload.
        let delta_text = concat!(
            r#"{"type":"assistant","timestamp":"2026-11-25T11:00:00Z","message":{"id":"m9","role":"assistant","stop_reason":"end_turn","content":[{"type":"text","text":"inline v3 streaming reply"}]}}"#,
            "\n"
        );
        let delta_b64 = encode_base64(delta_text.as_bytes());
        let p_cl = pane_row("%1", 50000, "zsh", "/home/u/repo");
        let raw_v3 = format!(
            "{SEC_META}\nREMOTE_NOW_S=1760000100\nREMOTE_HOME=/home/u\n\
\n{SEC_PANES}\n{p_cl}\n\
\n{SEC_PS}\n50000 1 01:00 -zsh\n120 50000 00:10 claude --model opus\n\
\n{SEC_TAILS}\n__SF_TAIL_BEGIN__ %1\nWorking...\n__SF_TAIL_END__ %1\n\
\n{SEC_RESOLVE}\n\
\n{SEC_TR_STATS}\n101 {} 1760000100 /home/u/.claude/projects/-home-u-repo/s1.jsonl\n\
\n{SEC_HOT_DELTAS}\n__SF_HOT_DELTA__ 101 {} 1760000100 500 {} /home/u/.claude/projects/-home-u-repo/s1.jsonl\n{delta_b64}\n",
            500 + delta_text.len(),
            500 + delta_text.len(),
            delta_text.len(),
        );
        let parsed = parse_ssh_compound_v3_output(&raw_v3, 1_760_000_100_000).unwrap();
        let hd = parsed
            .hot_deltas
            .get("/home/u/.claude/projects/-home-u-repo/s1.jsonl")
            .expect("inline hot delta parsed");
        assert_eq!(hd.stat.ino, 101);
        assert_eq!(hd.base_offset, 500);
        assert_eq!(hd.bytes, delta_text.as_bytes());

        // 2. Execute the actual generated `compound_discover_script_v3` with synthetic `tmux` and
        //    `ps` shims to verify:
        //    - Wrap-safe fixed-point `awk` catches child PID `120 < parent PID 50000` (and grandchild `42 < 120`)
        //    - Unrelated background processes (PID 90001) are filtered out of `__SF_SEC_PS__`
        //    - Pure-shell pane `%2` (`zsh`) is NOT captured when `include_shell_panes == false`
        //    - Already-resolved AGY PID `3003` (within birth skew tolerance) is skipped from `AGY_PIDS`
        //    - Single batched OS-native `stat` emits stats for files including spaces in path
        //    - Inline hot delta emits exact base64 bytes for `0 < size - offset <= 65536`
        let root = std::env::temp_dir().join(format!("sf-v3-script-{}", id::new_id("T")));
        let rhome = root.join("home");
        let shim_bin = root.join("bin");
        std::fs::create_dir_all(&shim_bin).unwrap();
        let tr_dir = rhome.join(".claude/projects/-home-u-my repo");
        std::fs::create_dir_all(&tr_dir).unwrap();
        let tr_file = tr_dir.join("hot-s1.jsonl");
        let prefix = "line0-existing\n";
        let appended = "line1-hot-delta\n";
        std::fs::write(&tr_file, format!("{prefix}{appended}")).unwrap();

        #[cfg(unix)]
        let tr_ino = {
            use std::os::unix::fs::MetadataExt;
            std::fs::metadata(&tr_file).unwrap().ino()
        };
        #[cfg(not(unix))]
        let tr_ino = 0u64;

        let cap_log = root.join("captures.log");
        let pane1 = pane_row("%1", 50000, "zsh", "/home/u/repo");
        let pane2 = pane_row("%2", 60000, "zsh", "/home/u/shell");
        let pane3 = pane_row("%3", 70000, "node", "/home/u/einsia");
        let fake_tmux = shim_bin.join("fake-tmux");
        std::fs::write(
            &fake_tmux,
            format!(
                r#"#!/bin/sh
if [ "$1" = "list-panes" ]; then
  printf '%s\n%s\n%s\n' '{pane1}' '{pane2}' '{pane3}'
  exit 0
fi
if [ "$1" = "capture-pane" ]; then
  printf '%s\n' "$*" >> "{cap_log}"
  printf 'captured-tail-for-%s\n' "$3"
  exit 0
fi
exit 0
"#,
                cap_log = cap_log.display(),
            ),
        )
        .unwrap();
        let fake_ps = shim_bin.join("ps");
        std::fs::write(
            &fake_ps,
            r#"#!/bin/sh
cat <<'EOF'
   42   120 00:05 claude --model opus
  120 50000 00:10 bash -c claude
50000     1 01:00 -zsh
60000     1 02:00 -zsh
70000     1 01:30 -zsh
70010 70000 01:29 node /Users/xiling/.cache/starfane/dsh-bridge-008568cfb59bac14.mjs --resume dd133784
 3003     1 00:30 /usr/local/bin/agy --model gemini-4-neon-high
 3004     1 00:02 /usr/local/bin/agy --model gemini-4-neon-high
90001     1 10:00 /usr/sbin/unrelated-system-daemon --noise
EOF
"#,
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&fake_tmux, std::fs::Permissions::from_mode(0o755)).unwrap();
            std::fs::set_permissions(&fake_ps, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        let cfg = NodeConfig {
            id: "v3-box".into(),
            kind: NodeKindConfig::Ssh,
            enabled: true,
            ssh_target: "demo@v3-box".into(),
            tmux_bin: fake_tmux.to_string_lossy().into_owned(),
            include_shell_panes: false,
            ..NodeConfig::default()
        };
        let provider = SshMuxNodeProvider::new(&cfg, &root.join("ssh-cm"));
        let now_s = id::now_ms() / 1_000;
        let script = provider.compound_discover_script_v3(
            &[],
            None,
            None,
            &[tr_file.to_string_lossy().into_owned()],
            &[(3003, now_s.saturating_sub(30))],
            &[],
            &[(
                tr_file.to_string_lossy().into_owned(),
                tr_ino,
                prefix.len() as u64,
            )],
        );

        let cur_path = std::env::var("PATH").unwrap_or_default();
        let out = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(&script)
            .env("HOME", &rhome)
            .env("PATH", format!("{}:{cur_path}", shim_bin.display()))
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "v3 script failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        let res = parse_ssh_compound_v3_output(&stdout, id::now_ms()).unwrap();

        // Wrap-safe fixed-point awk included wrapped child 120 and grandchild 42, excluded noise 90001!
        assert!(
            res.live_remote_pids.contains(&42),
            "wrapped grandchild PID 42 (< 120 < 50000) must be included"
        );
        assert!(res.live_remote_pids.contains(&120));
        assert!(res.live_remote_pids.contains(&50000));
        assert!(
            !res.live_remote_pids.contains(&90001),
            "unrelated system daemon 90001 must be filtered out"
        );

        // Agent panes %1 (Claude) and %3 (DSH bridge) WERE captured; pure-shell pane %2 was SKIPPED!
        assert!(res.captured_tails.contains_key(&PaneId::new("%1")));
        assert!(
            res.captured_tails.contains_key(&PaneId::new("%3")),
            "dsh-bridge pane %3 must be included in AGENT_PANES tail capture"
        );
        assert!(
            !res.captured_tails.contains_key(&PaneId::new("%2")),
            "pure-shell pane %2 must be skipped when include_shell_panes == false"
        );

        // Batched stat handled path with spaces!
        let tr_key = tr_file.to_string_lossy().into_owned();
        let tr_st = res
            .tr_stats
            .get(&tr_key)
            .expect("batched stat must include path with spaces");
        assert_eq!(tr_st.size, (prefix.len() + appended.len()) as u64);

        // Inline hot delta returned ONLY the appended suffix bytes!
        let delta = res
            .hot_deltas
            .get(&tr_key)
            .expect("inline hot delta emitted for active cursor");
        assert_eq!(delta.base_offset, prefix.len() as u64);
        assert_eq!(delta.bytes, appended.as_bytes());

        // Staggered active verification + zero Idle expiry cliff in `cached_tail_fingerprints`.
        let mut ds = SshDiscoveryState::default();
        ds.pane_agent_pid.insert(PaneId::new("%1"), 42);
        ds.pane_agent_pid.insert(PaneId::new("%4"), 43);
        ds.tail_cache.insert(
            PaneId::new("%1"),
            SshTailCacheEntry {
                history_size: 100,
                cursor_x: 2,
                cursor_y: 10,
                in_mode: false,
                current_command: "claude".into(),
                agent_pid: Some(42),
                tail: "idle".into(),
            },
        );
        ds.tail_cache.insert(
            PaneId::new("%4"),
            SshTailCacheEntry {
                history_size: 200,
                cursor_x: 5,
                cursor_y: 12,
                in_mode: false,
                current_command: "codex".into(),
                agent_pid: Some(43),
                tail: "working".into(),
            },
        );
        ds.pane_watch.insert(
            PaneId::new("%1"),
            SshPaneWatch {
                last_hash: 1,
                stable_ticks: 10,
                state: SessionState::Idle,
                state_since_ms: 0,
                last_event_ms: 0,
                last_error: None,
            },
        );
        ds.pane_watch.insert(
            PaneId::new("%4"),
            SshPaneWatch {
                last_hash: 2,
                stable_ticks: 0,
                state: SessionState::Working,
                state_since_ms: 0,
                last_event_ms: 0,
                last_error: None,
            },
        );
        // Idle pane %1 stays cached across ALL 8 ticks (no synchronized 3-tick cliff!).
        // Working pane %4 skips cache only when `(4 + tick) % 4 == 0` (ticks 0 and 4).
        for tick in 0..8u64 {
            let fps = ds.cached_tail_fingerprints(tick);
            assert!(
                fps.iter().any(|f| f.starts_with("%1|")),
                "idle pane %1 must stay cached on tick {tick}"
            );
            let p4_cached = fps.iter().any(|f| f.starts_with("%4|"));
            assert_eq!(
                p4_cached,
                (4 + tick) % 4 != 0,
                "working pane %4 staggered verification mismatch on tick {tick}"
            );
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn tmux_control_watcher_parses_output_pause_and_multi_session_digest() {
        assert_eq!(
            parse_tmux_control_line("%output %12 hello\\015\\012"),
            Some(TmuxControlEvent::Output(PaneId::new("%12")))
        );
        assert_eq!(
            parse_tmux_control_line("%extended-output %7 0 : some output"),
            Some(TmuxControlEvent::ExtendedOutput(PaneId::new("%7")))
        );
        assert_eq!(
            parse_tmux_control_line("%pause %9"),
            Some(TmuxControlEvent::Pause(PaneId::new("%9")))
        );
        assert_eq!(
            parse_tmux_control_line("%continue %9"),
            Some(TmuxControlEvent::Continue(PaneId::new("%9")))
        );
        assert_eq!(
            parse_tmux_control_line("%pane-mode-changed %3"),
            Some(TmuxControlEvent::TopologyChanged {
                pane: Some(PaneId::new("%3"))
            })
        );
        assert_eq!(
            parse_tmux_control_line("%sessions-changed"),
            Some(TmuxControlEvent::TopologyChanged { pane: None })
        );
        assert_eq!(
            parse_tmux_control_line("%window-add @4"),
            Some(TmuxControlEvent::TopologyChanged { pane: None })
        );
        assert_eq!(
            parse_tmux_control_line("%begin 1760000000 42 1"),
            Some(TmuxControlEvent::Begin { cmd_num: 42 })
        );
        assert_eq!(
            parse_tmux_control_line("%end 1760000000 42 1"),
            Some(TmuxControlEvent::End { cmd_num: 42 })
        );
        assert_eq!(
            parse_tmux_control_line("%error 1760000000 43 1"),
            Some(TmuxControlEvent::Error { cmd_num: 43 })
        );
        assert_eq!(
            parse_tmux_control_line("%exit client detached"),
            Some(TmuxControlEvent::Exit("client detached".into()))
        );
        assert_eq!(parse_tmux_control_line("regular digest line"), None);

        // Multi-session digest parser + diff logic.
        let d1 = parse_pane_digest_line("%1|500|4|20|0|0|claude").unwrap();
        let d2 = parse_pane_digest_line("%2|120|0|10|0|0|codex").unwrap();
        let mut prev = HashMap::new();
        prev.insert(d1.pane_id.clone(), d1.clone());
        prev.insert(d2.pane_id.clone(), d2.clone());

        // Cursor/history change on %2 -> targeted DirtyPanes([%2]), topology_changed == false.
        let mut d2_moved = d2.clone();
        d2_moved.history_size = 505;
        let diff1 = diff_pane_digests(&prev, &[d1.clone(), d2_moved]);
        assert!(!diff1.topology_changed);
        assert_eq!(diff1.dirty_panes, vec![PaneId::new("%2")]);

        // Foreground command change on %1 -> topology_changed == true (triggers FullSync).
        let mut d1_cmd = d1.clone();
        d1_cmd.current_command = "zsh".into();
        let diff2 = diff_pane_digests(&prev, &[d1_cmd, d2.clone()]);
        assert!(diff2.topology_changed);

        // New pane %3 added -> topology_changed == true.
        let d3 = parse_pane_digest_line("%3|0|0|0|0|0|agy").unwrap();
        let diff3 = diff_pane_digests(&prev, &[d1, d2, d3]);
        assert!(diff3.topology_changed);
    }

    #[test]
    fn fast_ssh_dispatch_timings_short_single_line_vs_multiline() {
        // Short single-line prompt uses fast 30ms settle + 50ms post-check!
        assert_eq!(fast_ssh_dispatch_timings(250, "run cargo test"), (30, 50));
        assert_eq!(fast_ssh_dispatch_timings(20, "hi"), (20, 50));
        assert_eq!(fast_ssh_dispatch_timings(0, "hi"), (0, 50));

        // Multi-line or >160-char prompt retains adaptive paste-burst settling + 120ms post-check.
        let (ml_settle, ml_post) = fast_ssh_dispatch_timings(250, "line 1\nline 2");
        assert!(ml_settle >= 400, "expected >=400ms settle, got {ml_settle}");
        assert_eq!(ml_post, 120);

        let long_line = "a".repeat(220);
        let (long_settle, long_post) = fast_ssh_dispatch_timings(250, &long_line);
        assert!(long_settle >= 250);
        assert_eq!(long_post, 120);
    }

    #[tokio::test]
    async fn peer_provider_push_watcher_streams_sse_events_and_filters_federated_loops() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 2048];
            let _ = sock.read(&mut buf).await;
            let local_out = DaemonEvent::Output {
                seq: 11,
                session_id: SessionId::new("tmux-%5"),
                start_seq: Some(2),
                total_messages: Some(3),
                appended_messages: vec![
                    serde_json::json!({"role": "assistant", "text": "fast push"}),
                ],
                live_tail: None,
                metrics: None,
                dirty: false,
            };
            let foreign_sess = DaemonEvent::Session {
                seq: 12,
                session: SessionRecord {
                    session_id: SessionId::new("other-host:tmux-%9"),
                    agent: AgentKind::Claude,
                    custom_agent: None,
                    pane: Some(PaneId::new("other-host:%9")),
                    pane_resolution: PaneResolution::Env,
                    cwd: None,
                    git_root: None,
                    model: None,
                    effort: None,
                    state: SessionState::Idle,
                    state_since_ms: 0,
                    last_event_id: None,
                    last_event_ms: 0,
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
                    host_id: Some(HostId::new("other-host")),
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
            };
            let frames = format!(
                "{}{}",
                local_out.to_sse_frame().unwrap(),
                foreign_sess.to_sse_frame().unwrap()
            );
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\n\r\n{frames}"
            );
            let _ = sock.write_all(resp.as_bytes()).await;
            tokio::time::sleep(Duration::from_millis(200)).await;
        });

        let cfg = NodeConfig {
            id: "peer-push".into(),
            kind: NodeKindConfig::Peer,
            enabled: true,
            push_watch: true,
            endpoints: vec![format!("http://{addr}")],
            ..NodeConfig::default()
        };
        let provider = PeerDaemonNodeProvider::new(&cfg);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let handle = provider
            .spawn_push_watcher(tx)
            .expect("peer push_watch=true must spawn watcher");

        // 1. First signal: initial FullSync on SSE connect.
        let sig1 = tokio::time::timeout(Duration::from_secs(3), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(sig1, HostPushSignal::FullSync), "{sig1:?}");

        // 2. Second signal: local DaemonEvent::Output pushed directly!
        let sig2 = tokio::time::timeout(Duration::from_secs(3), rx.recv())
            .await
            .unwrap()
            .unwrap();
        match sig2 {
            HostPushSignal::PeerEvent(DaemonEvent::Output {
                session_id,
                total_messages,
                ..
            }) => {
                assert_eq!(session_id.as_str(), "tmux-%5");
                assert_eq!(total_messages, Some(3));
            }
            other => panic!("expected PeerEvent(Output), got {other:?}"),
        }

        // 3. Foreign-host session event must NOT be forwarded (loop prevention!).
        let no_foreign = tokio::time::timeout(Duration::from_millis(120), rx.recv()).await;
        assert!(
            no_foreign.is_err(),
            "federated foreign-host session must be filtered out, got {no_foreign:?}"
        );

        drop(rx);
        let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
        server.await.unwrap();
    }

    #[test]
    fn ssh_build_transcript_output_delta_handles_watermark_mutations_shrink_and_caps() {
        let dir = std::env::temp_dir().join(format!("starfane-ssh-wm-{}", id::new_id("T")));
        std::fs::create_dir_all(&dir).unwrap();
        let tr_cache = Arc::new(TranscriptIndexCache::default());
        let provider = SshMuxNodeProvider::with_shared_caches(
            &NodeConfig {
                id: "ssh-wm".into(),
                kind: NodeKindConfig::Ssh,
                enabled: true,
                ssh_target: "dev@example".into(),
                ..NodeConfig::default()
            },
            &dir,
            Arc::new(RemoteTranscriptMirror::new(dir.clone())),
            tr_cache,
        );
        let mut ds = SshDiscoveryState::default();
        let qsid = SessionId::new("ssh-wm:tmux-%1");

        // 1. AGY trailing pending_tools -> final PLANNER_RESPONSE (N -> N) + late hydration
        let agy_dir = dir.join("agy");
        std::fs::create_dir_all(&agy_dir).unwrap();
        let agy_compact = agy_dir.join("transcript.jsonl");
        let agy_full = agy_dir.join("transcript_full.jsonl");
        let u1 = r#"{"step_index":0,"type":"USER_INPUT","created_at":"2026-11-26T00:00:00Z","content":"test"}"#;
        let p_tools = r#"{"step_index":1,"type":"PLANNER_RESPONSE","created_at":"2026-11-26T00:00:01Z","tool_calls":[{"name":"run_command","args":{"CommandLine":"ls"}}]}"#;
        std::fs::write(&agy_compact, format!("{u1}\n{p_tools}\n")).unwrap();

        // Baseline seed with allow_emit = false -> None
        assert!(provider
            .build_transcript_output_delta(
                &mut ds,
                &qsid,
                AgentKind::Agy,
                &agy_compact,
                false,
                None,
                None,
                1_000,
            )
            .is_none());

        let p_final_trunc = r#"{"step_index":2,"type":"PLANNER_RESPONSE","created_at":"2026-11-26T00:00:02Z","content":"Truncated... <truncated 50 chars>","truncated_fields":["content"]}"#;
        std::fs::write(&agy_compact, format!("{u1}\n{p_tools}\n{p_final_trunc}\n")).unwrap();
        let ev1 = provider
            .build_transcript_output_delta(
                &mut ds,
                &qsid,
                AgentKind::Agy,
                &agy_compact,
                true,
                None,
                None,
                2_000,
            )
            .expect("expected SSH Output on pending_tools -> final");
        match ev1 {
            DaemonEvent::Output {
                start_seq,
                total_messages,
                appended_messages,
                dirty,
                ..
            } => {
                assert_eq!(start_seq, Some(1));
                assert_eq!(total_messages, Some(2));
                assert!(!dirty);
                assert_eq!(
                    appended_messages[0]["text"],
                    "Truncated... <truncated 50 chars>"
                );
            }
            other => panic!("unexpected {other:?}"),
        }

        // Late transcript_full.jsonl hydration emits overlap tail(1).
        let p_final_full = r#"{"step_index":2,"type":"PLANNER_RESPONSE","created_at":"2026-11-26T00:00:02Z","content":"Hydrated final output"}"#;
        std::fs::write(&agy_full, format!("{p_final_full}\n")).unwrap();
        let ev2 = provider
            .build_transcript_output_delta(
                &mut ds,
                &qsid,
                AgentKind::Agy,
                &agy_compact,
                true,
                None,
                None,
                3_000,
            )
            .expect("expected SSH Output on late hydration");
        match ev2 {
            DaemonEvent::Output {
                start_seq,
                total_messages,
                appended_messages,
                dirty,
                ..
            } => {
                assert_eq!(start_seq, Some(1));
                assert_eq!(total_messages, Some(2));
                assert!(!dirty);
                assert_eq!(appended_messages[0]["text"], "Hydrated final output");
            }
            other => panic!("unexpected {other:?}"),
        }

        // 2. Growth where previous last turn had pending_tools overlaps by 1 (start_seq = old_total - 1).
        let agy_growth = dir.join("agy-growth.jsonl");
        let p_tools2 = r#"{"step_index":3,"type":"PLANNER_RESPONSE","created_at":"2026-11-26T00:00:03Z","tool_calls":[{"name":"read_file","args":{"Path":"x"}}]}"#;
        std::fs::write(&agy_growth, format!("{u1}\n{p_tools2}\n")).unwrap();
        let qsid_g = SessionId::new("ssh-wm:tmux-%3");
        assert!(provider
            .build_transcript_output_delta(
                &mut ds,
                &qsid_g,
                AgentKind::Agy,
                &agy_growth,
                false,
                None,
                None,
                3_500,
            )
            .is_none());
        let u2 = r#"{"step_index":4,"type":"USER_INPUT","created_at":"2026-11-26T00:00:04Z","content":"next"}"#;
        let p_final2 = r#"{"step_index":5,"type":"PLANNER_RESPONSE","created_at":"2026-11-26T00:00:05Z","content":"done"}"#;
        std::fs::write(&agy_growth, format!("{u1}\n{p_tools2}\n{u2}\n{p_final2}\n")).unwrap();
        let ev_g = provider
            .build_transcript_output_delta(
                &mut ds,
                &qsid_g,
                AgentKind::Agy,
                &agy_growth,
                true,
                None,
                None,
                3_600,
            )
            .expect("expected SSH growth overlap");
        match ev_g {
            DaemonEvent::Output {
                start_seq,
                total_messages,
                appended_messages,
                dirty,
                ..
            } => {
                assert_eq!(start_seq, Some(1));
                assert_eq!(total_messages, Some(3));
                assert!(!dirty);
                assert_eq!(appended_messages.len(), 2);
            }
            other => panic!("unexpected {other:?}"),
        }

        // 3. Claude same-msg_id append (2 -> 2), >32 KiB dirty, and shrink (3 -> 1) -> dirty=true.
        let c_path = dir.join("claude.jsonl");
        let cu = r#"{"type":"user","timestamp":"2026-11-26T00:00:00Z","message":{"content":"go"}}"#;
        let ca1 = r#"{"type":"assistant","timestamp":"2026-11-26T00:00:01Z","message":{"id":"cm1","stop_reason":null,"content":[{"type":"text","text":"step 1"}]}}"#;
        std::fs::write(&c_path, format!("{cu}\n{ca1}\n")).unwrap();
        let qsid_c = SessionId::new("ssh-wm:tmux-%2");
        assert!(provider
            .build_transcript_output_delta(
                &mut ds,
                &qsid_c,
                AgentKind::Claude,
                &c_path,
                false,
                None,
                None,
                4_000,
            )
            .is_none());

        let ca2 = r#"{"type":"assistant","timestamp":"2026-11-26T00:00:02Z","message":{"id":"cm1","stop_reason":"end_turn","content":[{"type":"text","text":"step 2"}]}}"#;
        std::fs::write(&c_path, format!("{cu}\n{ca1}\n{ca2}\n")).unwrap();
        let ev_c = provider
            .build_transcript_output_delta(
                &mut ds,
                &qsid_c,
                AgentKind::Claude,
                &c_path,
                true,
                None,
                None,
                5_000,
            )
            .expect("expected SSH Output on same-msg_id append");
        match ev_c {
            DaemonEvent::Output {
                start_seq,
                total_messages,
                appended_messages,
                dirty,
                ..
            } => {
                assert_eq!(start_seq, Some(1));
                assert_eq!(total_messages, Some(2));
                assert!(!dirty);
                assert_eq!(appended_messages[0]["text"], "step 1\n\nstep 2");
            }
            other => panic!("unexpected {other:?}"),
        }

        // Oversized > 32 KiB growth -> dirty = true
        let big = "b".repeat(40 * 1024);
        let ca_big = serde_json::json!({
            "type": "assistant",
            "timestamp": "2026-11-26T00:00:03Z",
            "message": {
                "id": "cm2",
                "stop_reason": "end_turn",
                "content": [{"type": "text", "text": big}]
            }
        })
        .to_string();
        std::fs::write(&c_path, format!("{cu}\n{ca1}\n{ca2}\n{ca_big}\n")).unwrap();
        let ev_big = provider
            .build_transcript_output_delta(
                &mut ds,
                &qsid_c,
                AgentKind::Claude,
                &c_path,
                true,
                None,
                None,
                6_000,
            )
            .expect("expected dirty delta on >32KiB turn");
        match ev_big {
            DaemonEvent::Output {
                total_messages,
                appended_messages,
                dirty,
                ..
            } => {
                assert_eq!(total_messages, Some(3));
                assert!(appended_messages.is_empty());
                assert!(dirty);
            }
            other => panic!("unexpected {other:?}"),
        }

        // Shrink 3 -> 1 -> dirty = true
        std::fs::write(&c_path, format!("{cu}\n")).unwrap();
        let ev_shrink = provider
            .build_transcript_output_delta(
                &mut ds,
                &qsid_c,
                AgentKind::Claude,
                &c_path,
                true,
                None,
                None,
                7_000,
            )
            .expect("expected dirty delta on shrink");
        match ev_shrink {
            DaemonEvent::Output {
                start_seq,
                total_messages,
                appended_messages,
                dirty,
                ..
            } => {
                assert_eq!(start_seq, None);
                assert_eq!(total_messages, Some(1));
                assert!(appended_messages.is_empty());
                assert!(dirty);
            }
            other => panic!("unexpected {other:?}"),
        }

        // > SSH_INLINE_OUTPUT_MAX_TURNS (32) growth -> dirty = true
        let mut many_lines = format!("{cu}\n");
        for idx in 0..35 {
            many_lines.push_str(&format!(
                "{{\"type\":\"assistant\",\"timestamp\":\"2026-11-26T00:01:{:02}Z\",\"message\":{{\"id\":\"many_{idx}\",\"stop_reason\":\"end_turn\",\"content\":[{{\"type\":\"text\",\"text\":\"turn {idx}\"}}]}}}} \n",
                idx % 60
            ));
        }
        std::fs::write(&c_path, many_lines).unwrap();
        let ev_many = provider
            .build_transcript_output_delta(
                &mut ds,
                &qsid_c,
                AgentKind::Claude,
                &c_path,
                true,
                None,
                None,
                8_000,
            )
            .expect("expected dirty delta on >32 turn jump");
        match ev_many {
            DaemonEvent::Output {
                start_seq,
                total_messages,
                appended_messages,
                dirty,
                ..
            } => {
                assert_eq!(start_seq, Some(1));
                assert_eq!(total_messages, Some(36));
                assert!(appended_messages.is_empty());
                assert!(dirty);
            }
            other => panic!("unexpected {other:?}"),
        }

        // Verify dirty panes script stats hot.path even when hot.ino == 0 (first-time dirty mirror).
        let script = provider.build_dirty_panes_script(&[DirtyPaneTarget {
            pane: PaneId::new("%1"),
            agent: AgentKind::Claude,
            hot: Some(HotCursorSpec {
                path: "/home/dev/.claude/projects/p/s.jsonl".into(),
                ino: 0,
                offset: 0,
            }),
        }]);
        assert!(script.contains("sf_hot_delta '/home/dev/.claude/projects/p/s.jsonl' 0 0"));
        assert!(script.contains("printf '__SF_DIRTY_STAT__ %s %s %s %s\\n'"));
        assert!(script.contains(
            "if [ \"$_hino\" -ne 0 ] && [ \"$_cino\" -ne \"$_hino\" ]; then return 0; fi"
        ));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ssh_spawn_preflight_create_dir_script_and_errors() {
        let dir = std::env::temp_dir().join(format!("starfane-ssh-mkdir-{}", id::new_id("T")));
        std::fs::create_dir_all(&dir).unwrap();
        let tr_cache = Arc::new(TranscriptIndexCache::default());
        let provider = SshMuxNodeProvider::with_shared_caches(
            &NodeConfig {
                id: "ssh-mk".into(),
                kind: NodeKindConfig::Ssh,
                enabled: true,
                ssh_target: "dev@example".into(),
                ..NodeConfig::default()
            },
            &dir,
            Arc::new(RemoteTranscriptMirror::new(dir.clone())),
            tr_cache,
        );

        let strict_script =
            provider.build_spawn_preflight_script(AgentKind::Codex, "/work/missing", "w", false);
        assert!(strict_script.contains("ERR:BAD_CWD:%s"));
        assert!(!strict_script.contains("ERR:NOT_A_DIR:%s"));

        let create_script =
            provider.build_spawn_preflight_script(AgentKind::Codex, "/work/missing", "w", true);
        assert!(create_script.contains("ERR:NOT_A_DIR:%s"));
        assert!(create_script.contains("ERR:MKDIR_FAIL:%s"));
        assert!(create_script.contains("mkdir -p \"$TARGET\""));

        let hid = HostId::new("ssh-mk");
        let e_not_dir =
            parse_spawn_preflight_output(&hid, "ERR:NOT_A_DIR:/tmp/file\n").unwrap_err();
        assert_eq!(e_not_dir.code, ErrorCode::BadRequest);
        assert!(e_not_dir
            .message
            .contains("working directory path is not a directory on ssh-mk: /tmp/file"));

        let e_mkdir =
            parse_spawn_preflight_output(&hid, "ERR:MKDIR_FAIL:/root/nope\n").unwrap_err();
        assert_eq!(e_mkdir.code, ErrorCode::BadRequest);
        assert!(e_mkdir
            .message
            .contains("failed to create working directory on ssh-mk: /root/nope"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ssh_clear_pane_cache_keeps_suspended_pane_in_live_pane_ids_without_tombstone() {
        let hid = HostId::new("ssh-h");
        let p43 = PaneId::new("%43");
        let p44 = PaneId::new("%44");
        let mut ds = SshDiscoveryState::default();
        ds.pane_agent.insert(p43.clone(), AgentKind::Agy);
        ds.pane_agent_pid.insert(p43.clone(), 42);
        ds.recently_closed_panes.insert(p43.clone(), 900);

        // Suspends clear per-pane discovery state WITHOUT leaving a close tombstone.
        ds.clear_pane_cache(&p43);
        ds.clear_pane_cache(&p44);
        assert!(!ds.recently_closed_panes.contains_key(&p43));

        // Even when include_shell_panes = false and ALL windows in `agent-session` run the `bash`
        // suspend waiter (`sessions` is empty), both panes stay in `live_pane_ids`.
        let parsed = ParsedSshDiscoveryV2 {
            remote_now_ms: 2_000,
            remote_home: "/Users/dev".into(),
            panes: [(&p43, "agy-2", 1u32), (&p44, "agy-3", 0u32)]
                .into_iter()
                .map(|(pid, wname, widx)| PaneInfo {
                    pane_id: pid.clone(),
                    session_name: "agent-session".into(),
                    window_id: format!("@{widx}"),
                    window_index: widx,
                    pane_index: 0,
                    pane_pid: 100 + widx,
                    current_command: "bash".into(),
                    current_path: "/Users/dev".into(),
                    pane_active: true,
                    window_active: true,
                    session_attached: 0,
                    in_mode: false,
                    dead: false,
                    synchronized: false,
                    alternate_on: false,
                    cursor_x: 0,
                    cursor_y: 0,
                    window_name: wname.into(),
                    session_group: String::new(),
                    history_size: 0,
                    pane_height: 24,
                })
                .collect(),
            ..Default::default()
        };
        let res = reconcile_ssh_discovery_v2(
            &mut ds,
            &hid,
            "ssh-h",
            parsed,
            false,
            &HashSet::new(),
            2_000,
        );
        assert!(res.sessions.is_empty());
        assert!(res.live_pane_ids.contains(&qualify_host_pane(&hid, &p43)));
        assert!(res.live_pane_ids.contains(&qualify_host_pane(&hid, &p44)));
    }

    #[test]
    fn parse_ssh_watch_probe_reuses_is_user_watching_and_fails_closed() {
        let mk_pane_line = |pane_id: &str, pane_active: u8, win_active: u8, attached: u32| {
            format!(
                "{pane_id}\twork\t@1\t0\t0\t1234\tclaude\t/repo\t{pane_active}\t{win_active}\t{attached}\t0\t0\t0\t0\t0\t0\tmain\t\t10\t24"
            )
        };
        let mk_out =
            |now_s: u64, pane_body: &str, pane_rc: i32, clients_body: &str, cli_rc: i32| {
                format!(
                    "__SF_WATCH_NOW_BEGIN__\n{now_s}\n__SF_WATCH_NOW_END__\n\
                 __SF_WATCH_PANE_BEGIN__\n{pane_body}\n__SF_WATCH_PANE_END__\n\
                 __SF_WATCH_PANE_RC__{pane_rc}\n\
                 __SF_WATCH_CLIENTS_BEGIN__\n{clients_body}\n__SF_WATCH_CLIENTS_END__\n\
                 __SF_WATCH_CLIENTS_RC__{cli_rc}\n"
                )
            };
        let target = PaneId::new("%1");

        // Detached session -> definitely NOT watched.
        let detached = mk_out(1000, &mk_pane_line("%1", 1, 1, 0), 0, "", 0);
        assert!(!parse_ssh_watch_probe(&detached, &target, 15));

        // Attached & visible with recent client activity (5s ago < 15s) -> watching!
        let active_client = "/dev/pts/1\twork\t995\tattached\t\t@1";
        let watching = mk_out(1000, &mk_pane_line("%1", 1, 1, 1), 0, active_client, 0);
        assert!(parse_ssh_watch_probe(&watching, &target, 15));

        // Attached & visible with stale client activity (60s ago >= 15s) -> NOT watching.
        let stale_client = "/dev/pts/1\twork\t940\tattached\t\t@1";
        let stale = mk_out(1000, &mk_pane_line("%1", 1, 1, 1), 0, stale_client, 0);
        assert!(!parse_ssh_watch_probe(&stale, &target, 15));

        // Regression: Starfane's own `tmux -C` control-mode watcher over `ssh -T` has an EMPTY
        // `#{client_tty}`, producing a leading `\t` in `list-clients`. Neither leading-TAB
        // preservation nor `control-mode` flags may falsely report `user_watching = true`!
        let control_mode_client =
            "\twork\t999\tattached,focused,control-mode,ignore-size,pause-after=2,UTF-8\t\t@1";
        let detached_other = format!(
            "%37\tstarfane-sessions\t@33\t2\t0\t13661\tagy\t/repo\t1\t0\t0\t0\t0\t0\t0\t2\t37\tcarbon\t\t213\t40\n{}",
            mk_pane_line("%1", 1, 1, 1)
        );
        let probe_with_cm = mk_out(1000, &detached_other, 0, control_mode_client, 0);
        assert!(
            !parse_ssh_watch_probe(&probe_with_cm, &PaneId::new("%37"), 15),
            "detached session pane must NOT fail-closed due to leading-TAB control-mode client"
        );
        assert!(
            !parse_ssh_watch_probe(&probe_with_cm, &target, 15),
            "session attached ONLY by a tmux -C control-mode client must NOT count as user_watching"
        );

        // Real interactive human client alongside a control-mode client MUST still be detected!
        let mixed_clients = format!("{control_mode_client}\n{active_client}");
        let probe_mixed = mk_out(1000, &detached_other, 0, &mixed_clients, 0);
        assert!(parse_ssh_watch_probe(&probe_mixed, &target, 15));
        assert!(!parse_ssh_watch_probe(
            &probe_mixed,
            &PaneId::new("%37"),
            15
        ));

        // Attached & visible with empty clients output -> conservative fail-closed (true).
        let empty_clients = mk_out(1000, &mk_pane_line("%1", 1, 1, 1), 0, "", 0);
        assert!(parse_ssh_watch_probe(&empty_clients, &target, 15));

        // Nonzero rc / missing pane / malformed output -> fail-closed (true).
        let pane_err = mk_out(1000, &mk_pane_line("%1", 1, 1, 0), 1, "", 0);
        assert!(parse_ssh_watch_probe(&pane_err, &target, 15));
        let cli_err = mk_out(1000, &mk_pane_line("%1", 1, 1, 0), 0, "", 1);
        assert!(parse_ssh_watch_probe(&cli_err, &target, 15));
        let wrong_pane = mk_out(1000, &mk_pane_line("%2", 1, 1, 0), 0, "", 0);
        assert!(parse_ssh_watch_probe(&wrong_pane, &target, 15));
        assert!(parse_ssh_watch_probe("garbage", &target, 15));
    }

    #[test]
    fn ssh_compound_v3_zellij_discovery_parses_clients_tails_heuristics_and_no_tmux_host() {
        let host = HostId::new("sg-vps");
        let tabs_json = r#"[{"tab_id":0,"position":0,"name":"Main","active":true,"is_sync_panes_active":false},{"tab_id":1,"position":1,"name":"Review","active":false,"is_sync_panes_active":false}]"#;
        let panes_json = r#"[{"id":2,"is_plugin":true,"title":"tab-bar","tab_id":0,"tab_position":0,"tab_name":"Main"},{"id":3,"is_plugin":false,"is_focused":true,"title":"cl","exited":false,"pane_content_rows":40,"cursor_coordinates_in_pane":[1,10],"pane_command":"claude --model opus","pane_cwd":"/srv/app","tab_id":0,"tab_position":0,"tab_name":"Main"},{"id":4,"is_plugin":false,"is_focused":false,"title":"cx","exited":false,"pane_content_rows":40,"cursor_coordinates_in_pane":[0,5],"pane_command":"codex -m gpt-6.2-sol","pane_cwd":"/srv/other","tab_id":1,"tab_position":1,"tab_name":"Review"},{"id":5,"is_plugin":false,"is_focused":false,"title":"sh","exited":false,"pane_content_rows":40,"pane_command":"/bin/zsh","pane_cwd":"/srv/app","tab_id":1,"tab_position":1,"tab_name":"Review"}]"#;
        let clients_raw = "CLIENT_ID ZELLIJ_PANE_ID RUNNING_COMMAND\n1 terminal_3 claude\n";
        let clients_b64 = encode_base64(clients_raw.as_bytes());
        let tail_perm_b64 = encode_base64(
            b"Do you trust the files in this folder?\n1. Yes, proceed\n2. No, exit\n",
        );
        let tail_work_b64 = encode_base64(b"Working on refactoring...\n__SF_SEC_TR_STATS__\n");

        // Zero tmux panes (Zellij-only host)!
        let raw = format!(
            "{SEC_META}\nREMOTE_NOW_S=1760000200\nREMOTE_HOME=/home/dev\n\
\n{SEC_PANES}\n\
\n{SEC_PS}\n\
\n{SEC_TAILS}\n\
\n{SEC_RESOLVE}\n\
\n{SEC_TR_STATS}\n\
\n{SEC_HOT_DELTAS}\n\
\n{SEC_ZELLIJ}\n\
ZJ_SESS:work\n\
ZJ_TABS:work\t{tabs_json}\n\
ZJ_PANES:work\t{panes_json}\n\
ZJ_CLIENTS:work\t{clients_b64}\n\
ZJ_TAIL:zj:work/3\t{tail_perm_b64}\n\
ZJ_TAIL:zj:work/4\t{tail_work_b64}\n"
        );

        let parsed = parse_ssh_compound_v3_output(&raw, 1_760_000_200_000).unwrap();
        assert!(parsed.panes.is_empty(), "host has zero tmux panes");
        assert_eq!(parsed.zellij_sessions.len(), 1);
        assert_eq!(parsed.zellij_panes.len(), 3, "plugin pane must be excluded");
        assert_eq!(parsed.zellij_clients.len(), 1);
        assert_eq!(parsed.zellij_clients[0].window_id, "tab_0");
        assert_eq!(parsed.zellij_panes[0].session_attached, 1);
        assert!(is_user_watching(
            &parsed.zellij_panes[0],
            &parsed.zellij_clients,
            1_760_000_200,
            30
        ));
        assert!(!is_user_watching(
            &parsed.zellij_panes[1],
            &parsed.zellij_clients,
            1_760_000_200,
            30
        ));
        assert!(parsed
            .captured_tails
            .contains_key(&PaneId::new("zj:work/3")));
        assert!(parsed
            .captured_tails
            .get(&PaneId::new("zj:work/4"))
            .unwrap()
            .contains("__SF_SEC_TR_STATS__"));

        let mut ds = SshDiscoveryState::default();
        let rec = reconcile_ssh_discovery_v2(
            &mut ds,
            &host,
            "SG VPS",
            parsed,
            false,
            &HashSet::new(),
            500_000,
        );
        // Shell pane zj:work/5 excluded when include_shell_panes == false.
        assert_eq!(rec.sessions.len(), 2);
        let cl = rec
            .sessions
            .iter()
            .find(|s| s.session_id.as_str() == "sg-vps:zj:work/3")
            .unwrap();
        assert_eq!(cl.pane.as_ref().unwrap().as_str(), "sg-vps:zj:work/3");
        assert_eq!(cl.agent, AgentKind::Claude);
        assert_eq!(cl.model.as_deref(), Some("opus"));
        assert_eq!(cl.mux_kind.as_deref(), Some("zellij"));
        assert_eq!(cl.tmux_target.as_deref(), Some("zj:work/3"));
        assert_eq!(cl.state, SessionState::NeedsPermission);
        assert!(rec.live_pane_ids.contains(&PaneId::new("sg-vps:zj:work/3")));
        assert!(rec
            .events
            .iter()
            .any(|e| e.session_id.as_str() == "sg-vps:zj:work/3"
                && e.kind == EventKind::NeedsPermission));

        // Second tick where zj:work/4 tail advances triggers Working state.
        let tail_work_2 = encode_base64(b"Still working step 2\n");
        let raw2 = format!(
            "{SEC_META}\nREMOTE_NOW_S=1760000203\nREMOTE_HOME=/home/dev\n\
\n{SEC_PANES}\n\
\n{SEC_PS}\n\
\n{SEC_TAILS}\n\
\n{SEC_RESOLVE}\n\
\n{SEC_TR_STATS}\n\
\n{SEC_HOT_DELTAS}\n\
\n{SEC_ZELLIJ}\n\
ZJ_SESS:work\n\
ZJ_TABS:work\t{tabs_json}\n\
ZJ_PANES:work\t{panes_json}\n\
ZJ_CLIENTS:work\t{clients_b64}\n\
ZJ_TAIL:zj:work/4\t{tail_work_2}\n"
        );
        let parsed2 = parse_ssh_compound_v3_output(&raw2, 1_760_000_203_000).unwrap();
        let rec2 = reconcile_ssh_discovery_v2(
            &mut ds,
            &host,
            "SG VPS",
            parsed2,
            false,
            &HashSet::new(),
            503_000,
        );
        let cx2 = rec2
            .sessions
            .iter()
            .find(|s| s.session_id.as_str() == "sg-vps:zj:work/4")
            .unwrap();
        assert_eq!(cx2.state, SessionState::Working);
        assert_eq!(cx2.mux_kind.as_deref(), Some("zellij"));

        // Graceful no-zellij / absent __SF_SEC_ZELLIJ__ section parses cleanly.
        let no_zj_raw = format!(
            "{SEC_META}\nREMOTE_NOW_S=1760000205\nREMOTE_HOME=/home/dev\n\
\n{SEC_PANES}\n\n{SEC_PS}\n\n{SEC_TAILS}\n\n{SEC_RESOLVE}\n\n{SEC_TR_STATS}\n"
        );
        let no_zj = parse_ssh_compound_v3_output(&no_zj_raw, 1_760_000_205_000).unwrap();
        assert!(no_zj.zellij_sessions.is_empty());
        assert!(no_zj.zellij_panes.is_empty());
    }

    #[test]
    fn compound_v3_script_executes_zellij_section_and_strips_exited_and_shells() {
        let root = std::env::temp_dir().join(format!("sf-v3-zj-script-{}", id::new_id("T")));
        let shim_bin = root.join("bin");
        std::fs::create_dir_all(&shim_bin).unwrap();
        let dump_log = root.join("zj_dumps.log");

        let fake_tmux = shim_bin.join("missing-tmux");
        let fake_zj = shim_bin.join("fake-zellij");
        std::fs::write(
            &fake_zj,
            format!(
                r#"#!/bin/sh
if [ "$1" = "list-sessions" ]; then
  printf 'work [Created 1m ago]\ndead-sess [Created 2h ago] (EXITED - attach to resurrect)\n'
  exit 0
fi
if [ "$1" = "-s" ] && [ "$2" = "work" ] && [ "$3" = "action" ]; then
  case "$4" in
    list-tabs)
      printf '[{{"tab_id":0,"position":0,"name":"Main","active":true,"is_sync_panes_active":false}}]\n'
      ;;
    list-panes)
      printf '[{{"id":2,"is_plugin":true,"tab_id":0}},{{"id":3,"is_plugin":false,"exited":false,"pane_command":"claude --model sonnet","pane_cwd":"/srv/app","tab_id":0}},{{"id":4,"is_plugin":false,"exited":false,"pane_command":"/bin/zsh","pane_cwd":"/srv/app","tab_id":0}}]\n'
      ;;
    list-clients)
      printf 'CLIENT_ID ZELLIJ_PANE_ID RUNNING_COMMAND\n1 terminal_3 claude\n'
      ;;
    dump-screen)
      printf '%s\n' "$6" >> "{dump_log}"
      printf 'Claude Code ready\n\n\n'
      ;;
  esac
  exit 0
fi
exit 1
"#,
                dump_log = dump_log.display(),
            ),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&fake_zj, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        let cfg = NodeConfig {
            id: "zj-host".into(),
            kind: NodeKindConfig::Ssh,
            enabled: true,
            ssh_target: "dev@zj-host".into(),
            tmux_bin: fake_tmux.to_string_lossy().into_owned(),
            zellij_enabled: true,
            zellij_bin: fake_zj.to_string_lossy().into_owned(),
            include_shell_panes: false,
            ..NodeConfig::default()
        };
        let provider = SshMuxNodeProvider::new(&cfg, &root.join("ssh-cm"));
        let script = provider.compound_discover_script_v3(&[], None, None, &[], &[], &[], &[]);
        let out = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(&script)
            .env("HOME", &root)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "v3 script failed when tmux missing & zellij active: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        let parsed = parse_ssh_compound_v3_output(&stdout, id::now_ms()).unwrap();
        assert_eq!(parsed.zellij_sessions.len(), 1);
        assert_eq!(parsed.zellij_sessions[0].session_name, "work");
        assert_eq!(parsed.zellij_panes.len(), 2);
        assert_eq!(parsed.zellij_clients.len(), 1);
        assert_eq!(
            parsed
                .captured_tails
                .get(&PaneId::new("zj:work/3"))
                .map(String::as_str),
            Some("Claude Code ready")
        );
        let dumped = std::fs::read_to_string(&dump_log).unwrap_or_default();
        assert_eq!(dumped.lines().collect::<Vec<_>>(), vec!["terminal_3"]);

        // When zellij_enabled == false, script skips Zellij completely without invoking fake-zellij.
        let _ = std::fs::remove_file(&dump_log);
        let disabled_cfg = NodeConfig {
            zellij_enabled: false,
            ..cfg
        };
        let disabled_provider = SshMuxNodeProvider::new(&disabled_cfg, &root.join("ssh-cm"));
        let disabled_script =
            disabled_provider.compound_discover_script_v3(&[], None, None, &[], &[], &[], &[]);
        let out_dis = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(&disabled_script)
            .env("HOME", &root)
            .output()
            .unwrap();
        assert!(out_dis.status.success());
        let parsed_dis =
            parse_ssh_compound_v3_output(&String::from_utf8_lossy(&out_dis.stdout), id::now_ms())
                .unwrap();
        assert!(parsed_dis.zellij_sessions.is_empty());
        assert!(!dump_log.exists());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn ssh_provider_routes_zellij_actions_via_mock_transport_and_validates_tmux_ids() {
        #[derive(Debug, Default)]
        struct MockZjTransport {
            calls: Mutex<Vec<(String, Vec<String>)>>,
            suspended: AtomicBool,
            fail_transport: AtomicBool,
        }

        impl ExecTransport for MockZjTransport {
            fn run(
                &self,
                bin: &Path,
                args: &[String],
                _stdin: Option<&[u8]>,
            ) -> Result<starfane_tmux::ExecOutput, TmuxError> {
                self.calls
                    .lock()
                    .unwrap()
                    .push((bin.to_string_lossy().into_owned(), args.to_vec()));
                if self.fail_transport.load(Ordering::Acquire) {
                    return Err(TmuxError::Command {
                        args: args.join(" "),
                        code: Some(255),
                        stderr: "ssh mux connection reset".into(),
                    });
                }
                let stdout = if args.first().map(String::as_str) == Some("list-sessions") {
                    "work [Created 1m ago]\n".to_string()
                } else {
                    match args.get(3).map(String::as_str).unwrap_or("") {
                        "list-tabs" => {
                            r#"[{"tab_id":0,"position":0,"name":"Main","active":true,"is_sync_panes_active":false}]"#
                                .to_string()
                        }
                        "new-pane" => {
                            self.suspended.store(true, Ordering::Release);
                            String::new()
                        }
                        "list-panes" => {
                            if self.suspended.load(Ordering::Acquire) {
                                r#"[{"id":9,"is_plugin":false,"is_focused":false,"title":"cl","exited":false,"pane_command":null,"pane_cwd":"/srv/app","tab_id":0,"tab_position":0,"tab_name":"Main"}]"#.to_string()
                            } else {
                                r#"[{"id":3,"is_plugin":false,"is_focused":true,"title":"cl","exited":false,"pane_command":"claude","pane_cwd":"/srv/app","tab_id":0,"tab_position":0,"tab_name":"Main"}]"#.to_string()
                            }
                        }
                        "list-clients" => {
                            "CLIENT_ID ZELLIJ_PANE_ID RUNNING_COMMAND\n1 terminal_3 claude\n"
                                .to_string()
                        }
                        "dump-screen" => "line-a\nline-b\n".to_string(),
                        _ => String::new(),
                    }
                };
                Ok(starfane_tmux::ExecOutput {
                    stdout,
                    stderr: String::new(),
                    success: true,
                    code: Some(0),
                })
            }

            fn run_shell(&self, _script: &str) -> Result<starfane_tmux::ExecOutput, TmuxError> {
                unreachable!()
            }

            fn run_shell_bytes(
                &self,
                _script: &str,
                _stdin: Option<&[u8]>,
                _timeout: Duration,
            ) -> Result<starfane_tmux::ExecBytesOutput, TmuxError> {
                unreachable!()
            }

            fn is_local(&self) -> bool {
                false
            }
        }

        let dir = std::env::temp_dir().join(format!("starfane-ssh-zj-act-{}", id::new_id("T")));
        std::fs::create_dir_all(&dir).unwrap();
        let mock = Arc::new(MockZjTransport::default());
        let cfg = NodeConfig {
            id: "sg-vps".into(),
            kind: NodeKindConfig::Ssh,
            enabled: true,
            ssh_target: "dev@sg-vps".into(),
            zellij_enabled: true,
            zellij_bin: "/opt/homebrew/bin/zellij".into(),
            ..NodeConfig::default()
        };
        let provider = SshMuxNodeProvider::with_shared_caches(
            &cfg,
            &dir,
            Arc::new(RemoteTranscriptMirror::new(dir.clone())),
            Arc::new(TranscriptIndexCache::default()),
        )
        .with_zellij_transport(mock.clone());

        let zj_pane = PaneId::new("zj:work/3");
        let sid = SessionId::new("zj:work/3");

        // Rejects invalid pane ids that are neither %N nor zj:<sess>/<num>.
        assert_eq!(
            provider
                .capture_pane(&PaneId::new("bad-pane"), &CaptureRequest::tail(10))
                .await
                .unwrap_err()
                .code,
            ErrorCode::BadRequest
        );
        assert_eq!(
            provider
                .send_key(&sid, &PaneId::new("bad-pane"), "Enter")
                .await
                .unwrap_err()
                .code,
            ErrorCode::BadRequest
        );

        // 1. capture_pane returns host-qualified PanePreview.
        let prev = provider
            .capture_pane(&zj_pane, &CaptureRequest::tail(10))
            .await
            .unwrap();
        assert_eq!(prev.pane_id.as_str(), "sg-vps:zj:work/3");
        assert_eq!(prev.text, "line-a\nline-b");

        // 2. dispatch_interactive verifies pane, pastes, settles, sends Enter -> Delivered.
        let rep = provider
            .dispatch_interactive(Some(&sid), &zj_pane, "hello zellij", 0)
            .await
            .unwrap();
        assert_eq!(rep.status, DeliveryStatus::Delivered);
        assert_eq!(rep.pane.as_ref().unwrap().as_str(), "sg-vps:zj:work/3");

        // 3. send_key & send_keys_and_text route to ZellijMux.
        provider.send_key(&sid, &zj_pane, "Escape").await.unwrap();
        provider
            .send_keys_and_text(&sid, &zj_pane, &["Down".into()], Some("hi"), true)
            .await
            .unwrap();

        // 4. focus_pane builds SSH attach command with configured zellij_bin.
        let focus = provider.focus_pane(&sid, &zj_pane).await.unwrap();
        assert_eq!(focus["focused"], true);
        assert_eq!(focus["session_name"], "work");
        assert_eq!(focus["tmux_target"], "zj:work/3");
        let expected_attach = format!(
            "ssh -t {} {}",
            shell_single_quote("dev@sg-vps"),
            shell_single_quote("'/opt/homebrew/bin/zellij' attach 'work'")
        );
        assert_eq!(
            focus["attach_command"].as_str(),
            Some(expected_attach.as_str())
        );

        // 5. is_pane_user_watching checks Zellij panes + clients.
        assert!(provider.is_pane_user_watching(&zj_pane, 30).await);

        // 6. suspend_pane & wake_suspended_pane route through ZellijMux and unwrap waiter_script.
        let waiter = starfane_adapters::build_tmux_suspend_waiter_script(
            AgentKind::Claude,
            "cl-123",
            &["claude".into(), "--resume".into(), "cl-123".into()],
        );
        let suspended = provider
            .suspend_pane(&sid, &zj_pane, Some("/srv/app"), &waiter, false)
            .await
            .unwrap();
        assert_eq!(suspended, PaneId::new("zj:work/9"));
        let woke = provider
            .wake_suspended_pane(&sid, &suspended)
            .await
            .unwrap();
        assert_eq!(woke, PaneId::new("zj:work/9"));

        // 7. close_pane calls kill_pane and records close tombstone.
        let closed = provider.close_pane(&sid, &zj_pane).await.unwrap();
        assert_eq!(closed["closed"], true);
        assert!(provider
            .discovery
            .lock()
            .unwrap()
            .recently_closed_panes
            .contains_key(&zj_pane));

        {
            let calls = mock.calls.lock().unwrap();
            assert!(calls.iter().any(|(bin, args)| {
                bin == "/opt/homebrew/bin/zellij"
                    && args
                        == &[
                            "-s",
                            "work",
                            "action",
                            "dump-screen",
                            "--pane-id",
                            "terminal_3",
                        ]
            }));
            assert!(calls.iter().any(|(_, args)| {
                args == &[
                    "-s",
                    "work",
                    "action",
                    "paste",
                    "-p",
                    "terminal_3",
                    "--",
                    "hello zellij",
                ]
            }));
            assert!(calls.iter().any(|(_, args)| {
                args == &[
                    "-s",
                    "work",
                    "action",
                    "send-keys",
                    "-p",
                    "terminal_3",
                    "Esc",
                ]
            }));
            assert!(calls.iter().any(|(_, args)| {
                args == &[
                    "-s",
                    "work",
                    "action",
                    "close-pane",
                    "--pane-id",
                    "terminal_3",
                ]
            }));
            assert!(calls.iter().any(|(_, args)| {
                args.starts_with(&[
                    "-s".into(),
                    "work".into(),
                    "action".into(),
                    "new-pane".into(),
                    "--in-place".into(),
                    "--close-replaced-pane".into(),
                    "--pane-id".into(),
                    "terminal_3".into(),
                ]) && args.contains(&"--start-suspended".into())
                    && args
                        .windows(2)
                        .any(|w| w[0] == "-lc" && w[1].starts_with("exec 'claude'"))
            }));
        }

        // 8. Transport error (exit 255) records circuit failure and is_pane_user_watching fails closed.
        mock.fail_transport.store(true, Ordering::Release);
        let err = provider
            .capture_pane(&zj_pane, &CaptureRequest::tail(10))
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::Unavailable);
        assert_eq!(provider.circuit_status(), HostStatus::Degraded);
        assert!(provider.is_pane_user_watching(&zj_pane, 30).await);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn ssh_provider_backup_capture_and_restore_override_bins_and_tolerate_zellij_only() {
        #[derive(Debug, Default)]
        struct MockBackupTmuxTransport {
            fail_tmux: AtomicBool,
            fail_transport: AtomicBool,
            calls: Mutex<Vec<Vec<String>>>,
        }

        impl ExecTransport for MockBackupTmuxTransport {
            fn run(
                &self,
                _bin: &Path,
                args: &[String],
                _stdin: Option<&[u8]>,
            ) -> Result<starfane_tmux::ExecOutput, TmuxError> {
                self.calls.lock().unwrap().push(args.to_vec());
                if self.fail_transport.load(Ordering::Acquire) {
                    return Err(TmuxError::Command {
                        args: args.join(" "),
                        code: Some(255),
                        stderr: "ssh mux broken pipe".into(),
                    });
                }
                if self.fail_tmux.load(Ordering::Acquire) {
                    return Err(TmuxError::Command {
                        args: args.join(" "),
                        code: Some(127),
                        stderr: "tmux: command not found".into(),
                    });
                }
                let sub = args.first().map(String::as_str).unwrap_or("");
                let stdout = match sub {
                    "list-windows" => "work\t0\tmain\tlayout-0\t1\n".to_string(),
                    "list-panes" => {
                        "%7\twork\t@0\t0\t0\t4321\tagy\t/srv/remote\t1\t1\t0\t0\t0\t0\t0\t0\t0\tmain\t\t10\t24\n"
                            .to_string()
                    }
                    "list-clients" | "list-sessions" => String::new(),
                    "new-session" => "%21\n".to_string(),
                    _ => String::new(),
                };
                Ok(starfane_tmux::ExecOutput {
                    stdout,
                    stderr: String::new(),
                    success: true,
                    code: Some(0),
                })
            }

            fn run_shell(&self, _script: &str) -> Result<starfane_tmux::ExecOutput, TmuxError> {
                unreachable!()
            }

            fn run_shell_bytes(
                &self,
                _script: &str,
                _stdin: Option<&[u8]>,
                _timeout: Duration,
            ) -> Result<starfane_tmux::ExecBytesOutput, TmuxError> {
                unreachable!()
            }

            fn is_local(&self) -> bool {
                false
            }
        }

        #[derive(Debug, Default)]
        struct MockBackupZjTransport;
        impl ExecTransport for MockBackupZjTransport {
            fn run(
                &self,
                _bin: &Path,
                args: &[String],
                _stdin: Option<&[u8]>,
            ) -> Result<starfane_tmux::ExecOutput, TmuxError> {
                let stdout = match args.first().map(String::as_str).unwrap_or("") {
                    "list-sessions" => "zj-dev [Created 1m ago]\n".to_string(),
                    "--session" if args.get(3).map(String::as_str) == Some("dump-layout") => {
                        "layout {\n  tab name=\"t\" {\n    pane\n  }\n}\n".to_string()
                    }
                    "-s" if args.get(3).map(String::as_str) == Some("list-panes") => {
                        r#"[{"id":4,"is_plugin":false,"is_focused":true,"title":"cx","exited":false,"pane_command":"codex","pane_cwd":"/srv/zj","tab_id":0,"tab_position":0,"tab_name":"t"}]"#.to_string()
                    }
                    _ => String::new(),
                };
                Ok(starfane_tmux::ExecOutput {
                    stdout,
                    stderr: String::new(),
                    success: true,
                    code: Some(0),
                })
            }

            fn run_shell(&self, _script: &str) -> Result<starfane_tmux::ExecOutput, TmuxError> {
                unreachable!()
            }

            fn run_shell_bytes(
                &self,
                _script: &str,
                _stdin: Option<&[u8]>,
                _timeout: Duration,
            ) -> Result<starfane_tmux::ExecBytesOutput, TmuxError> {
                unreachable!()
            }

            fn is_local(&self) -> bool {
                false
            }
        }

        let dir = std::env::temp_dir().join(format!("starfane-ssh-bk-{}", id::new_id("T")));
        std::fs::create_dir_all(&dir).unwrap();
        let tm_mock = Arc::new(MockBackupTmuxTransport::default());
        let zj_mock = Arc::new(MockBackupZjTransport);
        let cfg = NodeConfig {
            id: "mac-xiling".into(),
            kind: NodeKindConfig::Ssh,
            enabled: true,
            ssh_target: "xiling@mac".into(),
            claude_bin: "/opt/remote/claude".into(),
            codex_bin: "/opt/remote/codex".into(),
            agy_bin: "/opt/remote/agy".into(),
            auto_restore_on_reboot: true,
            ..NodeConfig::default()
        };
        let provider = SshMuxNodeProvider::with_shared_caches(
            &cfg,
            &dir,
            Arc::new(RemoteTranscriptMirror::new(dir.clone())),
            Arc::new(TranscriptIndexCache::default()),
        )
        .with_tmux_transport(tm_mock.clone())
        .with_zellij_transport(zj_mock);

        assert!(provider.auto_restore_on_reboot());

        let mut hints = HashMap::new();
        hints.insert(
            PaneId::new("mac-xiling:%7"),
            PaneAgentHint {
                agent: AgentKind::Agy,
                resume_id: Some("agy-uuid-77".into()),
                model: Some("gemini-3-pro".into()),
                effort: Some("high".into()),
                suspended: true,
            },
        );
        hints.insert(
            PaneId::new("other-host:%7"),
            PaneAgentHint {
                agent: AgentKind::Claude,
                resume_id: Some("wrong-host".into()),
                ..Default::default()
            },
        );
        hints.insert(
            PaneId::new("mac-xiling:zj:zj-dev/4"),
            PaneAgentHint {
                agent: AgentKind::Codex,
                resume_id: Some("cx-uuid-44".into()),
                model: Some("gpt-5".into()),
                effort: Some("medium".into()),
                suspended: false,
            },
        );

        let snap = provider
            .capture_backup_snapshot(&hints, &[], 55_000)
            .await
            .unwrap();
        assert_eq!(snap.sessions.len(), 1);
        assert_eq!(
            snap.sessions[0].windows[0].panes[0].agent,
            Some(AgentKind::Agy)
        );
        assert_eq!(
            snap.sessions[0].windows[0].panes[0].resume_id.as_deref(),
            Some("agy-uuid-77")
        );
        assert!(snap.sessions[0].windows[0].panes[0].suspended);
        assert_eq!(snap.zellij_sessions.len(), 1);
        assert_eq!(
            snap.zellij_sessions[0].panes[0].resume_id.as_deref(),
            Some("cx-uuid-44")
        );

        // Restore with dry_run=true checks remote_opts overrides (`agy_bin = "/opt/remote/agy"`).
        let opts = RestoreOptions {
            dry_run: true,
            agy_bin: "local-agy".into(),
            ..Default::default()
        };
        let rep = provider
            .restore_backup_snapshot(&snap, &opts)
            .await
            .unwrap();
        assert_eq!(rep.resumed_agents.len(), 1);
        assert!(rep.resumed_agents[0].command.contains("'/opt/remote/agy'"));
        assert!(rep.resumed_agents[0].restored_suspended);

        // Tolerates missing tmux binary when zellij_enabled=true (Zellij-only SSH host).
        tm_mock.fail_tmux.store(true, Ordering::Release);
        let zj_only_snap = provider
            .capture_backup_snapshot(&hints, &[], 56_000)
            .await
            .unwrap();
        assert!(zj_only_snap.sessions.is_empty());
        assert_eq!(zj_only_snap.zellij_sessions.len(), 1);

        // Transport failure (exit 255) records circuit failure.
        tm_mock.fail_transport.store(true, Ordering::Release);
        let err = provider
            .capture_backup_snapshot(&hints, &[], 57_000)
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::Unavailable);
        assert_eq!(provider.circuit_status(), HostStatus::Degraded);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn remote_session_file_read_sh_and_py_enforce_slicing_denylist_fifo_and_binary() {
        let base = std::env::temp_dir().join(format!(
            "starfane-remote-read-{}-{}",
            std::process::id(),
            id::now_ms()
        ));
        let ws = base.join("ws");
        let outside = base.join("outside");
        std::fs::create_dir_all(ws.join("src")).unwrap();
        std::fs::create_dir_all(ws.join(".ssh")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(ws.join(".ssh/id_ed25519"), "SECRET\n").unwrap();
        std::fs::write(outside.join("leak.txt"), "OUTSIDE\n").unwrap();
        std::fs::write(ws.join("bin.dat"), b"abc\x00def").unwrap();
        let fifo = ws.join("pipe.fifo");
        let fifo_ok = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .is_ok_and(|s| s.success());
        let mut big = String::new();
        for i in 1..=5000 {
            big.push_str(&format!("line-{i:05}-padding-past-128kb-boundary-check\n"));
        }
        std::fs::write(ws.join("src/big.txt"), &big).unwrap();

        let ws_s = ws.to_str().unwrap();
        let sh_wrap = format!(
            "sh -s -- {} '' {} 4500 4502 131072 <<'__SF_SH__'\n{}\n__SF_SH__\n",
            shell_single_quote(ws_s),
            shell_single_quote("src/big.txt"),
            REMOTE_SESSION_FILE_READ_SH
        );
        let sh_out = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(&sh_wrap)
            .output()
            .unwrap();
        assert!(sh_out.status.success());
        let parsed = parse_remote_session_file_read_output(
            &sh_out.stdout,
            &String::from_utf8_lossy(&sh_out.stderr),
            SessionId::new("h1:s1"),
            "h1".into(),
            "src/big.txt",
        )
        .unwrap();
        assert_eq!(parsed.line_start, 4500);
        assert_eq!(parsed.line_end, 4502);
        assert_eq!(parsed.total_lines, Some(5000));
        assert!(parsed.content.contains("line-04500-"));
        assert!(parsed.content.contains("line-04502-"));

        // Denylist & traversal blocked in POSIX sh fallback.
        for bad in [".ssh/id_ed25519", "../outside/leak.txt", "bin.dat"] {
            let cmd = format!(
                "sh -s -- {} '' {} 1 10 131072 <<'__SF_SH__'\n{}\n__SF_SH__\n",
                shell_single_quote(ws_s),
                shell_single_quote(bad),
                REMOTE_SESSION_FILE_READ_SH
            );
            let out = std::process::Command::new("/bin/sh")
                .arg("-c")
                .arg(&cmd)
                .output()
                .unwrap();
            let err = parse_remote_session_file_read_output(
                &out.stdout,
                &String::from_utf8_lossy(&out.stderr),
                SessionId::new("h1:s1"),
                "h1".into(),
                bad,
            )
            .unwrap_err();
            if bad == "bin.dat" {
                assert_eq!(err.code, ErrorCode::BadRequest);
            } else {
                assert_eq!(err.code, ErrorCode::GateRejected);
            }
        }
        if fifo_ok {
            let fifo_cmd = format!(
                "sh -s -- {} '' {} 1 10 131072 <<'__SF_SH__'\n{}\n__SF_SH__\n",
                shell_single_quote(ws_s),
                shell_single_quote("pipe.fifo"),
                REMOTE_SESSION_FILE_READ_SH
            );
            let out = std::process::Command::new("/bin/sh")
                .arg("-c")
                .arg(&fifo_cmd)
                .output()
                .unwrap();
            let err = parse_remote_session_file_read_output(
                &out.stdout,
                &String::from_utf8_lossy(&out.stderr),
                SessionId::new("h1:s1"),
                "h1".into(),
                "pipe.fifo",
            )
            .unwrap_err();
            assert_eq!(err.code, ErrorCode::BadRequest);
        }

        // Also test Python branch when python3 exists.
        if std::process::Command::new("python3")
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success())
        {
            let script = build_remote_session_file_read_script(
                &[ws_s.to_string()],
                "src/big.txt#L4500-L4501",
                None,
                None,
                131_072,
            )
            .unwrap();
            let py_out = std::process::Command::new("/bin/sh")
                .arg("-c")
                .arg(&script)
                .output()
                .unwrap();
            let py_parsed = parse_remote_session_file_read_output(
                &py_out.stdout,
                &String::from_utf8_lossy(&py_out.stderr),
                SessionId::new("h1:s1"),
                "h1".into(),
                "src/big.txt#L4500-L4501",
            )
            .unwrap();
            assert_eq!(py_parsed.line_start, 4500);
            assert_eq!(py_parsed.line_end, 4501);
            assert_eq!(py_parsed.total_lines, Some(5000));
            assert!(py_parsed.content.contains("line-04500-"));
        }

        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn peer_proxy_uses_get_with_peer_hop_header_and_reconciles_handoffs() {
        use starfane_proto::{
            AccessMode, AuthorRef, HandoffIntent, HandoffPacket, HandoffStatus, HandoffTarget,
            InboxItem, InboxKind,
        };
        use tokio::io::AsyncWriteExt;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let mut deliver_calls = 0usize;
            for _ in 0..6 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 8192];
                let n = sock.read(&mut buf).await.unwrap();
                let req_str = String::from_utf8_lossy(&buf[..n]).to_string();
                let first_line = req_str.lines().next().unwrap_or("");
                let lower = req_str.to_ascii_lowercase();

                if first_line.starts_with("GET /api/state ") {
                    let body = serde_json::json!({
                        "ok": true,
                        "data": {
                            "sessions": [],
                            "hosts": [],
                            "handoff_statuses": {
                                "H-1": { "status": "acked", "updated_ms": 999 }
                            }
                        }
                    })
                    .to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    sock.write_all(resp.as_bytes()).await.unwrap();
                } else if first_line.starts_with("GET /api/sessions/s1/files?") {
                    assert!(lower.contains("x-starfane-peer-hop: 1"));
                    let body = serde_json::json!({
                        "ok": true,
                        "data": {
                            "session_id": "s1",
                            "host_id": "local",
                            "is_remote": false,
                            "root": "/srv/repo",
                            "query": "",
                            "grep": "fn main",
                            "total_indexed": 1,
                            "truncated": false,
                            "source": "grep",
                            "items": [],
                            "matches": [{"path": "src/main.rs", "line": 1, "text": "fn main() {}"}]
                        }
                    })
                    .to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    sock.write_all(resp.as_bytes()).await.unwrap();
                } else if first_line.starts_with("GET /api/sessions/s1/file-read?") {
                    assert!(lower.contains("x-starfane-peer-hop: 1"));
                    let body = serde_json::json!({
                        "ok": true,
                        "data": {
                            "session_id": "s1",
                            "host_id": "local",
                            "path": "src/main.rs",
                            "canonical_path": "/srv/repo/src/main.rs",
                            "line_start": 1,
                            "line_end": 1,
                            "total_lines": 1,
                            "total_bytes": 12,
                            "truncated": false,
                            "content": "fn main() {}\n"
                        }
                    })
                    .to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    sock.write_all(resp.as_bytes()).await.unwrap();
                } else if first_line.starts_with("GET /api/sessions/s1/git-diff?") {
                    assert!(lower.contains("x-starfane-peer-hop: 1"));
                    assert!(first_line.contains("stat_only=true"));
                    let body = serde_json::json!({
                        "ok": true,
                        "data": {
                            "session_id": "s1",
                            "host_id": "local",
                            "is_git_repo": true,
                            "repo_root": "/srv/repo",
                            "branch": "main",
                            "summary": {"files_changed": 1, "insertions": 2, "deletions": 0},
                            "files": [],
                            "truncated": false
                        }
                    })
                    .to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    sock.write_all(resp.as_bytes()).await.unwrap();
                } else if first_line.starts_with("POST /api/peer/handoffs/deliver ")
                    && deliver_calls == 0
                {
                    deliver_calls += 1;
                    assert!(lower.contains("x-starfane-peer-hop: 1"));
                    assert!(req_str.contains("\"target_session_id\":\"s1\""));
                    let body = serde_json::json!({
                        "ok": true,
                        "data": {
                            "handoff_id": "H-1",
                            "delivery": {
                                "status": "delivered",
                                "level": "l2_inject",
                                "pane": "%9",
                                "attempts": 1
                            }
                        }
                    })
                    .to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    sock.write_all(resp.as_bytes()).await.unwrap();
                } else {
                    let resp = "HTTP/1.1 404 Not Found\r\nContent-Length: 9\r\nConnection: close\r\n\r\nnot found";
                    sock.write_all(resp.as_bytes()).await.unwrap();
                }
            }
        });

        let cfg = NodeConfig {
            id: "peer-y".into(),
            display_name: Some("Peer Y".into()),
            kind: NodeKindConfig::Peer,
            enabled: true,
            endpoints: vec![format!("http://{addr}")],
            token: "tok-123".into(),
            ..Default::default()
        };
        let provider = PeerDaemonNodeProvider::new(&cfg);

        let snap = provider.run_sync_inner("Peer Y", true).await.unwrap();
        assert_eq!(
            snap.handoff_statuses
                .get(&HandoffId::new("H-1"))
                .map(|e| e.status),
            Some(HandoffStatus::Acked)
        );

        let remote_sess = SessionRecord {
            session_id: SessionId::new("peer-y:s1"),
            agent: AgentKind::Codex,
            custom_agent: None,
            pane: Some(PaneId::new("peer-y:%9")),
            pane_resolution: PaneResolution::Env,
            cwd: Some("/srv/repo".into()),
            git_root: Some("/srv/repo".into()),
            model: None,
            effort: None,
            state: SessionState::Idle,
            state_since_ms: 1,
            last_event_id: None,
            last_event_ms: 1,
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
            host_id: Some(HostId::new("peer-y")),
            host_display_name: Some("Peer Y".into()),
            mux_kind: None,
            resume_id: None,
            suspended_at_ms: None,
            recovery: None,
            service_tier: None,
            agy_orchestrator: None,
            rollover_from: None,
            rollover_to: None,
        };

        let files_res = provider
            .session_files(&remote_sess, None, Some("fn main"), false, None, 20)
            .await
            .unwrap();
        assert_eq!(files_res.session_id.as_str(), "peer-y:s1");
        assert_eq!(files_res.host_id, "peer-y");
        assert!(files_res.is_remote);
        assert_eq!(files_res.matches.len(), 1);

        let read_res = provider
            .read_session_file(&remote_sess, "src/main.rs", Some(1), Some(1), 131_072)
            .await
            .unwrap();
        assert_eq!(read_res.session_id.as_str(), "peer-y:s1");
        assert_eq!(read_res.host_id, "peer-y");

        let diff_res = provider
            .session_git_diff(&remote_sess, None, 3, true, false)
            .await
            .unwrap();
        assert_eq!(diff_res.session_id, "peer-y:s1");
        assert_eq!(diff_res.host_id, "peer-y");

        let hreq = PeerHandoffDeliverRequest {
            target_session_id: SessionId::new("peer-y:s1"),
            packet: HandoffPacket {
                v: 1,
                id: HandoffId::new("H-1"),
                pipeline_id: None,
                from: AuthorRef {
                    session_id: SessionId::new("local-s"),
                    agent: AgentKind::Claude,
                    model: None,
                },
                to: HandoffTarget {
                    session_id: Some(SessionId::new("peer-y:s1")),
                    ..Default::default()
                },
                intent: HandoffIntent::Review,
                mode: AccessMode::ReadOnly,
                repo: None,
                summary: "check".into(),
                body_md: "body".into(),
                self_test: None,
                todo: Vec::new(),
                refs: Vec::new(),
                diff: None,
                status: HandoffStatus::Pending,
                created_ms: 1,
                updated_ms: None,
            },
            inbox_item: InboxItem {
                id: "H-1".into(),
                kind: InboxKind::Handoff,
                from: None,
                created_ms: 1,
                title: "check".into(),
                body_md: "body".into(),
                stage: None,
                artifact: None,
                handoff_id: Some(HandoffId::new("H-1")),
                review_id: None,
            },
            wake_line: None,
        };
        let hresp = provider.deliver_handoff(&hreq).await.unwrap();
        assert_eq!(hresp.handoff_id, HandoffId::new("H-1"));
        assert_eq!(hresp.delivery.pane.unwrap().as_str(), "peer-y:%9");

        // 404 fallback preservation on older peer.
        let err404 = provider.deliver_handoff(&hreq).await.unwrap_err();
        assert_eq!(err404.code, ErrorCode::NotFound);

        server.await.unwrap();
    }

    #[test]
    fn parses_ssh_model_catalog_output_including_dsh_sections() {
        let out = "\
===SF_CX_CFG===
model = \"gpt-6.3-astra\"
===SF_CX_CACHE===
{\"models\":[]}
===SF_AGY_CFG===
{\"model\":\"Gemini 4 Neon (High)\"}
===SF_AGY_MODELS===
gemini-4-neon-high\tGemini 4 Neon (High)
===SF_DSH_PROFILE===
- id: agent-default-model
  config:
    model: deepseek-flash
    reasoningEffort: high
===SF_DSH_CRED===
records:
  deepseek-account-platform/default:
    payload:
      token: tok-demo
===SF_DSH_MODELS===
{\"data\":[{\"id\":\"deepseek-flash\",\"name\":\"DeepSeek-V4.1-Flash\"}]}
===SF_CX_END===
";
        let parts = parse_ssh_model_catalog_output(out);
        assert!(parts.cx_cfg.as_deref().unwrap().contains("gpt-6.3-astra"));
        assert!(parts
            .agy_models
            .as_deref()
            .unwrap()
            .contains("gemini-4-neon-high"));
        assert!(parts
            .dsh_profile
            .as_deref()
            .unwrap()
            .contains("deepseek-flash"));
        assert!(parts.dsh_cred.as_deref().unwrap().contains("tok-demo"));
        assert!(parts
            .dsh_models
            .as_deref()
            .unwrap()
            .contains("DeepSeek-V4.1-Flash"));
    }

    #[test]
    fn rewrites_dsh_spawn_and_waiter_for_zero_install_node_bridge() {
        let argv = vec![
            "starfane".into(),
            "dsh-session".into(),
            "--bin".into(),
            "/Applications/DeepSeek Harness.app/Contents/Resources/runtime/cli/bin/dsh".into(),
            "--cwd".into(),
            "/Users/xiling/Work/Einsia".into(),
            "--model".into(),
            "deepseek-flash".into(),
        ];
        let rewritten = rewrite_dsh_argv_for_node_bridge(
            argv,
            "/opt/homebrew/bin/node",
            "/Users/xiling/.cache/starfane/dsh-bridge-v1.mjs",
        );
        assert_eq!(rewritten[0], "/opt/homebrew/bin/node");
        assert_eq!(
            rewritten[1],
            "/Users/xiling/.cache/starfane/dsh-bridge-v1.mjs"
        );
        assert_eq!(rewritten[2], "--bin");
        assert_eq!(rewritten[6], "--model");

        let waiter = "printf 'hi'; while IFS= read -r k; do exec '/Users/wujie/.local/bin/starfane' 'dsh-session' '--bin' 'dsh' '--resume' 'abc'; done";
        let rw_waiter = rewrite_dsh_waiter_for_node_bridge(
            waiter,
            "/opt/homebrew/bin/node",
            "/Users/xiling/.cache/starfane/dsh-bridge-v1.mjs",
        );
        assert!(rw_waiter.contains("exec '/opt/homebrew/bin/node' '/Users/xiling/.cache/starfane/dsh-bridge-v1.mjs' '--bin' 'dsh' '--resume' 'abc'"));
    }

    #[test]
    fn resolves_remote_dsh_banner_session_id_and_workspace_slug_path() {
        let banner = "\
[deepseek-harness] session=dd133784-5d76-4625-941c-246210102f46 model=deepseek-flash (ready)
❯ ";
        let sid = extract_dsh_banner_session_id(banner).expect("banner session id");
        assert_eq!(sid, "dd133784-5d76-4625-941c-246210102f46");
        let path = remote_dsh_transcript_path("/Users/xiling", "/Users/xiling/Work/Einsia", &sid)
            .expect("dsh transcript path");
        assert_eq!(
            path,
            "/Users/xiling/.dsh/sessions/--Users-xiling-Work-Einsia--/dd133784-5d76-4625-941c-246210102f46/session.v4.jsonl.zstd"
        );
        assert!(
            RemoteTranscriptMirror::validate_remote_transcript_path("/Users/xiling", &path).is_ok()
        );
        assert_eq!(
            extract_dsh_session_id_from_path(&path).as_deref(),
            Some("dd133784-5d76-4625-941c-246210102f46")
        );
        assert!(
            extract_dsh_banner_session_id("[deepseek-harness] session=../etc/passwd").is_none()
        );
    }

    #[test]
    fn ssh_model_catalog_parses_custom_codex_catalog_and_concatenated_dsh_profiles() {
        let out = "\
===SF_CX_CFG===
model = \"gpt-6.3-astra\"
model_catalog_json = \"cc-switch-model-catalog.json\"
===SF_CX_CACHE===
{\"models\":[{\"slug\":\"gpt-6.3-astra\",\"supported_reasoning_levels\":[{\"effort\":\"none\"}]}]}
===SF_CX_CATALOG===
{\"models\":[{\"slug\":\"gpt-6.3-astra\",\"display_name\":\"GPT-6.3-Astra\",\"supported_reasoning_levels\":[{\"effort\":\"low\"},{\"effort\":\"high\"}]}]}
===SF_AGY_CFG===
{\"model\":\"Gemini Helium (High)\"}
===SF_AGY_MODELS===
gemini-helium-high\tGemini Helium (High)
===SF_DSH_PROFILE===
plugins:
  - id: agent-default-model
    config:
      provider: sbtunnel
      model: deepseek-v4.1-flash-1214
---
plugins:
  - id: llm-pi-ai
    config:
      providers:
        sbtunnel:
          models:
            - id: kimi-k3.1-pro
===SF_DSH_CRED===
===SF_DSH_MODELS===
===SF_CX_END===
";
        let parts = parse_ssh_model_catalog_output(out);
        assert!(parts
            .cx_cache
            .as_deref()
            .unwrap()
            .contains("supported_reasoning_levels"));
        assert!(parts
            .cx_catalog
            .as_deref()
            .unwrap()
            .contains("GPT-6.3-Astra"));
        assert!(parts
            .agy_models
            .as_deref()
            .unwrap()
            .contains("gemini-helium-high"));
        let dsh_prof = parts.dsh_profile.as_deref().unwrap();
        assert!(dsh_prof.contains("deepseek-v4.1-flash-1214"));
        assert!(dsh_prof.contains("\n---\n"));
        assert!(dsh_prof.contains("kimi-k3.1-pro"));

        let bridge_rel = dsh_bridge_rel_path();
        assert!(bridge_rel.starts_with(".cache/starfane/dsh-bridge-"));
        assert!(bridge_rel.ends_with(".mjs"));
        assert_ne!(bridge_rel, ".cache/starfane/dsh-bridge-v2.mjs");
    }

    #[test]
    fn remote_tmux_agent_env_sync_extracts_zshrc_proxies_and_forces_unified_agy_file_tokens() {
        let dir = std::env::temp_dir().join(format!("sf-env-sync-{}", id::new_id("T")));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(".zshrc"),
            "# comment export https_proxy=http://bad:9999\n\
             export https_proxy=http://127.0.0.1:7890 http_proxy=\"${http_proxy:-http://127.0.0.1:7890}\"\n\
             export TDL_PROXY=\"socks5://127.0.0.1:7890\"\n",
        )
        .unwrap();
        let fake_tmux_log = dir.join("tmux.log");
        let fake_tmux = dir.join("fake-tmux");
        std::fs::write(
            &fake_tmux,
            format!(
                "#!/bin/sh\nif [ \"$1\" = \"list-sessions\" ]; then exit 0; fi\nprintf '%s\\n' \"$*\" >> '{}'\n",
                fake_tmux_log.display()
            ),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&fake_tmux, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        let probe_script = format!(
            "{}sf_sync_tmux_agent_env 'starfane-sessions' '{}'\nprintf 'AGY=%s\\nHTTP=%s\\nHTTPS=%s\\n' \"${{AGY_CLI_FORCE_FILE_TOKEN_STORAGE:-}}\" \"${{http_proxy:-}}\" \"${{https_proxy:-}}\"\n",
            REMOTE_TMUX_AGENT_ENV_SYNC_FN,
            fake_tmux.display()
        );
        let out = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(&probe_script)
            .env_clear()
            .env("HOME", &dir)
            .env("PATH", "/usr/bin:/bin")
            .output()
            .unwrap();
        assert!(out.status.success(), "{:?}", out);
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains("AGY=1"), "{stdout}");
        assert!(stdout.contains("HTTP=http://127.0.0.1:7890"), "{stdout}");
        assert!(stdout.contains("HTTPS=http://127.0.0.1:7890"), "{stdout}");

        let logged = std::fs::read_to_string(&fake_tmux_log).unwrap();
        assert!(
            logged.contains("set-environment -g AGY_CLI_FORCE_FILE_TOKEN_STORAGE 1"),
            "{logged}"
        );
        assert!(
            logged.contains("set-environment -g https_proxy http://127.0.0.1:7890"),
            "{logged}"
        );
        assert!(
            logged.contains(
                "set-environment -t =starfane-sessions https_proxy http://127.0.0.1:7890"
            ),
            "{logged}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
