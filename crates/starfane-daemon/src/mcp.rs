//! `starfane mcp --agent <a>` — hand-rolled MCP stdio server (contracts §7.3).
//!
//! JSON-RPC 2.0, one JSON object per line on stdin/stdout; logs go to stderr
//! only (stdout is the protocol channel). Fully synchronous: no tokio.
//!
//! The dispatcher ([`McpServer`]) talks to the daemon through the
//! [`Transport`] trait so it can be unit-tested without a running daemon.

use crate::client::{ClientError, DaemonClient};
use serde::de::DeserializeOwned;
use serde_json::{json, Map, Value};
use starfane_proto::mcp::{negotiate_protocol_version, MCP_TOOL_NAMES};
use starfane_proto::{
    mcp_tool_schemas, AgentKind, ApiError, ArtifactPayload, AuthorRef, BindToken,
    CreatePipelineReq, DaemonCommand, Effort, EvidenceQuote, FalsifierSubmission, FalsifierVerdict,
    FinalReport, FindingId, HandoffDraft, HandoffId, HandoffStatus, HostId, HostSyncSummary,
    IdentityResolution, ListHostsResponse, MemoryScope, PaneId, PipelineSource, PlanDoc,
    PlaybookKind, RcaReport, ReviewId, ReviewReport, SessionId, SessionRecord, SessionState,
    Severity, StageBinding, StageKind, TriageReport, Via, LOCAL_HOST_ID,
};
use std::collections::BTreeMap;
use std::fmt;
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};

const JSONRPC_VERSION: &str = "2.0";
const PARSE_ERROR: i64 = -32700;
const INVALID_REQUEST: i64 = -32600;
const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;
const SERVER_NAME: &str = "starfane";
const IDENTITY_HINT: &str =
    "Retry the tool call with `from_session` set to your own session id (see candidates).";
const SERVER_INSTRUCTIONS: &str = "\
Starfane connects live coding-agent sessions (claude, codex, agy) across tmux/zellij panes and remote hosts.\n\
\n\
Sending work / handoffs / review requests:\n\
- When the user asks to hand off, forward context/incidents to, consult, or have another agent or model (e.g. claude, opus, sonnet, codex, gpt-5, agy, or another pane/window/host) review or continue work, NEVER ask the user to copy-paste.\n\
- Follow this sequence directly:\n\
  1. For reviews, checks, or blind audits (`intent=\"review\"`), ALWAYS spawn a brand-new zero-context session in `starfane-sessions` via `spawn_session` (`agent`, `host_id`, `model`, `effort`, `project_root`, `reuse_idle=false`) — NEVER reuse or hijack the user's own existing sessions outside `starfane-sessions`. Only target an existing human session from `list_sessions` when the user explicitly named that specific window/pane/session. Call `list_hosts` to inspect configured hosts, `[agents]` routing policies, known project roots, and active Mutagen sync mappings.\n\
  2. If a newly spawned `starfane-sessions` window is blocked on OAuth login or folder trust, STOP and report that to the user — NEVER fall back to hijacking another existing session. Remote hosts have isolated filesystems: pass `project_root` on the target host (local synced paths are mapped automatically via active Mutagen syncs).\n\
  3. Call `create_handoff` with `to: { session_id }`, structured full context in `body_md`, a concise `summary`, `intent` (`review` | `ask` | `continue` | `implement` | `fyi`), `mode` (`read_only` | `write`), and `include_diff: true` when sharing local uncommitted changes. Note: ad-hoc cross-agent reviews (outside a formal pipeline) do NOT require `self_test`.\n\
  4. Report the `handoff_id`, target (`tmux_target` / `model`), and `delivery.status` to the user.\n\
\n\
Inspecting cross-host workspaces:\n\
- Cross-host sessions do not share your local filesystem. Use `session_files` (listing or `grep`), `read_session_file` (bounded line-range reads confined to the session workspace), and `session_git_diff` (with `stat_only: true` first for large diffs) instead of asking the user to SSH or paste files.\n\
\n\
Receiving handoffs:\n\
- Whenever you are woken with a `starfane:` handoff pointer, immediately call `read_inbox` and call `ack_handoff(status=\"acked\")` before starting work. When finished, if the sender expects a report or reply, call `create_handoff(to: { session_id: <sender> })` first to wake them with your results, then call `ack_handoff(status=\"done\")`.";

// ---------------------------------------------------------------------------
// Transport
// ---------------------------------------------------------------------------

/// Failure of a daemon call as seen by the MCP dispatcher.
#[derive(Debug)]
pub enum CallError {
    /// The daemon answered with an error.
    Api(ApiError),
    /// The daemon could not be reached / the connection broke.
    Transport(String),
}

impl fmt::Display for CallError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CallError::Api(e) => write!(f, "{e}"),
            CallError::Transport(m) => write!(f, "{m}"),
        }
    }
}

impl std::error::Error for CallError {}

/// One request/response exchange with the daemon.
pub trait Transport {
    fn call(&mut self, cmd: DaemonCommand) -> Result<Value, CallError>;
}

/// Lazily connected UDS transport. On a transport-level failure it drops the
/// connection, reconnects once and retries; API errors are returned as-is.
pub struct UdsTransport {
    socket: PathBuf,
    client: Option<DaemonClient>,
}

impl UdsTransport {
    pub fn new(socket: &Path) -> Self {
        UdsTransport {
            socket: socket.to_path_buf(),
            client: None,
        }
    }
}

/// Connection attempts per call: the first one plus a single reconnect.
const UDS_ATTEMPTS: usize = 2;

fn is_idempotent_read(cmd: &DaemonCommand) -> bool {
    matches!(
        cmd,
        DaemonCommand::Ping
            | DaemonCommand::GetState
            | DaemonCommand::ListSessions { .. }
            | DaemonCommand::ListHosts { .. }
            | DaemonCommand::SessionFiles { .. }
            | DaemonCommand::ReadSessionFile { .. }
            | DaemonCommand::SessionGitDiff { .. }
            | DaemonCommand::ResolveIdentity { .. }
            | DaemonCommand::ReadInbox {
                mark_delivered: false,
                ..
            }
            | DaemonCommand::ListPipelines { .. }
            | DaemonCommand::GetPipeline { .. }
            | DaemonCommand::GetArtifact { .. }
            | DaemonCommand::MemorySearch { .. }
            | DaemonCommand::ListHandoffs { .. }
            | DaemonCommand::GetReview { .. }
            | DaemonCommand::ListReviews { .. }
            | DaemonCommand::GetPrecision { .. }
            | DaemonCommand::ListTmuxBackups { .. }
            | DaemonCommand::MigratePreflight { .. }
            | DaemonCommand::GetMigrationJob { .. }
    )
}

impl Transport for UdsTransport {
    fn call(&mut self, cmd: DaemonCommand) -> Result<Value, CallError> {
        let mut last_err = String::from("daemon call not attempted");
        for attempt in 1..=UDS_ATTEMPTS {
            if self.client.is_none() {
                match DaemonClient::connect(&self.socket, true) {
                    Ok(c) => self.client = Some(c),
                    Err(e) => {
                        log::warn!("starfane mcp: connect attempt {attempt} failed: {e}");
                        last_err = e.to_string();
                        continue;
                    }
                }
            }
            let Some(client) = self.client.as_mut() else {
                continue;
            };
            match client.call(cmd.clone()) {
                Ok(v) => return Ok(v),
                Err(ClientError::Api(e)) => return Err(CallError::Api(e)),
                Err(e) => {
                    log::warn!(
                        "starfane mcp: {} failed on attempt {attempt}: {e}",
                        cmd.name()
                    );
                    last_err = e.to_string();
                    self.client = None;
                    if !is_idempotent_read(&cmd) {
                        return Err(CallError::Transport(last_err));
                    }
                }
            }
        }
        Err(CallError::Transport(last_err))
    }
}

// ---------------------------------------------------------------------------
// Caller environment
// ---------------------------------------------------------------------------

/// In-process daemon transport for the Streamable HTTP `/mcp` endpoint.
/// Must be used from a blocking thread (`tokio::task::spawn_blocking`).
pub struct CoreTransport {
    core: crate::core::Core,
    handle: tokio::runtime::Handle,
}

impl CoreTransport {
    pub fn new(core: crate::core::Core, handle: tokio::runtime::Handle) -> Self {
        Self { core, handle }
    }
}

impl Transport for CoreTransport {
    fn call(&mut self, cmd: DaemonCommand) -> Result<Value, CallError> {
        self.handle
            .block_on(self.core.handle(cmd))
            .map_err(CallError::Api)
    }
}

/// Identity inputs captured once at startup (`ResolveIdentity` arguments).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CallerEnv {
    pub cwd: Option<String>,
    pub pane: Option<PaneId>,
    pub bind_token: Option<BindToken>,
    /// Ancestor PID chain (`self -> ppid -> ...`) for deterministic tmux/zellij pane matching
    /// when an agent CLI (e.g. Codex) strips `TMUX_PANE` from MCP subprocesses.
    pub pid_chain: Vec<u32>,
    /// Optional remote host id for HTTP `/mcp` callers (e.g. `mac-xiling`).
    pub host_id: Option<HostId>,
    /// Optional explicit session id hint from HTTP `/mcp?session_id=...`.
    pub session_hint: Option<SessionId>,
}

impl CallerEnv {
    pub fn capture() -> Self {
        let cwd = match std::env::current_dir() {
            Ok(p) => Some(p.to_string_lossy().into_owned()),
            Err(e) => {
                log::warn!("starfane mcp: cannot read current directory: {e}");
                None
            }
        };
        let pane = starfane_proto::EnvCtx::capture().pane_id();
        let pid_chain = starfane_tmux::pid_ancestors(std::process::id(), 16);
        CallerEnv {
            cwd,
            pane,
            bind_token: non_empty_env(starfane_proto::paths::ENV_BIND)
                .or_else(|| non_empty_env("BATON_BIND"))
                .map(BindToken::new),
            pid_chain,
            host_id: None,
            session_hint: None,
        }
    }
}

fn non_empty_env(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

/// Nearest ancestor (inclusive) containing `.git`; `start` itself if none.
fn git_root_of(start: &Path) -> PathBuf {
    start
        .ancestors()
        .find(|p| p.join(".git").exists())
        .unwrap_or(start)
        .to_path_buf()
}

// ---------------------------------------------------------------------------
// Tool errors and argument helpers
// ---------------------------------------------------------------------------

/// A tool-level failure, reported as `isError: true` (never a JSON-RPC error).
#[derive(Debug, Clone, PartialEq)]
struct ToolError {
    message: String,
    data: Option<Value>,
}

impl ToolError {
    fn new(message: impl Into<String>) -> Self {
        ToolError {
            message: message.into(),
            data: None,
        }
    }

    fn with_data(message: impl Into<String>, data: Value) -> Self {
        ToolError {
            message: message.into(),
            data: Some(data),
        }
    }
}

impl From<CallError> for ToolError {
    fn from(e: CallError) -> Self {
        match e {
            CallError::Api(api) => ToolError::with_data(
                api.message.clone(),
                json!({ "code": api.code, "message": api.message }),
            ),
            CallError::Transport(m) => ToolError::new(format!("starfane daemon unavailable: {m}")),
        }
    }
}

type Args = Map<String, Value>;

fn req_value<'a>(args: &'a Args, key: &str, why: &str) -> Result<&'a Value, ToolError> {
    match args.get(key) {
        None | Some(Value::Null) => Err(ToolError::new(format!(
            "missing required argument `{key}`{why}"
        ))),
        Some(v) => Ok(v),
    }
}

fn opt_str<'a>(args: &'a Args, key: &str) -> Result<Option<&'a str>, ToolError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.as_str())),
        Some(other) => Err(ToolError::new(format!(
            "argument `{key}` must be a string, got {}",
            type_name(other)
        ))),
    }
}

/// Required, non-blank string argument.
fn req_str<'a>(args: &'a Args, key: &str, why: &str) -> Result<&'a str, ToolError> {
    match opt_str(args, key)? {
        Some(s) if !s.trim().is_empty() => Ok(s),
        Some(_) => Err(ToolError::new(format!(
            "argument `{key}` must not be empty{why}"
        ))),
        None => Err(ToolError::new(format!(
            "missing required argument `{key}`{why}"
        ))),
    }
}

fn opt_bool(args: &Args, key: &str) -> Result<Option<bool>, ToolError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(other) => Err(ToolError::new(format!(
            "argument `{key}` must be a boolean, got {}",
            type_name(other)
        ))),
    }
}

fn parse_as<T: DeserializeOwned>(value: Value, what: &str) -> Result<T, ToolError> {
    serde_json::from_value(value).map_err(|e| ToolError::new(format!("invalid `{what}`: {e}")))
}

fn type_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

/// `{stage: shorthand}` → typed bindings.
fn parse_binding_map(map: &Args) -> Result<BTreeMap<StageKind, StageBinding>, ToolError> {
    let mut out = BTreeMap::new();
    for (stage, value) in map {
        let kind = StageKind::parse(stage)
            .ok_or_else(|| ToolError::new(format!("bindings: unknown stage `{stage}`")))?;
        let shorthand = value.as_str().ok_or_else(|| {
            ToolError::new(format!("bindings.{stage} must be a shorthand string"))
        })?;
        let binding = StageBinding::from_shorthand(shorthand)
            .map_err(|e| ToolError::new(format!("bindings.{stage}: {e}")))?;
        out.insert(kind, binding);
    }
    Ok(out)
}

fn describe_candidates(candidates: &[SessionRecord]) -> String {
    candidates
        .iter()
        .map(|c| {
            format!(
                "- {} (agent={}, pane={}, cwd={}, state={:?})",
                c.session_id,
                c.agent.as_str(),
                c.pane.as_ref().map(|p| p.as_str()).unwrap_or("-"),
                c.cwd.as_deref().unwrap_or("-"),
                c.state
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

// ---------------------------------------------------------------------------
// JSON-RPC framing
// ---------------------------------------------------------------------------

fn rpc_result(id: Value, result: Value) -> Value {
    json!({ "jsonrpc": JSONRPC_VERSION, "id": id, "result": result })
}

fn rpc_error(id: Value, code: i64, message: impl Into<String>) -> Value {
    json!({
        "jsonrpc": JSONRPC_VERSION,
        "id": id,
        "error": { "code": code, "message": message.into() }
    })
}

/// MCP `tools/call` result envelope.
fn tool_result(outcome: Result<Value, ToolError>) -> Value {
    match outcome {
        Ok(data) => {
            let structured = match data {
                Value::Object(_) => data,
                other => json!({ "result": other }),
            };
            json!({
                "content": [{ "type": "text", "text": structured.to_string() }],
                "structuredContent": structured,
                "isError": false
            })
        }
        Err(e) => {
            let mut structured = Map::new();
            structured.insert("error".into(), Value::String(e.message.clone()));
            let mut text = e.message;
            if let Some(data) = e.data {
                text.push('\n');
                text.push_str(&data.to_string());
                match data {
                    Value::Object(m) => {
                        for (k, v) in m {
                            structured.entry(k).or_insert(v);
                        }
                    }
                    other => {
                        structured.insert("data".into(), other);
                    }
                }
            }
            json!({
                "content": [{ "type": "text", "text": text }],
                "structuredContent": Value::Object(structured),
                "isError": true
            })
        }
    }
}

// ---------------------------------------------------------------------------
// Server
// ---------------------------------------------------------------------------

pub struct McpServer<T: Transport> {
    agent: AgentKind,
    env: CallerEnv,
    transport: T,
    identity: Option<SessionId>,
}

impl<T: Transport> McpServer<T> {
    pub fn new(agent: AgentKind, env: CallerEnv, transport: T) -> Self {
        McpServer {
            agent,
            env,
            transport,
            identity: None,
        }
    }

    /// Serve until EOF. Each non-empty input line yields at most one output line.
    pub fn serve<R: BufRead, W: Write>(&mut self, mut reader: R, mut writer: W) -> io::Result<()> {
        let mut buf = Vec::new();
        loop {
            buf.clear();
            let n = reader.read_until(b'\n', &mut buf)?;
            if n == 0 {
                return Ok(());
            }
            let response = match std::str::from_utf8(&buf) {
                Ok(line) if line.trim().is_empty() => None,
                Ok(line) => self.handle_line(line.trim()),
                Err(e) => Some(rpc_error(
                    Value::Null,
                    PARSE_ERROR,
                    format!("invalid UTF-8: {e}"),
                )),
            };
            if let Some(resp) = response {
                let line = serde_json::to_string(&resp)
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                writer.write_all(line.as_bytes())?;
                writer.write_all(b"\n")?;
                writer.flush()?;
            }
        }
    }

    /// Handle one JSON-RPC line; `None` for notifications and client responses.
    pub fn handle_line(&mut self, line: &str) -> Option<Value> {
        match serde_json::from_str::<Value>(line) {
            Ok(msg) => self.handle_message(msg),
            Err(e) => Some(rpc_error(
                Value::Null,
                PARSE_ERROR,
                format!("parse error: {e}"),
            )),
        }
    }

    /// Handle one parsed JSON-RPC message value; `None` for notifications and client responses.
    pub fn handle_value(&mut self, msg: Value) -> Option<Value> {
        self.handle_message(msg)
    }

    fn handle_message(&mut self, msg: Value) -> Option<Value> {
        let Value::Object(obj) = msg else {
            return Some(rpc_error(
                Value::Null,
                INVALID_REQUEST,
                "request must be a JSON object (batches are not supported)",
            ));
        };
        let id = obj.get("id").cloned();
        let Some(method) = obj.get("method").and_then(Value::as_str) else {
            if obj.contains_key("result") || obj.contains_key("error") {
                // A response to a server→client request; we never send any.
                log::debug!("starfane mcp: ignoring client response {id:?}");
                return None;
            }
            return Some(rpc_error(
                id.unwrap_or(Value::Null),
                INVALID_REQUEST,
                "missing `method`",
            ));
        };
        let params = obj.get("params").cloned().unwrap_or(Value::Null);
        let Some(id) = id else {
            // Notification: never answered (initialized, cancelled, ...).
            log::debug!("starfane mcp: notification {method}");
            return None;
        };
        let reply = match method {
            "initialize" => {
                let requested = params.get("protocolVersion").and_then(Value::as_str);
                rpc_result(
                    id,
                    json!({
                        "protocolVersion": negotiate_protocol_version(requested),
                        "capabilities": { "tools": {} },
                        "serverInfo": { "name": SERVER_NAME, "version": starfane_proto::VERSION },
                        "instructions": SERVER_INSTRUCTIONS
                    }),
                )
            }
            "ping" => rpc_result(id, json!({})),
            "tools/list" => rpc_result(id, json!({ "tools": mcp_tool_schemas() })),
            "tools/call" => match self.tools_call(&params) {
                Ok(result) => rpc_result(id, result),
                Err(message) => rpc_error(id, INVALID_PARAMS, message),
            },
            other => rpc_error(id, METHOD_NOT_FOUND, format!("method not found: {other}")),
        };
        Some(reply)
    }

    /// `Err` = JSON-RPC invalid params (unknown tool / malformed envelope).
    fn tools_call(&mut self, params: &Value) -> Result<Value, String> {
        let name = params
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| "tools/call requires a string `name`".to_string())?;
        if !MCP_TOOL_NAMES.contains(&name) {
            return Err(format!("unknown tool: {name}"));
        }
        let args = match params.get("arguments") {
            None | Some(Value::Null) => Map::new(),
            Some(Value::Object(m)) => m.clone(),
            Some(other) => {
                return Err(format!(
                    "tools/call `arguments` must be an object, got {}",
                    type_name(other)
                ))
            }
        };
        let outcome = self.call_tool(name, &args);
        if let Err(e) = &outcome {
            log::info!("starfane mcp: tool {name} returned error: {}", e.message);
        }
        Ok(tool_result(outcome))
    }

    fn call(&mut self, cmd: DaemonCommand) -> Result<Value, ToolError> {
        self.transport.call(cmd).map_err(ToolError::from)
    }

    /// Caller session: explicit `from_session` > cached identity > ResolveIdentity.
    fn caller(&mut self, args: &Args) -> Result<SessionId, ToolError> {
        if let Some(s) = opt_str(args, "from_session")? {
            let s = s.trim();
            if !s.is_empty() {
                return Ok(SessionId::new(s));
            }
        }
        if let Some(id) = &self.identity {
            return Ok(id.clone());
        }
        if let Some(host_id) = self.env.host_id.clone() {
            return self.resolve_remote_caller(&host_id);
        }
        let resolution = self.call(DaemonCommand::ResolveIdentity {
            agent: self.agent,
            cwd: self.env.cwd.clone(),
            pane: self.env.pane.clone(),
            bind_token: self.env.bind_token.clone(),
            session_hint: None,
            pid_chain: self.env.pid_chain.clone(),
        })?;
        let resolution: IdentityResolution = parse_as(resolution, "identity resolution")?;
        match resolution {
            IdentityResolution::Resolved { session_id, via } => {
                log::info!("starfane mcp: identity resolved to {session_id} via {via:?}");
                if !session_id.as_str().starts_with("tmux-") {
                    self.identity = Some(session_id.clone());
                }
                Ok(session_id)
            }
            IdentityResolution::Ambiguous { candidates } => Err(ToolError::with_data(
                format!(
                    "cannot tell which {} session this is ({} candidates):\n{}\n{IDENTITY_HINT}",
                    self.agent.as_str(),
                    candidates.len(),
                    describe_candidates(&candidates)
                ),
                json!({ "candidates": candidates, "hint": IDENTITY_HINT }),
            )),
            IdentityResolution::Unknown => Err(ToolError::with_data(
                format!(
                    "starfane does not know this {} session yet (no hook event matched pane/cwd). {IDENTITY_HINT}",
                    self.agent.as_str()
                ),
                json!({ "candidates": [], "hint": IDENTITY_HINT }),
            )),
        }
    }

    fn resolve_remote_caller(&mut self, host_id: &HostId) -> Result<SessionId, ToolError> {
        if self.env.session_hint.is_some() || self.env.pane.is_some() {
            let prefixed_pane = self.env.pane.as_ref().map(|p| {
                let s = p.as_str();
                if s.contains(':') {
                    p.clone()
                } else {
                    PaneId::new(format!("{host_id}:{s}"))
                }
            });
            let resolution = self.call(DaemonCommand::ResolveIdentity {
                agent: self.agent,
                cwd: self.env.cwd.clone(),
                pane: prefixed_pane,
                bind_token: self.env.bind_token.clone(),
                session_hint: self.env.session_hint.clone(),
                pid_chain: Vec::new(),
            })?;
            let resolution: IdentityResolution = parse_as(resolution, "identity resolution")?;
            if let IdentityResolution::Resolved { session_id, .. } = resolution {
                return Ok(session_id);
            }
        }

        let sessions_val = self.call(DaemonCommand::ListSessions {
            project: None,
            host_id: None,
            include_subagents: false,
            include_ended: false,
        })?;
        let sessions: Vec<SessionRecord> = parse_as(sessions_val, "sessions")?;
        let host_sessions: Vec<SessionRecord> = sessions
            .into_iter()
            .filter(|s| {
                !s.is_subagent
                    && s.agent == self.agent
                    && s.host_id.as_ref().is_some_and(|h| h == host_id)
            })
            .collect();
        let awake: Vec<SessionRecord> = host_sessions
            .iter()
            .filter(|s| s.state != SessionState::Suspended)
            .cloned()
            .collect();
        let working: Vec<SessionRecord> = awake
            .iter()
            .filter(|s| s.state == SessionState::Working)
            .cloned()
            .collect();
        if working.len() == 1 {
            return Ok(working[0].session_id.clone());
        }
        if awake.len() == 1 {
            return Ok(awake[0].session_id.clone());
        }
        if awake.len() > 1 {
            return Err(ToolError::with_data(
                format!(
                    "cannot tell which {} session on host {} this is ({} active candidates):\n{}\n{IDENTITY_HINT}",
                    self.agent.as_str(),
                    host_id,
                    awake.len(),
                    describe_candidates(&awake)
                ),
                json!({ "candidates": awake, "hint": IDENTITY_HINT }),
            ));
        }
        if !host_sessions.is_empty() {
            return Err(ToolError::with_data(
                format!(
                    "no awake {} session on host {} ({} suspended candidates):\n{}\n{IDENTITY_HINT}",
                    self.agent.as_str(),
                    host_id,
                    host_sessions.len(),
                    describe_candidates(&host_sessions)
                ),
                json!({ "candidates": host_sessions, "hint": IDENTITY_HINT }),
            ));
        }
        Err(ToolError::with_data(
            format!(
                "starfane found no active {} session on host {}. {IDENTITY_HINT}",
                self.agent.as_str(),
                host_id
            ),
            json!({ "candidates": [], "hint": IDENTITY_HINT }),
        ))
    }

    /// Optional caller for informational fields: never triggers a resolution.
    fn known_caller(&self, args: &Args) -> Result<Option<SessionId>, ToolError> {
        Ok(opt_str(args, "from_session")?
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(SessionId::new)
            .or_else(|| self.identity.clone()))
    }

    fn call_tool(&mut self, name: &str, args: &Args) -> Result<Value, ToolError> {
        let explicit_from = opt_str(args, "from_session")
            .ok()
            .flatten()
            .is_some_and(|s| !s.trim().is_empty());
        let had_cached = !explicit_from && self.identity.is_some();
        let res = self.call_tool_inner(name, args);
        if had_cached {
            if let Err(ref e) = res {
                let err_code = e
                    .data
                    .as_ref()
                    .and_then(|d| d.get("code"))
                    .and_then(Value::as_str);
                if matches!(err_code, Some("not_found") | Some("conflict"))
                    && e.message.contains("session")
                {
                    log::info!(
                        "starfane mcp: cached session {} ({}), clearing identity and retrying",
                        if err_code == Some("conflict") {
                            "reassigned"
                        } else {
                            "expired"
                        },
                        err_code.unwrap_or("unknown")
                    );
                    self.identity = None;
                    return self.call_tool_inner(name, args);
                }
            }
        }
        res
    }

    fn call_tool_inner(&mut self, name: &str, args: &Args) -> Result<Value, ToolError> {
        match name {
            "list_sessions" => self.tool_list_sessions(args),
            "list_hosts" => self.tool_list_hosts(args),
            "session_files" => self.tool_session_files(args),
            "read_session_file" => self.tool_read_session_file(args),
            "session_git_diff" => self.tool_session_git_diff(args),
            "create_handoff" => self.tool_create_handoff(args),
            "read_inbox" => self.tool_read_inbox(args),
            "ack_handoff" => self.tool_ack_handoff(args),
            "submit_review" => {
                let review: ReviewReport =
                    parse_as(req_value(args, "review", "")?.clone(), "review")?;
                self.submit(args, ArtifactPayload::Review(review))
            }
            "submit_triage" => {
                let triage: TriageReport =
                    parse_as(req_value(args, "triage", "")?.clone(), "triage")?;
                self.submit(args, ArtifactPayload::Triage(triage))
            }
            "report_milestone" => self.tool_report_milestone(args),
            "submit_falsifier_verdict" => self.tool_falsifier(args),
            "start_pipeline" => self.tool_start_pipeline(args),
            "spawn_session" => self.tool_spawn_session(args),
            "memory_search" => self.tool_memory_search(args),
            "memory_save" => self.tool_memory_save(args),
            "memory_update" => self.tool_memory_update(args),
            "memory_forget" => self.tool_memory_forget(args),
            other => Err(ToolError::new(format!("unknown tool: {other}"))),
        }
    }

    fn tool_list_sessions(&mut self, args: &Args) -> Result<Value, ToolError> {
        let project = opt_str(args, "project")?
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let host_id = opt_str(args, "host_id")?
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(HostId::new);
        let include_subagents = opt_bool(args, "include_subagents")?.unwrap_or(false);
        let include_ended = opt_bool(args, "include_ended")?.unwrap_or(false);
        let mut sessions = self.call(DaemonCommand::ListSessions {
            project,
            host_id,
            include_subagents,
            include_ended,
        })?;
        if let Some(arr) = sessions.as_array_mut() {
            for rec in arr {
                if let Some(m_obj) = rec.get_mut("metrics").and_then(Value::as_object_mut) {
                    if let Some(turns) = m_obj.remove("recent_turns").and_then(|v| match v {
                        Value::Array(a) => Some(a),
                        _ => None,
                    }) {
                        let valid_cnt = turns
                            .iter()
                            .filter(|t| {
                                t.get("ttft_ms")
                                    .and_then(Value::as_u64)
                                    .is_some_and(|v| v > 0)
                            })
                            .count();
                        if !turns.is_empty() {
                            m_obj.insert("recent_turn_count".into(), json!(turns.len()));
                            m_obj.insert("valid_ttft_turn_count".into(), json!(valid_cnt));
                        }
                    }
                }
            }
        }
        Ok(json!({ "sessions": sessions }))
    }

    fn tool_list_hosts(&mut self, args: &Args) -> Result<Value, ToolError> {
        let include_policies = opt_bool(args, "include_policies")?.unwrap_or(true);
        let include_syncs = opt_bool(args, "include_syncs")?.unwrap_or(true);
        self.call(DaemonCommand::ListHosts {
            include_policies,
            include_syncs,
        })
    }

    fn tool_session_files(&mut self, args: &Args) -> Result<Value, ToolError> {
        let session_id = SessionId::new(req_str(args, "session_id", "")?.trim());
        let query = opt_str(args, "query")?
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let grep = opt_str(args, "grep")?
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let regex = opt_bool(args, "regex")?.unwrap_or(false);
        let path_prefix = opt_str(args, "path_prefix")?
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let limit = Self::opt_usize_range(
            args,
            "limit",
            1,
            crate::core::workspace_files::MAX_WORKSPACE_FILES_LIMIT,
        )?;
        self.call(DaemonCommand::SessionFiles {
            session_id,
            query,
            grep,
            regex,
            path_prefix,
            limit,
        })
    }

    fn tool_read_session_file(&mut self, args: &Args) -> Result<Value, ToolError> {
        let session_id = SessionId::new(req_str(args, "session_id", "")?.trim());
        let path = req_str(args, "path", "")?.to_string();
        let line_start = Self::opt_usize_range(args, "line_start", 1, usize::MAX)?;
        let line_end = Self::opt_usize_range(args, "line_end", 1, usize::MAX)?;
        if let (Some(s), Some(e)) = (line_start, line_end) {
            if e < s {
                return Err(ToolError::new(
                    "argument `line_end` must be >= `line_start`",
                ));
            }
        }
        let max_bytes = Self::opt_usize_range(
            args,
            "max_bytes",
            1,
            crate::core::local_files::MAX_SESSION_FILE_READ_BYTES,
        )?;
        self.call(DaemonCommand::ReadSessionFile {
            session_id,
            path,
            line_start,
            line_end,
            max_bytes,
        })
    }

    fn tool_session_git_diff(&mut self, args: &Args) -> Result<Value, ToolError> {
        let session_id = SessionId::new(req_str(args, "session_id", "")?.trim());
        let file = opt_str(args, "file")?
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let context =
            Self::opt_usize_range(args, "context", 0, crate::core::git_diff::MAX_DIFF_CONTEXT)?;
        let stat_only = opt_bool(args, "stat_only")?.unwrap_or(false);
        self.call(DaemonCommand::SessionGitDiff {
            session_id,
            file,
            context,
            stat_only,
        })
    }

    fn tool_create_handoff(&mut self, args: &Args) -> Result<Value, ToolError> {
        for key in ["to", "intent", "mode", "summary", "body_md"] {
            req_value(args, key, "")?;
        }
        // Validate the shape before resolving identity (from_session is a placeholder here).
        let mut draft_obj = args.clone();
        draft_obj.insert("from_session".into(), Value::String(String::new()));
        let mut draft: HandoffDraft =
            parse_as(Value::Object(draft_obj), "create_handoff arguments")?;
        if draft.summary.trim().is_empty() {
            return Err(ToolError::new("argument `summary` must not be empty"));
        }
        draft.from_session = self.caller(args)?;
        self.call(DaemonCommand::CreateHandoff { draft })
    }

    fn tool_read_inbox(&mut self, args: &Args) -> Result<Value, ToolError> {
        let mark_delivered = opt_bool(args, "mark_delivered")?.unwrap_or(true);
        let session_id = self.caller(args)?;
        let items = self.call(DaemonCommand::ReadInbox {
            session_id,
            mark_delivered,
        })?;
        Ok(json!({ "items": items }))
    }

    fn tool_ack_handoff(&mut self, args: &Args) -> Result<Value, ToolError> {
        let handoff_id = HandoffId::new(req_str(args, "handoff_id", "")?.trim());
        let status = match req_str(args, "status", "")? {
            "acked" => HandoffStatus::Acked,
            "done" => HandoffStatus::Done,
            other => {
                return Err(ToolError::new(format!(
                    "argument `status` must be \"acked\" or \"done\", got {other:?}"
                )))
            }
        };
        let note = opt_str(args, "note")?.map(str::to_string);
        let session_id = self.caller(args)?;
        self.call(DaemonCommand::AckHandoff {
            session_id,
            handoff_id,
            status,
            note,
        })
    }

    fn submit(&mut self, args: &Args, artifact: ArtifactPayload) -> Result<Value, ToolError> {
        let session_id = self.caller(args)?;
        self.call(DaemonCommand::SubmitArtifact {
            session_id,
            artifact,
        })
    }

    fn tool_report_milestone(&mut self, args: &Args) -> Result<Value, ToolError> {
        match req_str(args, "kind", "")? {
            "plan" => {
                let doc: PlanDoc =
                    parse_as(req_value(args, "plan", " for kind=plan")?.clone(), "plan")?;
                self.submit(args, ArtifactPayload::Plan(doc))
            }
            "rca" => {
                let doc: RcaReport =
                    parse_as(req_value(args, "rca", " for kind=rca")?.clone(), "rca")?;
                self.submit(args, ArtifactPayload::Rca(doc))
            }
            "final_report" => {
                let doc: FinalReport = parse_as(
                    req_value(args, "report", " for kind=final_report")?.clone(),
                    "report",
                )?;
                self.submit(args, ArtifactPayload::Report(doc))
            }
            "progress" => {
                let text = req_str(args, "text", " for kind=progress")?.to_string();
                let notify_human = opt_bool(args, "notify_human")?.unwrap_or(false);
                let session_id = self.caller(args)?;
                self.call(DaemonCommand::ReportProgress {
                    session_id,
                    text,
                    notify_human,
                })
            }
            other => Err(ToolError::new(format!(
                "argument `kind` must be one of plan|rca|final_report|progress, got {other:?}"
            ))),
        }
    }

    fn tool_falsifier(&mut self, args: &Args) -> Result<Value, ToolError> {
        let review_id = ReviewId::new(req_str(args, "review_id", "")?.trim());
        let finding_id = FindingId::new(req_str(args, "finding_id", "")?.trim());
        let rationale = req_str(args, "rationale", "")?.to_string();
        let verdict = match req_str(args, "verdict", "")? {
            "confirmed" => FalsifierVerdict::Confirmed,
            "needs_human" => FalsifierVerdict::NeedsHuman,
            "disproved" => FalsifierVerdict::Disproved,
            "downgraded" => {
                let to = req_str(args, "to", " for verdict=downgraded")?;
                let to: Severity = parse_as(Value::String(to.to_string()), "to")?;
                FalsifierVerdict::Downgraded { to }
            }
            other => {
                return Err(ToolError::new(format!(
                    "argument `verdict` must be one of confirmed|needs_human|downgraded|disproved, got {other:?}"
                )))
            }
        };
        let counter_evidence: Vec<EvidenceQuote> = match args.get("counter_evidence") {
            None | Some(Value::Null) => Vec::new(),
            Some(v) => parse_as(v.clone(), "counter_evidence")?,
        };
        let session_id = self.caller(args)?;
        let submission = FalsifierSubmission {
            review_id,
            finding_id,
            verdict,
            rationale,
            counter_evidence,
            falsifier: AuthorRef {
                agent: self.agent,
                session_id: session_id.clone(),
                model: None,
            },
        };
        self.call(DaemonCommand::SubmitFalsifierVerdict {
            session_id,
            submission,
        })
    }

    fn tool_start_pipeline(&mut self, args: &Args) -> Result<Value, ToolError> {
        let goal = req_str(args, "goal", "")?.trim().to_string();
        let utterance = opt_str(args, "utterance")?
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let playbook = match opt_str(args, "playbook")? {
            Some(s) => Some(PlaybookKind::parse(s).ok_or_else(|| {
                ToolError::new(format!(
                    "argument `playbook` must be \"feature\" or \"debug\", got {s:?}"
                ))
            })?),
            None => None,
        };
        let explicit_bindings = match args.get("bindings") {
            None | Some(Value::Null) => None,
            Some(Value::Object(m)) if m.is_empty() => None,
            Some(Value::Object(m)) => Some(parse_binding_map(m)?),
            Some(other) => {
                return Err(ToolError::new(format!(
                    "argument `bindings` must be an object of stage → shorthand, got {}",
                    type_name(other)
                )))
            }
        };
        let project_root = match opt_str(args, "project_root")?
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(p) => p.to_string(),
            None => {
                let cwd = self.env.cwd.as_deref().ok_or_else(|| {
                    ToolError::new(
                        "argument `project_root` is required (working directory unknown)",
                    )
                })?;
                git_root_of(Path::new(cwd)).to_string_lossy().into_owned()
            }
        };
        let operator = self.known_caller(args)?.map(|s| s.0);
        let text = utterance.unwrap_or_else(|| goal.clone());

        let parsed = self.call(DaemonCommand::ParseUtterance {
            text: text.clone(),
            playbook,
            project: Some(project_root.clone()),
        })?;
        let playbook = match playbook {
            Some(p) => p,
            None => parse_as(
                req_value_of(&parsed, "playbook", "parse_utterance result")?,
                "parsed.playbook",
            )?,
        };
        let mut bindings: BTreeMap<StageKind, StageBinding> = match explicit_bindings {
            Some(b) => b,
            None => match parsed.get("resolved") {
                None | Some(Value::Null) => BTreeMap::new(),
                Some(v) => parse_as(v.clone(), "parsed.resolved")?,
            },
        };
        bindings.retain(|stage, _| stage.playbook() == playbook);
        let req = CreatePipelineReq {
            playbook,
            project_root,
            goal,
            bindings,
            options: None,
            source: PipelineSource {
                via: Via::Mcp,
                utterance: Some(text),
                operator,
            },
        };
        let pipeline = self.call(DaemonCommand::CreatePipeline { req })?;
        Ok(json!({ "pipeline": pipeline, "parsed": parsed, "needs_confirmation": true }))
    }

    fn tool_spawn_session(&mut self, args: &Args) -> Result<Value, ToolError> {
        let raw_agent = req_str(args, "agent", "")?.trim();
        let agent = match AgentKind::parse(raw_agent) {
            Some(a) if !a.is_shell() => a,
            _ => {
                return Err(ToolError::new(format!(
                    "argument `agent` must be one of claude|codex|agy, got {raw_agent:?}"
                )))
            }
        };
        let model = opt_str(args, "model")?
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let effort = match opt_str(args, "effort")?
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(s) => Some(Effort::parse(s).ok_or_else(|| {
                ToolError::new(format!(
                    "argument `effort` must be one of low|medium|high|xhigh|max|ultra, got {s:?}"
                ))
            })?),
            None => None,
        };
        let service_tier = match opt_str(args, "service_tier")?
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(s) => {
                let norm = starfane_adapters::normalize_codex_service_tier(s).ok_or_else(|| {
                    ToolError::new(format!(
                        "argument `service_tier` must be one of default|standard|priority|fast|ultrafast, got {s:?}"
                    ))
                })?;
                if agent != AgentKind::Codex && norm != "default" {
                    return Err(ToolError::new(format!(
                        "argument `service_tier` ({norm:?}) is only supported for codex"
                    )));
                }
                Some(norm.to_string())
            }
            None => None,
        };
        let host_id = opt_str(args, "host_id")?
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(HostId::new);
        let explicit_project_root = opt_str(args, "project_root")?
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let tmux_session = opt_str(args, "tmux_session")?
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let name = opt_str(args, "name")?
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let prompt = opt_str(args, "prompt")?
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let reuse_idle = opt_bool(args, "reuse_idle")?.unwrap_or(false);
        let from_session = self.known_caller(args)?;

        let hosts_val = self.call(DaemonCommand::ListHosts {
            include_policies: true,
            include_syncs: true,
        })?;
        let hosts_resp: ListHostsResponse = parse_as(hosts_val, "hosts")?;
        let policies = agents_config_from_policy_map(&hosts_resp.agent_policies);
        let effective_host = policies.resolve_target_host(agent, host_id.as_ref());
        if !policies.is_host_allowed(agent, &effective_host) {
            return Err(ToolError::new(format!(
                "spawning {agent} on host {effective_host:?} is disabled by [agents.{agent}].allowed_hosts"
            )));
        }
        let targets_remote = effective_host != LOCAL_HOST_ID;
        let known_host_projects: Vec<String> = hosts_resp
            .hosts
            .iter()
            .find(|h| h.host.id.as_str() == effective_host)
            .map(|h| h.known_projects.clone())
            .unwrap_or_default();

        let (project_root, reuse_proj_filter) = if targets_remote {
            if let Some(ref p) = explicit_project_root {
                if let Some(mapped) = map_path_via_syncs(&hosts_resp.syncs, &effective_host, p) {
                    (Some(mapped.clone()), Some(mapped))
                } else {
                    validate_unmapped_remote_project(
                        p,
                        &effective_host,
                        &known_host_projects,
                        self.env.cwd.as_deref(),
                    )?;
                    (Some(p.clone()), Some(p.clone()))
                }
            } else if let Some(mapped) = self
                .env
                .cwd
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .and_then(|cwd| map_path_via_syncs(&hosts_resp.syncs, &effective_host, cwd))
            {
                (Some(mapped.clone()), Some(mapped))
            } else {
                // Never leak an unmapped local `CallerEnv.cwd` onto a remote host;
                // when omitted, pass `None` so the remote host expands its own `$HOME/.agent_session`.
                (None, None)
            }
        } else {
            let resolved = explicit_project_root.clone().or_else(|| {
                self.env
                    .cwd
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            });
            (resolved.clone(), resolved)
        };

        if reuse_idle && prompt.is_none() {
            let sessions_val = self.call(DaemonCommand::ListSessions {
                project: None,
                host_id: Some(HostId::new(&effective_host)),
                include_subagents: false,
                include_ended: false,
            })?;
            let sessions: Vec<SessionRecord> = parse_as(sessions_val, "sessions")?;
            let proj_filter = reuse_proj_filter.as_deref();
            let explicit_filter = explicit_project_root.as_deref();
            let model_filter = model.as_deref().map(|m| m.to_ascii_lowercase());
            let target_pool = tmux_session.as_deref().unwrap_or("starfane-sessions");
            if let Some(matched) = sessions
                .into_iter()
                .filter(|s| {
                    !s.is_subagent
                        && s.agent == agent
                        && s.state == SessionState::Idle
                        && s.pane.is_some()
                        && s.effective_host_id() == effective_host.as_str()
                        && Some(&s.session_id) != from_session.as_ref()
                        && is_reusable_pool_session(s, target_pool)
                })
                .filter(|s| match proj_filter {
                    Some(p) => [Some(p), explicit_filter]
                        .into_iter()
                        .flatten()
                        .any(|target_p| {
                            let p_base = Path::new(target_p).file_name().and_then(|n| n.to_str());
                            [s.git_root.as_deref(), s.cwd.as_deref()]
                                .into_iter()
                                .flatten()
                                .any(|cand| {
                                    cand == target_p
                                        || Path::new(cand).starts_with(Path::new(target_p))
                                        || p_base.is_some_and(|b| {
                                            Path::new(cand)
                                                .file_name()
                                                .and_then(|n| n.to_str())
                                                .is_some_and(|cb| cb.eq_ignore_ascii_case(b))
                                        })
                                })
                        }),
                    None if targets_remote => {
                        // Remote spawn without `project_root` or sync mapping defaults to
                        // `~/.agent_session`; never hijack an unrelated remote project repo.
                        let mut has_any_path = false;
                        let mut has_scratch = false;
                        for cand in [s.git_root.as_deref(), s.cwd.as_deref()]
                            .into_iter()
                            .flatten()
                        {
                            let trimmed = trim_trailing_slash(cand.trim());
                            if !trimmed.is_empty() {
                                has_any_path = true;
                                if is_mcp_scratchpad_workspace(trimmed) {
                                    has_scratch = true;
                                }
                            }
                        }
                        !has_any_path || has_scratch
                    }
                    None => true,
                })
                .filter(|s| {
                    model_filter.as_deref().is_none_or(|m| {
                        s.model
                            .as_deref()
                            .is_some_and(|sm| sm.to_ascii_lowercase().contains(m))
                    })
                })
                .filter(|s| {
                    effort.is_none_or(|want| {
                        let want_norm = want.for_agent(agent);
                        s.effort.as_deref().is_some_and(|se| {
                            se.eq_ignore_ascii_case(want.as_str())
                                || se.eq_ignore_ascii_case(want_norm)
                        })
                    })
                })
                .max_by_key(|s| s.last_event_ms)
            {
                return Ok(json!({
                    "reused": true,
                    "session_id": matched.session_id,
                    "pane_id": matched.pane,
                    "host_id": matched.effective_host_id(),
                    "tmux_target": matched.tmux_target,
                    "tmux_label": matched.tmux_label,
                    "agent": matched.agent,
                    "model": matched.model,
                    "effort": matched.effort,
                    "cwd": matched.cwd,
                }));
            }
        }

        self.call(DaemonCommand::SpawnSession {
            agent,
            host_id,
            model,
            effort,
            service_tier,
            project_root,
            tmux_session,
            name,
            prompt,
            from_session,
        })
    }

    fn opt_memory_scope(args: &Args, key: &str) -> Result<Option<MemoryScope>, ToolError> {
        match opt_str(args, key)?.map(str::trim).filter(|s| !s.is_empty()) {
            None => Ok(None),
            Some(raw) => MemoryScope::parse(raw).map(Some).ok_or_else(|| {
                ToolError::new(format!(
                    "argument `{key}` must be one of global|project|note, got {raw:?}"
                ))
            }),
        }
    }

    fn opt_string_vec(args: &Args, key: &str) -> Result<Option<Vec<String>>, ToolError> {
        match args.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::Array(items)) => {
                let mut out = Vec::with_capacity(items.len());
                for item in items {
                    let s = item.as_str().ok_or_else(|| {
                        ToolError::new(format!(
                            "argument `{key}` items must be strings, got {}",
                            type_name(item)
                        ))
                    })?;
                    let clean = s.trim();
                    if !clean.is_empty() {
                        out.push(clean.to_string());
                    }
                }
                Ok(Some(out))
            }
            Some(other) => Err(ToolError::new(format!(
                "argument `{key}` must be an array of strings, got {}",
                type_name(other)
            ))),
        }
    }

    fn opt_usize_range(
        args: &Args,
        key: &str,
        min: usize,
        max: usize,
    ) -> Result<Option<usize>, ToolError> {
        match args.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::Number(n)) => {
                let Some(u) = n.as_u64() else {
                    return Err(ToolError::new(format!(
                        "argument `{key}` must be a non-negative integer"
                    )));
                };
                let Ok(v) = usize::try_from(u) else {
                    return Err(ToolError::new(format!("argument `{key}` is out of range")));
                };
                if v < min || v > max {
                    if max == usize::MAX {
                        return Err(ToolError::new(format!("argument `{key}` must be >= {min}")));
                    }
                    return Err(ToolError::new(format!(
                        "argument `{key}` must be between {min} and {max}"
                    )));
                }
                Ok(Some(v))
            }
            Some(other) => Err(ToolError::new(format!(
                "argument `{key}` must be an integer, got {}",
                type_name(other)
            ))),
        }
    }

    fn opt_limit_clamped(args: &Args) -> Result<Option<usize>, ToolError> {
        Self::opt_usize_range(args, "limit", 1, 50)
    }

    fn infer_project_from_env_cwd(&self) -> Option<String> {
        let cwd = self.env.cwd.as_deref()?;
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/nonexistent-home"));
        crate::core::memory::infer_project_from_cwd_path(&home, cwd)
    }

    fn tool_memory_search(&mut self, args: &Args) -> Result<Value, ToolError> {
        let query = opt_str(args, "query")?
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let scope = Self::opt_memory_scope(args, "scope")?;
        let project = match opt_str(args, "project")?
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(p) if p.eq_ignore_ascii_case("current") => self.infer_project_from_env_cwd(),
            Some(p) => Some(p.to_string()),
            None => None,
        };
        let tag = opt_str(args, "tag")?
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let include_archived = opt_bool(args, "include_archived")?.unwrap_or(false);
        let limit = Self::opt_limit_clamped(args)?;
        let from_session = self.known_caller(args)?;
        self.call(DaemonCommand::MemorySearch {
            query,
            scope,
            project,
            tag,
            include_archived,
            limit,
            from_session,
        })
    }

    fn tool_memory_save(&mut self, args: &Args) -> Result<Value, ToolError> {
        let title = req_str(args, "title", "")?.trim().to_string();
        let content = req_str(args, "content", "")?.trim().to_string();
        let scope = Self::opt_memory_scope(args, "scope")?;
        let explicit_proj = opt_str(args, "project")?
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let project = if scope == Some(MemoryScope::Global) {
            None
        } else {
            explicit_proj.or_else(|| self.infer_project_from_env_cwd())
        };
        let tags = Self::opt_string_vec(args, "tags")?.unwrap_or_default();
        let pinned = opt_bool(args, "pinned")?.unwrap_or(false);
        let from_session = self.known_caller(args)?;
        self.call(DaemonCommand::MemorySave {
            scope,
            project,
            title,
            content,
            tags,
            pinned,
            source_agent: Some(self.agent),
            from_session,
        })
    }

    fn tool_memory_update(&mut self, args: &Args) -> Result<Value, ToolError> {
        let id = req_str(args, "id", "")?.trim().to_string();
        let scope = Self::opt_memory_scope(args, "scope")?;
        let project = opt_str(args, "project")?.map(|s| s.trim().to_string());
        let title = match opt_str(args, "title")? {
            None => None,
            Some(s) if s.trim().is_empty() => {
                return Err(ToolError::new("argument `title` must not be empty"))
            }
            Some(s) => Some(s.trim().to_string()),
        };
        let content = match opt_str(args, "content")? {
            None => None,
            Some(s) if s.trim().is_empty() => {
                return Err(ToolError::new("argument `content` must not be empty"))
            }
            Some(s) => Some(s.trim().to_string()),
        };
        let tags = Self::opt_string_vec(args, "tags")?;
        let pinned = opt_bool(args, "pinned")?;
        let archived = opt_bool(args, "archived")?;
        let from_session = self.known_caller(args)?;
        self.call(DaemonCommand::MemoryUpdate {
            id,
            scope,
            project,
            title,
            content,
            tags,
            pinned,
            archived,
            from_session,
        })
    }

    fn tool_memory_forget(&mut self, args: &Args) -> Result<Value, ToolError> {
        let id = req_str(args, "id", "")?.trim().to_string();
        let hard_delete = opt_bool(args, "hard_delete")?.unwrap_or(false);
        let from_session = self.known_caller(args)?;
        self.call(DaemonCommand::MemoryForget {
            id,
            hard_delete,
            from_session,
        })
    }
}

fn agents_config_from_policy_map(
    map: &BTreeMap<String, starfane_proto::AgentHostPolicyInfo>,
) -> crate::config::AgentsConfig {
    let to_policy = |key: &str| {
        map.get(key)
            .map(|p| crate::config::AgentHostPolicy {
                default_host: p.default_host.clone(),
                allowed_hosts: p.allowed_hosts.clone(),
            })
            .unwrap_or_default()
    };
    crate::config::AgentsConfig {
        claude: to_policy("claude"),
        codex: to_policy("codex"),
        agy: to_policy("agy"),
        dsh: to_policy("dsh"),
        ..Default::default()
    }
}

fn trim_trailing_slash(p: &str) -> &str {
    if p == "/" {
        p
    } else {
        p.trim_end_matches('/')
    }
}

/// Only sessions inside the managed `starfane-sessions` (or explicitly requested `tmux_session`)
/// pool are eligible for `spawn_session(reuse_idle=true)`. Human-owned tmux windows (`codex:2.0`,
/// `opensource:1.0`, `zyj:1.0`, etc.) must NEVER be hijacked by `reuse_idle`.
fn is_reusable_pool_session(s: &SessionRecord, target_pool: &str) -> bool {
    if let Some(target) = s.tmux_target.as_deref().filter(|t| !t.is_empty()) {
        let target_pfx = format!("{target_pool}:");
        return target.starts_with(&target_pfx);
    }
    if let Some(label) = s.tmux_label.as_deref().filter(|l| !l.is_empty()) {
        let label_pfx = format!("{target_pool}-");
        return label.starts_with(&label_pfx);
    }
    true
}

fn is_mcp_scratchpad_workspace(raw: &str) -> bool {
    let clean = trim_trailing_slash(raw.trim());
    if clean.is_empty() || clean == "/" || clean == "~" {
        return true;
    }
    if matches!(clean, "/tmp" | "/private/tmp" | "/var/tmp" | "/root") {
        return true;
    }
    if clean.contains("/.agent_session") || clean.ends_with("\\.agent_session") {
        return true;
    }
    let base = Path::new(clean)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("");
    if base.eq_ignore_ascii_case(".agent_session") || base.eq_ignore_ascii_case("default-workspace")
    {
        return true;
    }
    let parts: Vec<&str> = clean.split('/').filter(|seg| !seg.is_empty()).collect();
    matches!(parts.as_slice(), ["Users", _] | ["home", _])
}

fn map_path_via_syncs(syncs: &[HostSyncSummary], host_id: &str, raw_path: &str) -> Option<String> {
    let clean = trim_trailing_slash(raw_path.trim());
    if clean.is_empty() {
        return None;
    }
    let candidate = Path::new(clean);
    let mut best: Option<(usize, String)> = None;
    for sync in syncs {
        if sync.host_id.as_str() != host_id {
            continue;
        }
        let local_root = trim_trailing_slash(sync.local_path.trim());
        let remote_root = trim_trailing_slash(sync.remote_path.trim());
        if local_root.is_empty() || remote_root.is_empty() {
            continue;
        }
        if let Ok(rel) = candidate.strip_prefix(Path::new(local_root)) {
            let mapped = if rel.as_os_str().is_empty() {
                remote_root.to_string()
            } else {
                let rel_str = rel.to_string_lossy();
                let rel_clean = rel_str.trim_start_matches('/');
                if remote_root == "/" {
                    format!("/{rel_clean}")
                } else {
                    format!("{remote_root}/{rel_clean}")
                }
            };
            let score = local_root.len();
            if best.as_ref().is_none_or(|(best_len, _)| score > *best_len) {
                best = Some((score, mapped));
            }
        }
    }
    best.map(|(_, mapped)| mapped)
}

fn validate_unmapped_remote_project(
    explicit: &str,
    effective_host: &str,
    known_host_projects: &[String],
    caller_cwd: Option<&str>,
) -> Result<(), ToolError> {
    let trimmed = explicit.trim();
    if !trimmed.starts_with("/Users/") {
        return Ok(());
    }
    if known_host_projects.iter().any(|kp| kp == trimmed) {
        return Ok(());
    }
    let base = Path::new(trimmed).file_name().and_then(|n| n.to_str());
    let matching_basename: Vec<String> = base
        .map(|b| {
            known_host_projects
                .iter()
                .filter(|kp| {
                    Path::new(kp)
                        .file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|kb| kb.eq_ignore_ascii_case(b))
                })
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    if !matching_basename.is_empty() {
        return Err(ToolError::with_data(
            format!(
                "project_root {trimmed:?} is a local path with no active sync to host {effective_host:?}; matching remote project(s): {}. Pass the remote path or basename, or configure a Mutagen sync.",
                matching_basename.join(", ")
            ),
            json!({
                "host_id": effective_host,
                "suggested_projects": matching_basename,
                "known_projects": known_host_projects,
            }),
        ));
    }
    let looks_local_home = std::env::var_os("HOME")
        .and_then(|h| h.into_string().ok())
        .is_some_and(|h| !h.is_empty() && Path::new(trimmed).starts_with(Path::new(&h)))
        || caller_cwd.is_some_and(|c| {
            let ct = trim_trailing_slash(c.trim());
            !ct.is_empty() && Path::new(trimmed).starts_with(Path::new(ct))
        });
    let remote_has_non_macos_roots = !known_host_projects.is_empty()
        && known_host_projects
            .iter()
            .all(|kp| !kp.starts_with("/Users/"));
    if looks_local_home || remote_has_non_macos_roots {
        return Err(ToolError::with_data(
            format!(
                "project_root {trimmed:?} appears to be a local /Users/... path with no active sync to host {effective_host:?}; known remote projects: {:?}. Pass a remote path or omit project_root.",
                known_host_projects
            ),
            json!({
                "host_id": effective_host,
                "suggested_projects": known_host_projects,
                "known_projects": known_host_projects,
            }),
        ));
    }
    Ok(())
}

fn req_value_of(obj: &Value, key: &str, what: &str) -> Result<Value, ToolError> {
    match obj.get(key) {
        None | Some(Value::Null) => Err(ToolError::new(format!("{what} is missing `{key}`"))),
        Some(v) => Ok(v.clone()),
    }
}

/// Entry point of `starfane mcp --agent <a>`. Returns the process exit code.
pub fn run_stdio(agent: AgentKind, socket: &Path) -> i32 {
    let env = CallerEnv::capture();
    log::info!(
        "starfane mcp: serving agent={} socket={} pane={:?}",
        agent.as_str(),
        socket.display(),
        env.pane
    );
    let mut server = McpServer::new(agent, env, UdsTransport::new(socket));
    let stdin = io::stdin();
    let stdout = io::stdout();
    match server.serve(stdin.lock(), stdout.lock()) {
        Ok(()) => 0,
        Err(e) => {
            log::error!("starfane mcp: stdio error: {e}");
            eprintln!("starfane mcp: stdio error: {e}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use starfane_proto::ErrorCode;
    use std::collections::VecDeque;

    type Responder = Box<dyn FnMut(&DaemonCommand) -> Result<Value, CallError>>;

    struct StubTransport {
        calls: Vec<DaemonCommand>,
        responder: Responder,
    }

    impl Transport for StubTransport {
        fn call(&mut self, cmd: DaemonCommand) -> Result<Value, CallError> {
            let r = (self.responder)(&cmd);
            self.calls.push(cmd);
            r
        }
    }

    fn resolved(id: &str) -> Value {
        json!({"status": "resolved", "session_id": id, "via": "env"})
    }

    /// Identity resolves to `s-cached`; everything else returns `{}`.
    fn default_responder() -> Responder {
        Box::new(|cmd| match cmd {
            DaemonCommand::ResolveIdentity { .. } => Ok(resolved("s-cached")),
            DaemonCommand::ListSessions { .. } | DaemonCommand::ReadInbox { .. } => Ok(json!([])),
            DaemonCommand::ListHosts { .. } => Ok(json!({
                "hosts": [],
                "agent_policies": {},
                "syncs": []
            })),
            _ => Ok(json!({})),
        })
    }

    fn server(responder: Responder) -> McpServer<StubTransport> {
        McpServer::new(
            AgentKind::Codex,
            CallerEnv {
                cwd: Some("/tmp/proj".into()),
                pane: Some(PaneId::new("%3")),
                bind_token: None,
                pid_chain: vec![4200, 4100],
                host_id: None,
                session_hint: None,
            },
            StubTransport {
                calls: Vec::new(),
                responder,
            },
        )
    }

    fn call_tool(s: &mut McpServer<StubTransport>, name: &str, args: Value) -> Value {
        let req = json!({"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":name,"arguments":args}});
        let resp = s.handle_line(&req.to_string()).expect("response");
        assert_eq!(resp["id"], 7);
        resp["result"].clone()
    }

    fn session_of(cmd: &DaemonCommand) -> Option<&str> {
        match cmd {
            DaemonCommand::ReadInbox { session_id, .. }
            | DaemonCommand::AckHandoff { session_id, .. }
            | DaemonCommand::SubmitArtifact { session_id, .. }
            | DaemonCommand::SubmitFalsifierVerdict { session_id, .. }
            | DaemonCommand::ReportProgress { session_id, .. } => Some(session_id.as_str()),
            DaemonCommand::CreateHandoff { draft } => Some(draft.from_session.as_str()),
            _ => None,
        }
    }

    #[test]
    fn initialize_negotiates_and_reports_server_info() {
        let mut s = server(default_responder());
        let r = s
            .handle_line(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{}}}"#)
            .unwrap();
        assert_eq!(r["result"]["protocolVersion"], "2025-03-26");
        assert_eq!(r["result"]["capabilities"], json!({"tools": {}}));
        assert_eq!(r["result"]["serverInfo"]["name"], "starfane");
        assert_eq!(
            r["result"]["serverInfo"]["version"],
            starfane_proto::VERSION
        );
        let instructions = r["result"]["instructions"]
            .as_str()
            .expect("initialize must return instructions");
        assert!(instructions.contains("list_sessions"));
        assert!(instructions.contains("create_handoff"));
        assert!(instructions.contains("spawn_session"));
        assert!(instructions.contains("read_inbox"));
        let r = s
            .handle_line(r#"{"jsonrpc":"2.0","id":2,"method":"initialize","params":{"protocolVersion":"1999-01-01"}}"#)
            .unwrap();
        assert_eq!(r["result"]["protocolVersion"], "2025-06-18");
        assert!(
            s.transport.calls.is_empty(),
            "initialize must not touch the daemon"
        );
    }

    #[test]
    fn notifications_ping_and_errors() {
        let mut s = server(default_responder());
        assert!(s
            .handle_line(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#)
            .is_none());
        let r = s
            .handle_line(r#"{"jsonrpc":"2.0","id":"p","method":"ping"}"#)
            .unwrap();
        assert_eq!(r["id"], "p");
        assert_eq!(r["result"], json!({}));
        let r = s
            .handle_line(r#"{"jsonrpc":"2.0","id":3,"method":"resources/list"}"#)
            .unwrap();
        assert_eq!(r["error"]["code"], METHOD_NOT_FOUND);
        let r = s.handle_line("{not json").unwrap();
        assert_eq!(r["error"]["code"], PARSE_ERROR);
        assert_eq!(r["id"], Value::Null);
        let r = s.handle_line("[1,2]").unwrap();
        assert_eq!(r["error"]["code"], INVALID_REQUEST);
        let r = call_tool_raw(&mut s, json!({"name": "nope"}));
        assert_eq!(r["error"]["code"], INVALID_PARAMS);
    }

    fn call_tool_raw(s: &mut McpServer<StubTransport>, params: Value) -> Value {
        let req = json!({"jsonrpc":"2.0","id":9,"method":"tools/call","params":params});
        s.handle_line(&req.to_string()).unwrap()
    }

    #[test]
    fn tools_list_has_eighteen_tools() {
        let mut s = server(default_responder());
        let r = s
            .handle_line(r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#)
            .unwrap();
        let tools = r["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 18);
        let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert_eq!(names, MCP_TOOL_NAMES);
        assert!(tools.iter().all(|t| t["inputSchema"]["type"] == "object"));
    }

    #[test]
    fn serve_reads_lines_and_writes_one_line_per_request() {
        let mut s = server(default_responder());
        let input = concat!(
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
            "\n\n",
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"list_sessions"}}"#,
            "\n"
        );
        let mut out = Vec::new();
        s.serve(input.as_bytes(), &mut out).unwrap();
        let text = String::from_utf8(out).unwrap();
        let lines: Vec<Value> = text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["id"], 1);
        assert_eq!(lines[1]["result"]["isError"], false);
        assert_eq!(
            lines[1]["result"]["structuredContent"],
            json!({"sessions": []})
        );
        assert_eq!(lines[1]["result"]["content"][0]["type"], "text");
        assert!(matches!(
            s.transport.calls.as_slice(),
            [DaemonCommand::ListSessions {
                include_subagents: false,
                project: None,
                host_id: None,
                include_ended: false,
            }]
        ));
    }

    #[test]
    fn argument_validation_reports_is_error_without_daemon_calls() {
        let mut s = server(default_responder());
        let cases = [
            ("create_handoff", json!({"intent": "review"}), "`to`"),
            (
                "ack_handoff",
                json!({"handoff_id": "H-1", "status": "pending"}),
                "acked",
            ),
            ("report_milestone", json!({"kind": "progress"}), "`text`"),
            ("report_milestone", json!({"kind": "plan"}), "`plan`"),
            ("report_milestone", json!({"kind": "weird"}), "kind"),
            (
                "submit_falsifier_verdict",
                json!({"review_id":"R-1","finding_id":"F-1","verdict":"downgraded","rationale":"x"}),
                "`to`",
            ),
            (
                "submit_review",
                json!({"review": {"depth": "D9"}}),
                "invalid `review`",
            ),
            ("start_pipeline", json!({"utterance": "x"}), "`goal`"),
            (
                "start_pipeline",
                json!({"goal": "g", "bindings": {"bogus": "codex"}}),
                "unknown stage",
            ),
            (
                "list_sessions",
                json!({"include_subagents": "yes"}),
                "boolean",
            ),
            ("spawn_session", json!({}), "`agent`"),
            (
                "spawn_session",
                json!({"agent": "shell"}),
                "claude|codex|agy",
            ),
            ("spawn_session", json!({"agent": "gpt"}), "claude|codex|agy"),
            (
                "spawn_session",
                json!({"agent": "codex", "effort": "extreme"}),
                "low|medium|high|xhigh|max|ultra",
            ),
            (
                "spawn_session",
                json!({"agent": "codex", "model": 123}),
                "string",
            ),
            (
                "spawn_session",
                json!({"agent": "codex", "from_session": 42}),
                "string",
            ),
        ];
        for (tool, args, needle) in cases {
            let r = call_tool(&mut s, tool, args);
            assert_eq!(r["isError"], true, "{tool} should fail");
            let msg = r["content"][0]["text"].as_str().unwrap();
            assert!(msg.contains(needle), "{tool}: {msg:?} lacks {needle:?}");
            assert!(r["structuredContent"]["error"].is_string());
        }
        assert!(s.transport.calls.is_empty());
    }

    #[test]
    fn from_session_wins_over_cached_identity() {
        let mut s = server(default_responder());
        // First call resolves and caches the identity.
        let r = call_tool(&mut s, "read_inbox", json!({}));
        assert_eq!(r["isError"], false);
        assert_eq!(r["structuredContent"], json!({"items": []}));
        // Cached: no second ResolveIdentity.
        call_tool(
            &mut s,
            "ack_handoff",
            json!({"handoff_id": "H-1", "status": "done"}),
        );
        // Explicit from_session wins.
        call_tool(
            &mut s,
            "report_milestone",
            json!({"kind": "progress", "text": "half way", "from_session": "s-explicit"}),
        );
        let calls = &s.transport.calls;
        let resolves = calls
            .iter()
            .filter(|c| matches!(c, DaemonCommand::ResolveIdentity { .. }))
            .count();
        assert_eq!(resolves, 1);
        let sessions: Vec<&str> = calls.iter().filter_map(session_of).collect();
        assert_eq!(sessions, vec!["s-cached", "s-cached", "s-explicit"]);
        match &calls[0] {
            DaemonCommand::ResolveIdentity {
                agent, pane, cwd, ..
            } => {
                assert_eq!(*agent, AgentKind::Codex);
                assert_eq!(pane.as_ref().map(|p| p.as_str()), Some("%3"));
                assert_eq!(cwd.as_deref(), Some("/tmp/proj"));
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn from_session_skips_resolution_entirely() {
        let mut s = server(default_responder());
        call_tool(
            &mut s,
            "read_inbox",
            json!({"from_session": "s-x", "mark_delivered": false}),
        );
        assert!(matches!(
            s.transport.calls.as_slice(),
            [DaemonCommand::ReadInbox { session_id, mark_delivered: false }] if session_id.as_str() == "s-x"
        ));
    }

    #[test]
    fn ambiguous_identity_lists_candidates_and_is_not_cached() {
        let mut s = server(Box::new(|cmd| match cmd {
            DaemonCommand::ResolveIdentity { .. } => {
                Ok(json!({"status": "ambiguous", "candidates": [{
                    "session_id": "s-a", "agent": "codex", "pane": "%1", "pane_resolution": "cwd_match",
                    "cwd": "/tmp/proj", "git_root": null, "model": null, "state": "idle",
                    "state_since_ms": 0, "last_event_id": null, "last_event_ms": 0,
                    "last_message": null, "parent_session_id": null, "is_subagent": false,
                    "subagent_count": 0, "active_subagents": 0, "stage": null, "unread_inbox": 0,
                    "confidence": "exact"
                }]}))
            }
            _ => Ok(json!({})),
        }));
        let r = call_tool(&mut s, "read_inbox", json!({}));
        assert_eq!(r["isError"], true);
        let text = r["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("s-a"), "{text}");
        assert!(text.contains("from_session"));
        assert_eq!(r["structuredContent"]["candidates"][0]["session_id"], "s-a");
        call_tool(&mut s, "read_inbox", json!({}));
        let resolves = s
            .transport
            .calls
            .iter()
            .filter(|c| matches!(c, DaemonCommand::ResolveIdentity { .. }))
            .count();
        assert_eq!(resolves, 2, "non-resolved identities must not be cached");
    }

    #[test]
    fn unknown_identity_and_api_errors_become_is_error() {
        let mut s = server(Box::new(|cmd| match cmd {
            DaemonCommand::ResolveIdentity { .. } => Ok(json!({"status": "unknown"})),
            DaemonCommand::ListSessions { .. } => Err(CallError::Api(ApiError::new(
                ErrorCode::Unavailable,
                "tmux down",
            ))),
            _ => Ok(json!({})),
        }));
        let r = call_tool(
            &mut s,
            "submit_triage",
            json!({"triage": {
                "symptom": "500s", "hypotheses": []
            }}),
        );
        assert_eq!(r["isError"], true);
        assert!(r["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("from_session"));
        let r = call_tool(&mut s, "list_sessions", json!({}));
        assert_eq!(r["isError"], true);
        assert_eq!(r["structuredContent"]["code"], "unavailable");
        assert!(r["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("tmux down"));
    }

    #[test]
    fn create_handoff_and_falsifier_build_commands() {
        let mut s = server(default_responder());
        let r = call_tool(
            &mut s,
            "create_handoff",
            json!({
                "to": {"stage": {"pipeline_id": "P-1", "stage": "test_review"}},
                "intent": "review", "mode": "read_only", "summary": "done", "body_md": "b",
                "self_test": {"cmd": "cargo test", "outcome": "pass"},
                "from_session": "s-builder"
            }),
        );
        assert_eq!(r["isError"], false, "{r}");
        let r = call_tool(
            &mut s,
            "submit_falsifier_verdict",
            json!({"review_id":"R-1","finding_id":"F-2","verdict":"downgraded","to":"minor",
                   "rationale":"guarded","from_session":"s-f"}),
        );
        assert_eq!(r["isError"], false, "{r}");
        match &s.transport.calls[..] {
            [DaemonCommand::CreateHandoff { draft }, DaemonCommand::SubmitFalsifierVerdict {
                session_id,
                submission,
            }] => {
                assert_eq!(draft.from_session.as_str(), "s-builder");
                assert!(draft.self_test.is_some());
                assert_eq!(session_id.as_str(), "s-f");
                assert_eq!(
                    submission.verdict,
                    FalsifierVerdict::Downgraded {
                        to: Severity::Minor
                    }
                );
                assert_eq!(submission.falsifier.session_id.as_str(), "s-f");
                assert_eq!(submission.falsifier.agent, AgentKind::Codex);
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn milestone_plan_without_header_is_submitted() {
        let mut s = server(default_responder());
        let r = call_tool(
            &mut s,
            "report_milestone",
            json!({"kind": "plan", "from_session": "s-p", "plan": {
                "goal": "g", "design_md": "d", "tasks": [{"id": "t1", "title": "x"}],
                "acceptance": ["a"], "test_plan": ["t"]
            }}),
        );
        assert_eq!(r["isError"], false, "{r}");
        assert!(matches!(
            &s.transport.calls[..],
            [DaemonCommand::SubmitArtifact {
                artifact: ArtifactPayload::Plan(_),
                ..
            }]
        ));
    }

    #[test]
    fn start_pipeline_parses_then_creates() {
        let mut queue: VecDeque<Value> = VecDeque::from(vec![
            json!({"playbook": "debug", "playbook_explicit": false, "goal": "500 on login",
                   "bindings": {}, "resolved": {"triage": {"agent": "codex"}, "deep": {"agent": "claude"}},
                   "warnings": []}),
            json!({"id": "P-1", "status": "awaiting_binding_confirm"}),
        ]);
        let mut s = server(Box::new(move |_| {
            Ok(queue.pop_front().unwrap_or(json!({})))
        }));
        let r = call_tool(
            &mut s,
            "start_pipeline",
            json!({"goal": "500 on login", "utterance": "查错 登录 500，快筛用 codex",
                   "project_root": "/repo"}),
        );
        assert_eq!(r["isError"], false, "{r}");
        assert_eq!(r["structuredContent"]["needs_confirmation"], true);
        assert_eq!(r["structuredContent"]["pipeline"]["id"], "P-1");
        match &s.transport.calls[..] {
            [DaemonCommand::ParseUtterance {
                text,
                playbook,
                project,
            }, DaemonCommand::CreatePipeline { req }] => {
                assert_eq!(text, "查错 登录 500，快筛用 codex");
                assert_eq!(*playbook, None);
                assert_eq!(project.as_deref(), Some("/repo"));
                assert_eq!(req.playbook, PlaybookKind::Debug);
                assert_eq!(req.goal, "500 on login");
                assert_eq!(req.project_root, "/repo");
                assert_eq!(req.source.via, Via::Mcp);
                assert_eq!(
                    req.bindings[&StageKind::Deep].agent,
                    Some(AgentKind::Claude)
                );
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn start_pipeline_explicit_bindings_override_parsed() {
        let mut s = server(Box::new(|cmd| match cmd {
            DaemonCommand::ParseUtterance { .. } => Ok(json!({
                "playbook": "feature", "resolved": {"plan": {"agent": "claude"}}
            })),
            _ => Ok(json!({"id": "P-2"})),
        }));
        let r = call_tool(
            &mut s,
            "start_pipeline",
            json!({"goal": "add button", "playbook": "feature", "project_root": "/repo",
                   "bindings": {"implement": "codex:gpt-5@high", "test_review": "agy /swarm"}}),
        );
        assert_eq!(r["isError"], false, "{r}");
        let DaemonCommand::CreatePipeline { req } = &s.transport.calls[1] else {
            panic!("expected CreatePipeline");
        };
        assert_eq!(req.bindings.len(), 2);
        assert!(!req.bindings.contains_key(&StageKind::Plan));
        assert_eq!(
            req.bindings[&StageKind::Implement].model.as_deref(),
            Some("gpt-5")
        );
        assert_eq!(req.source.utterance.as_deref(), Some("add button"));
    }

    #[test]
    fn spawn_session_forwards_all_args_and_returns_structured_json() {
        let mut s = server(Box::new(|cmd| match cmd {
            DaemonCommand::SpawnSession { .. } => Ok(json!({
                "session_id": "tmux-%52",
                "pane_id": "%52",
                "tmux_target": "agent-session:1.0",
                "tmux_label": "agent-session-codex-audit",
                "agent": "codex",
                "model": "gpt-5",
                "effort": "xhigh",
                "cwd": "/Users/wujie/Work/workflow"
            })),
            _ => Ok(json!({})),
        }));
        let r = call_tool(
            &mut s,
            "spawn_session",
            json!({
                "agent": "codex",
                "model": "gpt-5",
                "effort": "xhigh",
                "project_root": "/Users/wujie/Work/workflow",
                "tmux_session": "agent-session",
                "name": "codex-audit",
                "prompt": "starfane: read_inbox",
                "from_session": "s-caller"
            }),
        );
        assert_eq!(r["isError"], false, "{r}");
        assert_eq!(r["structuredContent"]["session_id"], "tmux-%52");
        assert_eq!(r["structuredContent"]["pane_id"], "%52");
        assert_eq!(r["structuredContent"]["tmux_target"], "agent-session:1.0");
        assert_eq!(
            r["structuredContent"]["tmux_label"],
            "agent-session-codex-audit"
        );
        assert_eq!(r["structuredContent"]["agent"], "codex");
        assert_eq!(r["structuredContent"]["model"], "gpt-5");
        assert_eq!(r["structuredContent"]["effort"], "xhigh");
        assert_eq!(r["structuredContent"]["cwd"], "/Users/wujie/Work/workflow");

        match &s.transport.calls[..] {
            [DaemonCommand::ListHosts {
                include_policies: true,
                include_syncs: true,
            }, DaemonCommand::SpawnSession {
                agent,
                host_id: _,
                model,
                effort,
                service_tier: _,
                project_root,
                tmux_session,
                name,
                prompt,
                from_session,
            }] => {
                assert_eq!(*agent, AgentKind::Codex);
                assert_eq!(model.as_deref(), Some("gpt-5"));
                assert_eq!(*effort, Some(Effort::Xhigh));
                assert_eq!(project_root.as_deref(), Some("/Users/wujie/Work/workflow"));
                assert_eq!(tmux_session.as_deref(), Some("agent-session"));
                assert_eq!(name.as_deref(), Some("codex-audit"));
                assert_eq!(prompt.as_deref(), Some("starfane: read_inbox"));
                assert_eq!(from_session.as_ref().map(|x| x.as_str()), Some("s-caller"));
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn spawn_session_defaults_project_root_to_caller_cwd_or_none() {
        // 1. CallerEnv has cwd -> defaults project_root to caller's cwd.
        let mut s = server(default_responder());
        let r = call_tool(&mut s, "spawn_session", json!({"agent": "agy"}));
        assert_eq!(r["isError"], false, "{r}");
        assert!(matches!(
            &s.transport.calls[..],
            [DaemonCommand::ListHosts { .. }, DaemonCommand::SpawnSession {
                agent: AgentKind::Agy,
                project_root: Some(p),
                ..
            }] if p == "/tmp/proj"
        ));

        // 2. CallerEnv has no cwd -> sends project_root: None (daemon falls back to ~/.agent_session).
        let mut s_no_cwd = McpServer::new(
            AgentKind::Claude,
            CallerEnv::default(),
            StubTransport {
                calls: Vec::new(),
                responder: default_responder(),
            },
        );
        let r2 = call_tool(&mut s_no_cwd, "spawn_session", json!({"agent": "claude"}));
        assert_eq!(r2["isError"], false, "{r2}");
        // 3. Remote `host_id` must NOT leak local `CallerEnv.cwd` when `project_root` is omitted,
        //    whereas `"local"` still defaults to `CallerEnv.cwd` and explicit `project_root` passes through.
        let mut s_remote = server(default_responder());
        let r3 = call_tool(
            &mut s_remote,
            "spawn_session",
            json!({"agent": "claude", "host_id": "remote-gpu"}),
        );
        assert_eq!(r3["isError"], false, "{r3}");
        assert!(matches!(
            &s_remote.transport.calls[..],
            [DaemonCommand::ListHosts { .. }, DaemonCommand::SpawnSession {
                agent: AgentKind::Claude,
                host_id: Some(h),
                project_root: None,
                ..
            }] if h.as_str() == "remote-gpu"
        ));

        let mut s_remote_explicit = server(default_responder());
        let r4 = call_tool(
            &mut s_remote_explicit,
            "spawn_session",
            json!({"agent": "codex", "host_id": "remote-gpu", "project_root": "~/repo"}),
        );
        assert_eq!(r4["isError"], false, "{r4}");
        assert!(matches!(
            &s_remote_explicit.transport.calls[..],
            [DaemonCommand::ListHosts { .. }, DaemonCommand::SpawnSession {
                agent: AgentKind::Codex,
                host_id: Some(h),
                project_root: Some(p),
                ..
            }] if h.as_str() == "remote-gpu" && p == "~/repo"
        ));

        let mut s_explicit_local = server(default_responder());
        let r5 = call_tool(
            &mut s_explicit_local,
            "spawn_session",
            json!({"agent": "agy", "host_id": "local"}),
        );
        assert_eq!(r5["isError"], false, "{r5}");
        assert!(matches!(
            &s_explicit_local.transport.calls[..],
            [DaemonCommand::ListHosts { .. }, DaemonCommand::SpawnSession {
                agent: AgentKind::Agy,
                host_id: Some(h),
                project_root: Some(p),
                ..
            }] if h.as_str() == "local" && p == "/tmp/proj"
        ));

        // 4. Omitted `host_id` when `[agents.<agent>].default_host` is remote MUST treat target as
        //    remote BEFORE falling back to `CallerEnv.cwd` (never leak local `/tmp/proj` onto remote).
        let mut s_policy_remote = McpServer::new(
            AgentKind::Codex,
            CallerEnv {
                cwd: Some("/tmp/local-only".into()),
                ..CallerEnv::default()
            },
            StubTransport {
                calls: Vec::new(),
                responder: Box::new(|cmd| match cmd {
                    DaemonCommand::ListHosts { .. } => Ok(json!({
                        "hosts": [],
                        "agent_policies": {
                            "codex": {
                                "default_host": "mac-xiling",
                                "allowed_hosts": ["mac-xiling"]
                            }
                        },
                        "syncs": []
                    })),
                    DaemonCommand::SpawnSession { .. } => Ok(json!({"session_id": "mx-1"})),
                    _ => Ok(json!({})),
                }),
            },
        );
        let r6 = call_tool(
            &mut s_policy_remote,
            "spawn_session",
            json!({"agent": "codex"}),
        );
        assert_eq!(r6["isError"], false, "{r6}");
        assert!(matches!(
            &s_policy_remote.transport.calls[..],
            [
                DaemonCommand::ListHosts { .. },
                DaemonCommand::SpawnSession {
                    agent: AgentKind::Codex,
                    host_id: None,
                    project_root: None,
                    ..
                }
            ]
        ));
    }

    #[test]
    fn resolve_identity_forwards_pid_chain_when_pane_env_is_stripped() {
        let mut s = McpServer::new(
            AgentKind::Codex,
            CallerEnv {
                cwd: Some("/tmp/shared".into()),
                pane: None,
                bind_token: None,
                pid_chain: vec![55000, 28301, 8403],
                host_id: None,
                session_hint: None,
            },
            StubTransport {
                calls: Vec::new(),
                responder: Box::new(|cmd| match cmd {
                    DaemonCommand::ResolveIdentity { .. } => {
                        Ok(json!({"status": "resolved", "session_id": "s-pid", "via": "pid_tree"}))
                    }
                    DaemonCommand::ReadInbox { .. } => Ok(json!([])),
                    _ => Ok(json!({})),
                }),
            },
        );
        let r = call_tool(&mut s, "read_inbox", json!({}));
        assert_eq!(r["isError"], false, "{r}");
        match &s.transport.calls[0] {
            DaemonCommand::ResolveIdentity {
                agent,
                pane,
                pid_chain,
                ..
            } => {
                assert_eq!(*agent, AgentKind::Codex);
                assert_eq!(*pane, None);
                assert_eq!(pid_chain, &vec![55000, 28301, 8403]);
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn git_root_walks_up() {
        let dir = std::env::temp_dir().join(format!("starfane-mcp-git-{}", std::process::id()));
        let nested = dir.join("a/b");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        assert_eq!(git_root_of(&nested), dir);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn memory_tools_validate_and_forward_to_daemon() {
        let mut s = McpServer::new(
            AgentKind::Agy,
            CallerEnv {
                cwd: Some("/Users/someone/Work/workflow".into()),
                pane: None,
                bind_token: None,
                pid_chain: Vec::new(),
                host_id: None,
                session_hint: None,
            },
            StubTransport {
                calls: Vec::new(),
                responder: Box::new(|_| Ok(json!({ "ok": true }))),
            },
        );

        assert_eq!(
            call_tool(&mut s, "memory_save", json!({ "title": "x" }))["isError"],
            true
        );
        assert_eq!(
            call_tool(
                &mut s,
                "memory_search",
                json!({ "scope": "invalid", "query": "a" })
            )["isError"],
            true
        );
        assert_eq!(
            call_tool(&mut s, "memory_search", json!({ "limit": 99 }))["isError"],
            true
        );

        let save = call_tool(
            &mut s,
            "memory_save",
            json!({
                "title": "Build rule",
                "content": "Use remote-build.sh verify",
                "tags": ["build", "mac-xiling"],
                "pinned": true
            }),
        );
        assert_eq!(save["isError"], false, "{save}");
        assert!(matches!(
            s.transport.calls.last(),
            Some(DaemonCommand::MemorySave {
                title,
                project: Some(proj),
                source_agent: Some(AgentKind::Agy),
                pinned: true,
                ..
            }) if title == "Build rule" && proj == "workflow"
        ));

        let search = call_tool(&mut s, "memory_search", json!({ "query": "飞书" }));
        assert_eq!(search["isError"], false, "{search}");
        assert!(matches!(
            s.transport.calls.last(),
            Some(DaemonCommand::MemorySearch {
                query: Some(q),
                project: None,
                ..
            }) if q == "飞书"
        ));

        let search_cur = call_tool(
            &mut s,
            "memory_search",
            json!({ "query": "飞书", "project": "current" }),
        );
        assert_eq!(search_cur["isError"], false, "{search_cur}");
        assert!(matches!(
            s.transport.calls.last(),
            Some(DaemonCommand::MemorySearch {
                query: Some(q),
                project: Some(proj),
                ..
            }) if q == "飞书" && proj == "workflow"
        ));

        let upd = call_tool(
            &mut s,
            "memory_update",
            json!({ "id": "mem-1", "pinned": false }),
        );
        assert_eq!(upd["isError"], false, "{upd}");

        let fgt = call_tool(
            &mut s,
            "memory_forget",
            json!({ "id": "mem-1", "hard_delete": false }),
        );
        assert_eq!(fgt["isError"], false, "{fgt}");
    }

    fn remote_test_session(
        id: &str,
        host: &str,
        agent: AgentKind,
        state: SessionState,
    ) -> SessionRecord {
        serde_json::from_value(json!({
            "session_id": id,
            "host_id": host,
            "agent": agent,
            "state": state,
        }))
        .unwrap()
    }

    #[test]
    fn remote_host_caller_prefers_single_working_session() {
        let mut s = McpServer::new(
            AgentKind::Agy,
            CallerEnv {
                host_id: Some(HostId::new("mac-xiling")),
                ..CallerEnv::default()
            },
            StubTransport {
                calls: Vec::new(),
                responder: Box::new(|cmd| match cmd {
                    DaemonCommand::ListSessions { .. } => Ok(json!([
                        remote_test_session(
                            "local-w",
                            "local",
                            AgentKind::Agy,
                            SessionState::Working
                        ),
                        remote_test_session(
                            "mx-idle",
                            "mac-xiling",
                            AgentKind::Agy,
                            SessionState::Idle
                        ),
                        remote_test_session(
                            "mx-work",
                            "mac-xiling",
                            AgentKind::Agy,
                            SessionState::Working
                        ),
                    ])),
                    DaemonCommand::ReadInbox { .. } => Ok(json!([])),
                    _ => Ok(json!({})),
                }),
            },
        );
        let r = call_tool(&mut s, "read_inbox", json!({}));
        assert_eq!(r["isError"], false, "{r}");
        assert!(matches!(
            s.transport.calls.last(),
            Some(DaemonCommand::ReadInbox { session_id, .. }) if session_id.as_str() == "mx-work"
        ));
    }

    #[test]
    fn remote_host_caller_lists_host_candidates_when_ambiguous() {
        let mut s = McpServer::new(
            AgentKind::Agy,
            CallerEnv {
                host_id: Some(HostId::new("mac-xiling")),
                ..CallerEnv::default()
            },
            StubTransport {
                calls: Vec::new(),
                responder: Box::new(|cmd| match cmd {
                    DaemonCommand::ListSessions { .. } => Ok(json!([
                        remote_test_session("local-1", "local", AgentKind::Agy, SessionState::Idle),
                        remote_test_session(
                            "mx-1",
                            "mac-xiling",
                            AgentKind::Agy,
                            SessionState::Idle
                        ),
                        remote_test_session(
                            "mx-2",
                            "mac-xiling",
                            AgentKind::Agy,
                            SessionState::Idle
                        ),
                    ])),
                    _ => Ok(json!({})),
                }),
            },
        );
        let r = call_tool(&mut s, "read_inbox", json!({}));
        assert_eq!(r["isError"], true, "{r}");
        let text = r["content"][0]["text"].as_str().unwrap_or("");
        assert!(text.contains("mac-xiling"), "{text}");
        assert!(text.contains("mx-1") && text.contains("mx-2"), "{text}");
        assert!(!text.contains("local-1"), "{text}");
    }

    #[test]
    fn spawn_session_reuse_idle_returns_existing_matching_session() {
        let mut s = McpServer::new(
            AgentKind::Codex,
            CallerEnv {
                cwd: Some("/tmp/proj".into()),
                pane: Some(PaneId::new("%1")),
                ..CallerEnv::default()
            },
            StubTransport {
                calls: Vec::new(),
                responder: Box::new(|cmd| match cmd {
                    DaemonCommand::ListHosts { .. } => Ok(json!({
                        "hosts": [],
                        "agent_policies": {},
                        "syncs": []
                    })),
                    DaemonCommand::ListSessions { .. } => Ok(json!([
                        {
                            "session_id": "idle-agy",
                            "agent": "agy",
                            "host_id": "mac-xiling",
                            "pane": "mac-xiling:%9",
                            "state": "idle",
                            "model": "gemini-2.5-pro",
                            "effort": "high",
                            "cwd": "/Users/xiling/Work/app",
                            "last_event_ms": 9000
                        }
                    ])),
                    DaemonCommand::SpawnSession { .. } => {
                        panic!("SpawnSession must not run when reuse_idle finds a match")
                    }
                    _ => Ok(json!({})),
                }),
            },
        );
        let r = call_tool(
            &mut s,
            "spawn_session",
            json!({
                "agent": "agy",
                "host_id": "mac-xiling",
                "model": "gemini-2.5",
                "effort": "high",
                "project_root": "app",
                "reuse_idle": true,
                "from_session": "caller-1"
            }),
        );
        assert_eq!(r["isError"], false, "{r}");
        let parsed: Value =
            serde_json::from_str(r["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(parsed["reused"], true);
        assert_eq!(parsed["session_id"], "idle-agy");
        assert!(matches!(
            s.transport.calls.as_slice(),
            [
                DaemonCommand::ListHosts { .. },
                DaemonCommand::ListSessions { .. }
            ]
        ));

        // Disallowed host must still be rejected on `reuse_idle=true` even when an idle session exists.
        let mut s_blocked = McpServer::new(
            AgentKind::Codex,
            CallerEnv::default(),
            StubTransport {
                calls: Vec::new(),
                responder: Box::new(|cmd| match cmd {
                    DaemonCommand::ListHosts { .. } => Ok(json!({
                        "hosts": [],
                        "agent_policies": {
                            "agy": {
                                "allowed_hosts": ["local"]
                            }
                        },
                        "syncs": []
                    })),
                    _ => panic!("ListSessions/SpawnSession must not run for disallowed host"),
                }),
            },
        );
        let r_blocked = call_tool(
            &mut s_blocked,
            "spawn_session",
            json!({
                "agent": "agy",
                "host_id": "mac-xiling",
                "reuse_idle": true
            }),
        );
        assert_eq!(r_blocked["isError"], true, "{r_blocked}");
        assert!(
            r_blocked["content"][0]["text"]
                .as_str()
                .unwrap_or("")
                .contains("allowed_hosts"),
            "{r_blocked}"
        );
    }

    #[test]
    fn new_tools_jsonrpc_and_core_integration() {
        let dir = std::env::temp_dir().join(format!(
            "starfane-mcp-tools-core-{}-{}",
            std::process::id(),
            starfane_proto::id::now_ms()
        ));
        let repo_dir = dir.join("repo");
        std::fs::create_dir_all(repo_dir.join(".git")).unwrap();
        std::fs::create_dir_all(repo_dir.join(".ssh")).unwrap();
        std::fs::write(repo_dir.join(".gitignore"), ".ssh/\n").unwrap();
        std::fs::write(repo_dir.join(".ssh/id_ed25519"), "SECRET_KEY\n").unwrap();
        std::fs::write(
            repo_dir.join("lib.rs"),
            "pub fn alpha() {}\npub fn beta() {}\n",
        )
        .unwrap();
        let git_ok = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(args)
                .current_dir(&repo_dir)
                .output()
                .unwrap();
            assert!(out.status.success(), "{args:?}: {:?}", out);
        };
        git_ok(&["init"]);
        git_ok(&["config", "user.email", "test@example.com"]);
        git_ok(&["config", "user.name", "Tester"]);
        git_ok(&["add", ".gitignore", "lib.rs"]);
        git_ok(&["commit", "-m", "init"]);
        std::fs::write(
            repo_dir.join("lib.rs"),
            "pub fn alpha() {}\npub fn beta() {}\npub fn gamma() {}\n",
        )
        .unwrap();

        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut cfg = crate::config::StarfaneConfig::default();
        cfg.paths.tmux = "/usr/bin/false".into();
        cfg.paths.agy = "/usr/bin/false".into();
        cfg.zellij.enabled = false;
        let core = crate::core::Core::new(&crate::DaemonConfig {
            state_dir: dir.join("state"),
            socket: dir.join("state/starfaned.sock"),
            config: cfg,
            web_dir: None,
            foreground: true,
        })
        .unwrap();
        {
            let mut st = core.inner.state.lock().unwrap();
            let sess: SessionRecord = serde_json::from_value(json!({
                "session_id": "s-mcp-local",
                "agent": "codex",
                "state": "idle",
                "cwd": repo_dir.display().to_string(),
                "git_root": repo_dir.display().to_string(),
            }))
            .unwrap();
            st.sessions.insert(SessionId::new("s-mcp-local"), sess);
        }

        // Verify CoreTransport (no CallerEnv identity needed — B.9 caller-free queries).
        let mut srv = McpServer::new(
            AgentKind::Claude,
            CallerEnv::default(),
            CoreTransport::new(core.clone(), rt.handle().clone()),
        );
        let call_live = |srv: &mut McpServer<CoreTransport>, name: &str, args: Value| -> Value {
            let req = json!({"jsonrpc":"2.0","id":11,"method":"tools/call","params":{"name":name,"arguments":args}});
            let resp = srv.handle_line(&req.to_string()).unwrap();
            resp["result"].clone()
        };

        // 1. list_hosts
        let r_hosts = call_live(&mut srv, "list_hosts", json!({}));
        assert_eq!(r_hosts["isError"], false, "{r_hosts}");
        assert!(
            r_hosts["structuredContent"]["hosts"]
                .as_array()
                .unwrap()
                .iter()
                .any(|h| h["id"] == "local"),
            "{r_hosts}"
        );

        // 2. session_files grep
        let r_grep = call_live(
            &mut srv,
            "session_files",
            json!({ "session_id": "s-mcp-local", "grep": "pub fn gamma" }),
        );
        assert_eq!(r_grep["isError"], false, "{r_grep}");
        assert_eq!(r_grep["structuredContent"]["matches"][0]["path"], "lib.rs");
        assert_eq!(r_grep["structuredContent"]["matches"][0]["line"], 3);

        // 3. read_session_file rejects `.ssh` sensitive path
        let r_ssh = call_live(
            &mut srv,
            "read_session_file",
            json!({ "session_id": "s-mcp-local", "path": ".ssh/id_ed25519" }),
        );
        assert_eq!(r_ssh["isError"], true, "{r_ssh}");

        // 4. session_git_diff with stat_only=true omits hunks
        let r_diff = call_live(
            &mut srv,
            "session_git_diff",
            json!({ "session_id": "s-mcp-local", "stat_only": true }),
        );
        assert_eq!(r_diff["isError"], false, "{r_diff}");
        assert_eq!(r_diff["structuredContent"]["summary"]["files_changed"], 1);
        assert_eq!(r_diff["structuredContent"]["files"][0]["path"], "lib.rs");
        assert!(
            r_diff["structuredContent"]["files"][0]["hunks"]
                .as_array()
                .unwrap()
                .is_empty(),
            "{r_diff}"
        );

        // Verify idempotency classification and SERVER_INSTRUCTIONS hygiene.
        assert!(is_idempotent_read(&DaemonCommand::ListHosts {
            include_policies: true,
            include_syncs: true,
        }));
        assert!(is_idempotent_read(&DaemonCommand::SessionFiles {
            session_id: SessionId::new("s1"),
            query: None,
            grep: None,
            regex: false,
            path_prefix: None,
            limit: None,
        }));
        assert!(is_idempotent_read(&DaemonCommand::ReadSessionFile {
            session_id: SessionId::new("s1"),
            path: "a".into(),
            line_start: None,
            line_end: None,
            max_bytes: None,
        }));
        assert!(is_idempotent_read(&DaemonCommand::SessionGitDiff {
            session_id: SessionId::new("s1"),
            file: None,
            context: None,
            stat_only: true,
        }));
        let lower_instr = SERVER_INSTRUCTIONS.to_ascii_lowercase();
        assert!(!lower_instr.contains("carbon"));
        assert!(!lower_instr.contains("neon"));
        assert!(!lower_instr.contains("gpt-6.2-astra"));
        assert!(SERVER_INSTRUCTIONS.contains("list_hosts"));
        assert!(SERVER_INSTRUCTIONS.contains("session_files"));
        assert!(SERVER_INSTRUCTIONS.contains("read_session_file"));
        assert!(SERVER_INSTRUCTIONS.contains("session_git_diff"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn spawn_session_reuse_idle_effort_and_sync_mapping() {
        // 1. `effort` mismatch must NOT reuse idle session; matching `effort` DOES reuse.
        let mk_effort_server = || {
            McpServer::new(
                AgentKind::Codex,
                CallerEnv::default(),
                StubTransport {
                    calls: Vec::new(),
                    responder: Box::new(|cmd| match cmd {
                        DaemonCommand::ListHosts { .. } => Ok(json!({
                            "hosts": [{
                                "id": "local",
                                "display_name": "Local",
                                "kind": "local",
                                "status": "online",
                                "known_projects": ["/Users/alice/Work/app"]
                            }],
                            "agent_policies": {},
                            "syncs": []
                        })),
                        DaemonCommand::ListSessions { .. } => Ok(json!([{
                            "session_id": "s-low",
                            "agent": "codex",
                            "host_id": "local",
                            "pane": "%5",
                            "state": "idle",
                            "effort": "low",
                            "cwd": "/Users/alice/Work/app",
                            "last_event_ms": 5000
                        }])),
                        DaemonCommand::SpawnSession { .. } => {
                            Ok(json!({ "session_id": "s-new-high" }))
                        }
                        _ => Ok(json!({})),
                    }),
                },
            )
        };

        let mut s_miss = mk_effort_server();
        let r_miss = call_tool(
            &mut s_miss,
            "spawn_session",
            json!({ "agent": "codex", "effort": "high", "reuse_idle": true }),
        );
        assert_eq!(r_miss["isError"], false, "{r_miss}");
        assert_eq!(r_miss["structuredContent"]["session_id"], "s-new-high");
        assert!(matches!(
            s_miss.transport.calls.last(),
            Some(DaemonCommand::SpawnSession { .. })
        ));

        let mut s_hit = mk_effort_server();
        let r_hit = call_tool(
            &mut s_hit,
            "spawn_session",
            json!({ "agent": "codex", "effort": "low", "reuse_idle": true }),
        );
        assert_eq!(r_hit["isError"], false, "{r_hit}");
        let hit_parsed: Value =
            serde_json::from_str(r_hit["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(hit_parsed["reused"], true);
        assert_eq!(hit_parsed["session_id"], "s-low");

        // 2. Active sync maps BOTH explicit `project_root` and omitted `CallerEnv.cwd` (`local_path -> remote_path + rel_subpath`).
        let mk_sync_server = |cwd: Option<&str>| {
            McpServer::new(
                AgentKind::Claude,
                CallerEnv {
                    cwd: cwd.map(str::to_string),
                    ..CallerEnv::default()
                },
                StubTransport {
                    calls: Vec::new(),
                    responder: Box::new(|cmd| match cmd {
                        DaemonCommand::ListHosts { .. } => Ok(json!({
                            "hosts": [{
                                "id": "gpu-box",
                                "display_name": "GPU Box",
                                "kind": "ssh",
                                "status": "online",
                                "known_projects": ["/srv/work/workflow", "/srv/work/other"]
                            }],
                            "agent_policies": {},
                            "syncs": [{
                                "id": "sync-wf",
                                "session_id": "gpu-box:s1",
                                "host_id": "gpu-box",
                                "local_path": "/Users/alice/Work/workflow",
                                "remote_path": "/srv/work/workflow",
                                "paused_by_suspend": false
                            }]
                        })),
                        DaemonCommand::SpawnSession { project_root, .. } => {
                            Ok(json!({ "session_id": "gpu-box:new", "cwd": project_root }))
                        }
                        _ => Ok(json!({})),
                    }),
                },
            )
        };

        let mut s_cwd_map = mk_sync_server(Some("/Users/alice/Work/workflow/crates/daemon"));
        let r_cwd = call_tool(
            &mut s_cwd_map,
            "spawn_session",
            json!({ "agent": "claude", "host_id": "gpu-box" }),
        );
        assert_eq!(r_cwd["isError"], false, "{r_cwd}");
        assert!(matches!(
            s_cwd_map.transport.calls.last(),
            Some(DaemonCommand::SpawnSession {
                project_root: Some(p),
                ..
            }) if p == "/srv/work/workflow/crates/daemon"
        ));

        let mut s_explicit_map = mk_sync_server(None);
        let r_exp = call_tool(
            &mut s_explicit_map,
            "spawn_session",
            json!({
                "agent": "claude",
                "host_id": "gpu-box",
                "project_root": "/Users/alice/Work/workflow"
            }),
        );
        assert_eq!(r_exp["isError"], false, "{r_exp}");
        assert!(matches!(
            s_explicit_map.transport.calls.last(),
            Some(DaemonCommand::SpawnSession {
                project_root: Some(p),
                ..
            }) if p == "/srv/work/workflow"
        ));

        // 3. Unmapped local `/Users/...` path targeting a remote host suggests matching `known_host_projects` basename.
        let mut s_unmapped = mk_sync_server(None);
        let r_unmapped = call_tool(
            &mut s_unmapped,
            "spawn_session",
            json!({
                "agent": "claude",
                "host_id": "gpu-box",
                "project_root": "/Users/alice/Projects/other"
            }),
        );
        assert_eq!(r_unmapped["isError"], true, "{r_unmapped}");
        let err_txt = r_unmapped["content"][0]["text"].as_str().unwrap_or("");
        assert!(err_txt.contains("/srv/work/other"), "{err_txt}");

        // 4. Omitting `project_root` on local or remote `spawn_session(reuse_idle=true)` must NEVER
        // hijack an unrelated project's idle human session (`chatgpt-register` vs `modelscope`).
        let mut s_no_hijack = McpServer::new(
            AgentKind::Agy,
            CallerEnv {
                cwd: Some("/Users/alice/Work/modelscope".into()),
                ..CallerEnv::default()
            },
            StubTransport {
                calls: Vec::new(),
                responder: Box::new(|cmd| match cmd {
                    DaemonCommand::ListHosts { .. } => Ok(json!({
                        "hosts": [{
                            "id": "local",
                            "display_name": "Local",
                            "kind": "local",
                            "status": "online",
                            "known_projects": [
                                "/Users/alice/Work/chatgpt-register",
                                "/Users/alice/Work/modelscope"
                            ]
                        }],
                        "agent_policies": {},
                        "syncs": []
                    })),
                    DaemonCommand::ListSessions { .. } => Ok(json!([{
                        "session_id": "tmux-%26",
                        "agent": "agy",
                        "host_id": "local",
                        "pane": "%26",
                        "tmux_target": "codex:2.0",
                        "state": "idle",
                        "model": "gemini-4-carbon-high",
                        "effort": "high",
                        "cwd": "/Users/alice/Work/modelscope",
                        "git_root": "/Users/alice/Work/modelscope",
                        "last_event_ms": 9000
                    }])),
                    DaemonCommand::SpawnSession { project_root, .. } => {
                        Ok(json!({ "session_id": "tmux-%78", "cwd": project_root }))
                    }
                    _ => Ok(json!({})),
                }),
            },
        );
        let r_no_hijack = call_tool(
            &mut s_no_hijack,
            "spawn_session",
            json!({
                "agent": "agy",
                "model": "gemini-4-carbon-high",
                "effort": "high",
                "reuse_idle": true
            }),
        );
        assert_eq!(r_no_hijack["isError"], false, "{r_no_hijack}");
        assert_eq!(r_no_hijack["structuredContent"]["session_id"], "tmux-%78");
        assert!(matches!(
            s_no_hijack.transport.calls.last(),
            Some(DaemonCommand::SpawnSession {
                project_root: Some(p),
                ..
            }) if p == "/Users/alice/Work/modelscope"
        ));
    }
}
