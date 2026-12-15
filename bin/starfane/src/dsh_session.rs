//! Interactive tmux terminal ACP bridge for DeepSeek Harness (`starfane dsh-session`).
//!
//! Spawns `dsh --profile acp` over JSON-RPC stdio, mounts `starfane mcp --agent dsh` natively
//! into the ACP session, drives multi-turn prompts with clean streaming output & `Ctrl+C`
//! cancellation, and forwards structured lifecycle events through `starfane_emit`.

use clap::Args;
use serde_json::{json, Value};
use starfane_adapters::doctor::DEFAULT_MACOS_DSH_CLI;
use starfane_proto::{truncate_chars, AgentKind, Effort};
use std::collections::HashMap;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{mpsc, oneshot};

#[derive(Debug, Clone, Args)]
pub struct DshSessionArgs {
    /// Working directory for the DeepSeek Harness session.
    #[arg(long)]
    pub cwd: Option<PathBuf>,
    /// Resume an existing persisted DeepSeek Harness session ID.
    #[arg(long)]
    pub resume: Option<String>,
    /// Model identifier (e.g. deepseek-v4-pro, deepseek-flash, deepseek-v4-flash).
    #[arg(long)]
    pub model: Option<String>,
    /// Reasoning effort (off | low | high | max; also accepts medium | xhigh | ultra).
    #[arg(long)]
    pub effort: Option<String>,
    /// Optional session label shown in the banner.
    #[arg(long)]
    pub name: Option<String>,
    /// Explicit path or name of the `dsh` launcher executable.
    #[arg(long)]
    pub bin: Option<String>,
    /// Permission preset for `dsh --profile acp` (`read-only` | `workspace-write` | `danger-full-access`).
    #[arg(long = "permission-mode", value_name = "MODE")]
    pub permission_mode: Option<String>,
    /// Automatically allow ACP tool/command permission prompts without blocking.
    #[arg(long = "dangerously-skip-permissions", alias = "auto-approve")]
    pub bypass_permissions: bool,
    /// Optional initial prompt submitted immediately once the ACP session opens.
    #[arg(short = 'i', long = "prompt")]
    pub initial_prompt: Option<String>,
}

/// Resolve the `dsh` launcher binary from explicit override, `PATH`, or macOS app bundle.
pub fn resolve_dsh_binary(explicit: Option<&str>) -> Result<PathBuf, String> {
    if let Some(raw) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
        let p = PathBuf::from(raw);
        if p.is_absolute() || raw.contains('/') {
            if is_exec_file(&p) {
                return Ok(p);
            }
            return Err(format!("dsh binary not executable: {}", p.display()));
        }
        if let Some(found) = search_in_path(raw) {
            return Ok(found);
        }
        if raw != "dsh" {
            return Err(format!("dsh binary `{raw}` not found on PATH"));
        }
    }

    if let Some(found) = search_in_path("dsh") {
        return Ok(found);
    }

    let mac_bundle = PathBuf::from(DEFAULT_MACOS_DSH_CLI);
    if is_exec_file(&mac_bundle) {
        return Ok(mac_bundle);
    }

    Err(format!(
        "DeepSeek Harness CLI (`dsh`) not found on PATH or at `{DEFAULT_MACOS_DSH_CLI}`"
    ))
}

fn search_in_path(name: &str) -> Option<PathBuf> {
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default();
    if let Ok(home) = std::env::var("HOME") {
        let h = PathBuf::from(home);
        dirs.push(h.join(".local/bin"));
        dirs.push(h.join(".npm-global/bin"));
    }
    dirs.push(PathBuf::from("/opt/homebrew/bin"));
    dirs.push(PathBuf::from("/usr/local/bin"));
    dirs.into_iter()
        .map(|d| d.join(name))
        .find(|p| is_exec_file(p))
}

fn is_exec_file(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path)
            .map(|m| m.is_file() && (m.permissions().mode() & 0o111 != 0))
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        path.is_file()
    }
}

/// Encode a canonical workspace path to `~/.dsh/sessions/<slug>` directory format (`--Users-...--`).
pub fn encode_dsh_workspace_slug(cwd: &Path) -> String {
    let raw = cwd.to_string_lossy();
    let trimmed = raw.trim_end_matches('/');
    let body = trimmed.trim_start_matches('/').replace('/', "-");
    format!("--{body}--")
}

fn dsh_transcript_path(cwd: &Path, session_id: &str) -> Option<String> {
    let home = std::env::var("HOME").ok()?;
    let slug = encode_dsh_workspace_slug(cwd);
    Some(
        PathBuf::from(home)
            .join(".dsh")
            .join("sessions")
            .join(slug)
            .join(session_id)
            .join("session.v4.jsonl.zstd")
            .to_string_lossy()
            .into_owned(),
    )
}

#[derive(Debug, Clone)]
struct AcpModelChoice {
    value: String,
    name: String,
}

fn extract_model_choices(config_options: &[Value]) -> Vec<AcpModelChoice> {
    let mut out = Vec::new();
    let Some(model_cfg) = config_options
        .iter()
        .find(|c| c.get("id").and_then(Value::as_str) == Some("model"))
    else {
        return out;
    };
    let Some(groups) = model_cfg.get("options").and_then(Value::as_array) else {
        return out;
    };
    for grp in groups {
        if let Some(items) = grp.get("options").and_then(Value::as_array) {
            for item in items {
                if let Some(val) = item.get("value").and_then(Value::as_str) {
                    let name = item
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or(val)
                        .to_string();
                    out.push(AcpModelChoice {
                        value: val.to_string(),
                        name,
                    });
                }
            }
        } else if let Some(val) = grp.get("value").and_then(Value::as_str) {
            let name = grp
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or(val)
                .to_string();
            out.push(AcpModelChoice {
                value: val.to_string(),
                name,
            });
        }
    }
    out
}

/// Resolve user/UI model string (`"deepseek-v4-pro"`, `"DeepSeek-V4-Pro"`, or opaque ACP value)
/// to an opaque `configOptions[id=model]` value and display name.
pub fn resolve_model_option(config_options: &[Value], requested: &str) -> Option<(String, String)> {
    let q = requested.trim();
    if q.is_empty() {
        return None;
    }
    let ql = q.to_ascii_lowercase();
    let choices = extract_model_choices(config_options);

    // 1. Exact value match or tuple suffix (`["provider","model_id"]`)
    for ch in &choices {
        if ch.value == q || ch.name.eq_ignore_ascii_case(q) {
            return Some((ch.value.clone(), ch.name.clone()));
        }
        if let Ok(Value::Array(arr)) = serde_json::from_str::<Value>(&ch.value) {
            if arr
                .get(1)
                .and_then(Value::as_str)
                .is_some_and(|m| m.eq_ignore_ascii_case(q))
            {
                return Some((ch.value.clone(), ch.name.clone()));
            }
        }
    }
    // 2. Fuzzy substring match
    for ch in &choices {
        if ch.value.to_ascii_lowercase().contains(&ql) || ch.name.to_ascii_lowercase().contains(&ql)
        {
            return Some((ch.value.clone(), ch.name.clone()));
        }
    }
    None
}

fn current_model_name(config_options: &[Value]) -> Option<String> {
    let model_cfg = config_options
        .iter()
        .find(|c| c.get("id").and_then(Value::as_str) == Some("model"))?;
    let cur_val = model_cfg.get("currentValue").and_then(Value::as_str)?;
    if let Some(choice) = extract_model_choices(config_options)
        .into_iter()
        .find(|c| c.value == cur_val)
    {
        return Some(choice.name);
    }
    if let Ok(Value::Array(arr)) = serde_json::from_str::<Value>(cur_val) {
        if let Some(m) = arr.get(1).and_then(Value::as_str) {
            return Some(m.to_string());
        }
    }
    Some(cur_val.to_string())
}

fn current_effort_name(config_options: &[Value]) -> Option<String> {
    config_options
        .iter()
        .find(|c| c.get("id").and_then(Value::as_str) == Some("reasoning_effort"))
        .and_then(|c| c.get("currentValue"))
        .and_then(Value::as_str)
        .map(str::to_string)
}

fn normalize_dsh_effort(raw: &str) -> Option<&'static str> {
    let t = raw.trim().to_ascii_lowercase();
    if t == "off" || t == "none" {
        return Some("off");
    }
    Effort::parse(&t).map(|e| e.for_agent(AgentKind::Dsh))
}

fn build_mcp_server_entries() -> Vec<Value> {
    let Ok(exe) = std::env::current_exe() else {
        return Vec::new();
    };
    let abs_exe = std::fs::canonicalize(&exe).unwrap_or(exe);
    let mut env_list = Vec::new();
    for key in [
        "TMUX_PANE",
        "TMUX",
        "ZELLIJ_PANE_ID",
        "ZELLIJ_SESSION_NAME",
        "STARFANE_SOCKET",
        "STARFANE_BIND_TOKEN",
    ] {
        if let Ok(val) = std::env::var(key) {
            if !val.trim().is_empty() {
                env_list.push(json!({ "name": key, "value": val }));
            }
        }
    }
    vec![json!({
        "name": "starfane",
        "command": abs_exe.to_string_lossy(),
        "args": ["mcp", "--agent", "dsh"],
        "env": env_list
    })]
}

#[derive(Debug)]
struct EmitContext {
    session_id: String,
    cwd: String,
    transcript_path: Option<String>,
    model: Option<String>,
}

fn emit_worker() -> &'static std::sync::mpsc::Sender<(String, Vec<u8>)> {
    static TX: std::sync::OnceLock<std::sync::mpsc::Sender<(String, Vec<u8>)>> =
        std::sync::OnceLock::new();
    TX.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel::<(String, Vec<u8>)>();
        std::thread::spawn(move || {
            while let Ok((ev_name, bytes)) = rx.recv() {
                let _ = starfane_emit::run_emit(
                    AgentKind::Dsh,
                    Some(ev_name.as_str()),
                    io::Cursor::new(bytes),
                    io::sink(),
                );
            }
        });
        tx
    })
}

fn emit_dsh_event(
    ctx: &EmitContext,
    event_name: &str,
    tool_name: Option<&str>,
    tool_summary: Option<&str>,
    last_message: Option<&str>,
    error: Option<&str>,
) {
    let mut payload = json!({
        "hook_event_name": event_name,
        "session_id": ctx.session_id,
        "cwd": ctx.cwd,
    });
    if let Some(m) = ctx.model.as_deref().filter(|s| !s.is_empty()) {
        payload["model"] = Value::String(m.to_string());
    }
    if let Some(tp) = ctx.transcript_path.as_deref().filter(|s| !s.is_empty()) {
        payload["transcript_path"] = Value::String(tp.to_string());
    }
    if let Some(tn) = tool_name.filter(|s| !s.is_empty()) {
        payload["tool_name"] = Value::String(tn.to_string());
    }
    if let Some(ts) = tool_summary.filter(|s| !s.is_empty()) {
        payload["tool_summary"] = Value::String(truncate_chars(ts, 200));
    }
    if let Some(lm) = last_message.filter(|s| !s.trim().is_empty()) {
        payload["last_assistant_message"] = Value::String(truncate_chars(lm.trim(), 500));
    }
    if let Some(err) = error.filter(|s| !s.trim().is_empty()) {
        payload["error"] = Value::String(truncate_chars(err.trim(), 300));
    }
    if let Ok(bytes) = serde_json::to_vec(&payload) {
        let _ = emit_worker().send((event_name.to_string(), bytes));
    }
}

struct AcpTransport {
    _child: Child,
    write_tx: mpsc::UnboundedSender<Value>,
    pending: HashMap<u64, oneshot::Sender<Result<Value, String>>>,
    next_id: u64,
    notif_rx: mpsc::UnboundedReceiver<AcpIncoming>,
}

enum AcpIncoming {
    Response {
        id: u64,
        result: Result<Value, String>,
    },
    Notification {
        method: String,
        params: Value,
    },
    Request {
        id: Value,
        method: String,
        params: Value,
    },
    Eof(Option<String>),
}

impl AcpTransport {
    async fn spawn(dsh_bin: &Path, cwd: &Path, permission_mode: &str) -> Result<Self, String> {
        let mut cmd = Command::new(dsh_bin);
        cmd.arg("--profile")
            .arg("acp")
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .env("DSH_PERMISSION_MODE", permission_mode);
        let mut child = cmd.spawn().map_err(|e| {
            format!(
                "failed to launch `{}` --profile acp: {e}",
                dsh_bin.display()
            )
        })?;

        let stdin = child.stdin.take().ok_or("dsh acp stdin unavailable")?;
        let stdout = child.stdout.take().ok_or("dsh acp stdout unavailable")?;
        let stderr = child.stderr.take();

        let (write_tx, mut write_rx) = mpsc::unbounded_channel::<Value>();
        tokio::spawn(async move {
            let mut w: ChildStdin = stdin;
            while let Some(msg) = write_rx.recv().await {
                if let Ok(mut line) = serde_json::to_string(&msg) {
                    line.push('\n');
                    if w.write_all(line.as_bytes()).await.is_err() {
                        break;
                    }
                    let _ = w.flush().await;
                }
            }
        });

        let (notif_tx, notif_rx) = mpsc::unbounded_channel::<AcpIncoming>();
        let notif_tx_out = notif_tx.clone();
        tokio::spawn(async move {
            let mut reader = BufReader::new(stdout).lines();
            loop {
                match reader.next_line().await {
                    Ok(Some(line)) => {
                        let trimmed = line.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
                            continue;
                        };
                        if let Some(method) = val.get("method").and_then(Value::as_str) {
                            if let Some(id) = val.get("id").cloned() {
                                let _ = notif_tx_out.send(AcpIncoming::Request {
                                    id,
                                    method: method.to_string(),
                                    params: val.get("params").cloned().unwrap_or(Value::Null),
                                });
                            } else {
                                let _ = notif_tx_out.send(AcpIncoming::Notification {
                                    method: method.to_string(),
                                    params: val.get("params").cloned().unwrap_or(Value::Null),
                                });
                            }
                        } else if let Some(id) = val.get("id").and_then(Value::as_u64) {
                            let res = if let Some(err) = val.get("error") {
                                let detail = err
                                    .pointer("/data/details")
                                    .and_then(Value::as_str)
                                    .or_else(|| err.get("message").and_then(Value::as_str))
                                    .unwrap_or("unknown ACP error");
                                Err(detail.to_string())
                            } else {
                                Ok(val.get("result").cloned().unwrap_or(Value::Null))
                            };
                            let _ = notif_tx_out.send(AcpIncoming::Response { id, result: res });
                        }
                    }
                    Ok(None) => {
                        let _ = notif_tx_out.send(AcpIncoming::Eof(None));
                        break;
                    }
                    Err(e) => {
                        let _ = notif_tx_out.send(AcpIncoming::Eof(Some(e.to_string())));
                        break;
                    }
                }
            }
        });

        if let Some(se) = stderr {
            tokio::spawn(async move {
                let mut reader = BufReader::new(se).lines();
                while let Ok(Some(line)) = reader.next_line().await {
                    let t = line.trim();
                    if t.is_empty()
                        || t.starts_with('[') && !t.to_ascii_lowercase().contains("error")
                    {
                        continue;
                    }
                    eprintln!("[dsh] {t}");
                }
            });
        }

        Ok(Self {
            _child: child,
            write_tx,
            pending: HashMap::new(),
            next_id: 1,
            notif_rx,
        })
    }

    fn send_notification(&self, method: &str, params: Value) {
        let _ = self.write_tx.send(json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params
        }));
    }

    fn send_reply(&self, id: Value, result: Value) {
        let _ = self.write_tx.send(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": result
        }));
    }

    fn start_request(
        &mut self,
        method: &str,
        params: Value,
    ) -> oneshot::Receiver<Result<Value, String>> {
        let id = self.next_id;
        self.next_id += 1;
        let (tx, rx) = oneshot::channel();
        self.pending.insert(id, tx);
        let _ = self.write_tx.send(json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params
        }));
        rx
    }

    async fn call(&mut self, method: &str, params: Value) -> Result<Value, String> {
        let mut rx = self.start_request(method, params);
        loop {
            tokio::select! {
                res = &mut rx => {
                    return res.map_err(|_| format!("ACP request `{method}` dropped"))?;
                }
                msg = self.notif_rx.recv() => {
                    match msg {
                        Some(AcpIncoming::Response { id, result }) => {
                            if let Some(tx) = self.pending.remove(&id) {
                                let _ = tx.send(result);
                            }
                        }
                        Some(AcpIncoming::Eof(err)) => {
                            return Err(err.unwrap_or_else(|| "dsh ACP process exited unexpectedly".into()));
                        }
                        Some(AcpIncoming::Notification { .. }) | Some(AcpIncoming::Request { .. }) => {}
                        None => return Err("dsh ACP stream closed".into()),
                    }
                }
            }
        }
    }
}

fn summarize_tool_raw_input(raw: Option<&Value>) -> String {
    let Some(v) = raw else {
        return String::new();
    };
    if let Some(obj) = v.as_object() {
        for key in [
            "command",
            "cmd",
            "file_path",
            "path",
            "pattern",
            "query",
            "url",
        ] {
            if let Some(s) = obj.get(key).and_then(Value::as_str) {
                return truncate_chars(&s.split_whitespace().collect::<Vec<_>>().join(" "), 120);
            }
        }
    }
    if let Some(s) = v.as_str() {
        return truncate_chars(&s.split_whitespace().collect::<Vec<_>>().join(" "), 120);
    }
    truncate_chars(&v.to_string(), 120)
}

fn spawn_stdin_reader() -> (
    mpsc::UnboundedReceiver<String>,
    mpsc::UnboundedSender<oneshot::Sender<bool>>,
) {
    let (raw_tx, mut raw_rx) = mpsc::unbounded_channel::<String>();
    std::thread::spawn(move || {
        use std::io::BufRead;
        let stdin = std::io::stdin();
        for line in stdin.lock().lines() {
            match line {
                Ok(s) => {
                    if raw_tx.send(s).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });

    let (line_tx, line_rx) = mpsc::unbounded_channel::<String>();
    let (perm_tx, mut perm_rx) = mpsc::unbounded_channel::<oneshot::Sender<bool>>();

    tokio::spawn(async move {
        while let Some(first) = raw_rx.recv().await {
            if let Ok(reply) = perm_rx.try_recv() {
                let ans = first.trim().to_ascii_lowercase();
                let _ = reply.send(matches!(ans.as_str(), "y" | "yes" | "1" | "allow"));
                continue;
            }
            // Coalesce burst pasted lines (<= 35ms gap) into one multi-line prompt.
            let mut buf = first;
            while let Ok(Some(more)) =
                tokio::time::timeout(Duration::from_millis(35), raw_rx.recv()).await
            {
                if let Ok(reply) = perm_rx.try_recv() {
                    let _ = reply.send(matches!(
                        more.trim().to_ascii_lowercase().as_str(),
                        "y" | "yes" | "1" | "allow"
                    ));
                    break;
                }
                buf.push('\n');
                buf.push_str(&more);
            }
            if line_tx.send(buf).is_err() {
                break;
            }
        }
    });

    (line_rx, perm_tx)
}

pub fn run_dsh_session(args: DshSessionArgs) -> i32 {
    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(r) => r,
        Err(e) => {
            eprintln!("starfane dsh-session: runtime init failed: {e}");
            return 1;
        }
    };
    rt.block_on(run_dsh_session_async(args))
}

fn effective_permission_mode(args: &DshSessionArgs) -> Result<&'static str, String> {
    if let Some(raw) = args.permission_mode.as_deref() {
        if !raw.trim().is_empty() {
            return starfane_adapters::normalize_dsh_permission_mode(raw).ok_or_else(|| {
                format!(
                    "invalid --permission-mode `{raw}` (expected read-only | workspace-write | danger-full-access)"
                )
            });
        }
    }
    if args.bypass_permissions {
        Ok("danger-full-access")
    } else {
        Ok(starfane_adapters::DEFAULT_DSH_PERMISSION_MODE)
    }
}

async fn run_dsh_session_async(args: DshSessionArgs) -> i32 {
    let permission_mode = match effective_permission_mode(&args) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("starfane dsh-session: {e}");
            return 2;
        }
    };
    let dsh_bin = match resolve_dsh_binary(args.bin.as_deref()) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("starfane dsh-session: {e}");
            return 1;
        }
    };
    let raw_cwd = match args.cwd {
        Some(c) => c,
        None => std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
    };
    let cwd = std::fs::canonicalize(&raw_cwd).unwrap_or(raw_cwd);

    let mut acp = match AcpTransport::spawn(&dsh_bin, &cwd, permission_mode).await {
        Ok(t) => t,
        Err(e) => {
            eprintln!("starfane dsh-session: {e}");
            return 1;
        }
    };

    if let Err(e) = acp
        .call(
            "initialize",
            json!({
                "protocolVersion": 1,
                "clientCapabilities": {},
                "clientInfo": { "name": "starfane-dsh-session", "version": env!("CARGO_PKG_VERSION") }
            }),
        )
        .await
    {
        eprintln!("starfane dsh-session: initialize failed: {e}");
        return 1;
    }

    let mcp_servers = build_mcp_server_entries();
    let cwd_str = cwd.to_string_lossy().into_owned();
    let sess_res = if let Some(ref rid) = args.resume {
        acp.call(
            "session/resume",
            json!({
                "sessionId": rid,
                "cwd": cwd_str,
                "mcpServers": mcp_servers,
            }),
        )
        .await
    } else {
        acp.call(
            "session/new",
            json!({
                "cwd": cwd_str,
                "mcpServers": mcp_servers,
            }),
        )
        .await
    };

    let sess_val = match sess_res {
        Ok(v) => v,
        Err(e) => {
            eprintln!("starfane dsh-session: session setup failed: {e}");
            return 1;
        }
    };

    let session_id = match sess_val
        .get("sessionId")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string)
        .or_else(|| {
            args.resume
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        }) {
        Some(s) => s,
        None => {
            eprintln!("starfane dsh-session: missing sessionId in ACP response");
            return 1;
        }
    };
    let mut config_options = sess_val
        .get("configOptions")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    if let Some(ref req_model) = args.model {
        if let Some((opaque_val, _)) = resolve_model_option(&config_options, req_model) {
            if let Ok(updated) = acp
                .call(
                    "session/set_config_option",
                    json!({ "sessionId": session_id, "configId": "model", "value": opaque_val }),
                )
                .await
            {
                if let Some(arr) = updated.get("configOptions").and_then(Value::as_array) {
                    config_options = arr.clone();
                }
            }
        }
    }
    if let Some(ref req_effort) = args.effort {
        if let Some(eff_val) = normalize_dsh_effort(req_effort) {
            if let Ok(updated) = acp
                .call(
                    "session/set_config_option",
                    json!({ "sessionId": session_id, "configId": "reasoning_effort", "value": eff_val }),
                )
                .await
            {
                if let Some(arr) = updated.get("configOptions").and_then(Value::as_array) {
                    config_options = arr.clone();
                }
            }
        }
    }

    let mut emit_ctx = EmitContext {
        session_id: session_id.clone(),
        cwd: cwd_str.clone(),
        transcript_path: dsh_transcript_path(&cwd, &session_id),
        model: current_model_name(&config_options),
    };
    emit_dsh_event(&emit_ctx, "SessionStart", None, None, None, None);

    // Stamp the DSH session ID onto the enclosing tmux pane option (`@starfane_dsh_session`)
    // so Starfane can recover `session.v4.jsonl.zstd` even after scrollback exceeds 2000 lines
    // and across daemon restarts.
    if let Ok(pane) = std::env::var("TMUX_PANE") {
        let pane = pane.trim();
        if pane.starts_with('%') && pane.len() >= 2 && pane[1..].bytes().all(|b| b.is_ascii_digit())
        {
            let _ = std::process::Command::new("tmux")
                .args([
                    "set-option",
                    "-p",
                    "-t",
                    pane,
                    "@starfane_dsh_session",
                    &session_id,
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }

    let effort_lbl = current_effort_name(&config_options).unwrap_or_else(|| "default".into());
    let model_lbl = emit_ctx.model.as_deref().unwrap_or("default");
    println!(
        "\n[deepseek-harness] session={session_id} model={model_lbl} effort={effort_lbl} cwd={cwd_str}"
    );
    println!(
        "[deepseek-harness] permissions={permission_mode} | commands: /model <id>, /effort <off|low|high|max>, /exit"
    );

    let (mut stdin_rx, perm_tx) = spawn_stdin_reader();
    let mut queued_prompt = args
        .initial_prompt
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    if queued_prompt.is_none() {
        print!("\n❯ ");
        let _ = io::stdout().flush();
        emit_dsh_event(&emit_ctx, "Stop", None, None, None, None);
    }

    let mut exit_code = 0;
    loop {
        let next_input = match queued_prompt.take() {
            Some(p) => p,
            None => {
                tokio::select! {
                    maybe_line = stdin_rx.recv() => {
                        match maybe_line {
                            Some(line) => line,
                            None => break,
                        }
                    }
                    inc = acp.notif_rx.recv() => {
                        match inc {
                            Some(AcpIncoming::Eof(e)) => {
                                if let Some(msg) = e {
                                    eprintln!("\n[dsh] connection closed: {msg}");
                                    exit_code = 1;
                                }
                                break;
                            }
                            None => break,
                            _ => continue,
                        }
                    }
                    _ = tokio::signal::ctrl_c() => {
                        println!();
                        break;
                    }
                }
            }
        };

        let trimmed = next_input.trim();
        if trimmed.is_empty() {
            print!("❯ ");
            let _ = io::stdout().flush();
            continue;
        }
        if matches!(trimmed, "/exit" | "/quit" | ":q") {
            break;
        }
        if let Some(arg) = trimmed.strip_prefix("/model ") {
            if let Some((opaque, name)) = resolve_model_option(&config_options, arg) {
                match acp
                    .call(
                        "session/set_config_option",
                        json!({ "sessionId": session_id, "configId": "model", "value": opaque }),
                    )
                    .await
                {
                    Ok(v) => {
                        if let Some(arr) = v.get("configOptions").and_then(Value::as_array) {
                            config_options = arr.clone();
                        }
                        emit_ctx.model = current_model_name(&config_options).or(Some(name.clone()));
                        println!("[deepseek-harness] switched model -> {name}");
                    }
                    Err(e) => eprintln!("[deepseek-harness] model change failed: {e}"),
                }
            } else {
                eprintln!("[deepseek-harness] unknown model option: {arg}");
            }
            print!("❯ ");
            let _ = io::stdout().flush();
            continue;
        }
        if let Some(arg) = trimmed.strip_prefix("/effort ") {
            if let Some(eff) = normalize_dsh_effort(arg) {
                match acp
                    .call(
                        "session/set_config_option",
                        json!({ "sessionId": session_id, "configId": "reasoning_effort", "value": eff }),
                    )
                    .await
                {
                    Ok(v) => {
                        if let Some(arr) = v.get("configOptions").and_then(Value::as_array) {
                            config_options = arr.clone();
                        }
                        println!("[deepseek-harness] switched reasoning_effort -> {eff}");
                    }
                    Err(e) => eprintln!("[deepseek-harness] effort change failed: {e}"),
                }
            } else {
                eprintln!("[deepseek-harness] unknown effort `{arg}` (expected off|low|high|max)");
            }
            print!("❯ ");
            let _ = io::stdout().flush();
            continue;
        }

        // Run one ACP prompt turn.
        emit_dsh_event(&emit_ctx, "UserPromptSubmit", None, None, None, None);
        let mut prompt_rx = acp.start_request(
            "session/prompt",
            json!({
                "sessionId": session_id,
                "prompt": [{ "type": "text", "text": next_input }]
            }),
        );

        let mut in_thought = false;
        let mut in_text = false;
        let mut assistant_acc = String::new();
        let mut active_tools: HashMap<String, String> = HashMap::new();
        let mut turn_error: Option<String> = None;
        let mut was_cancelled = false;

        loop {
            tokio::select! {
                res = &mut prompt_rx => {
                    match res {
                        Ok(Ok(_val)) => {}
                        Ok(Err(err_msg)) => {
                            turn_error = Some(err_msg.clone());
                            eprintln!("\n[dsh] turn error: {err_msg}");
                        }
                        Err(_) => {
                            turn_error = Some("prompt channel closed".into());
                        }
                    }
                    break;
                }
                inc = acp.notif_rx.recv() => {
                    match inc {
                        Some(AcpIncoming::Response { id, result }) => {
                            if let Some(tx) = acp.pending.remove(&id) {
                                let _ = tx.send(result);
                            }
                        }
                        Some(AcpIncoming::Notification { method, params }) => {
                            if method != "session/update" {
                                continue;
                            }
                            let Some(upd) = params.get("update") else {
                                continue;
                            };
                            match upd.get("sessionUpdate").and_then(Value::as_str).unwrap_or("") {
                                "agent_thought_chunk" => {
                                    if let Some(t) = upd.pointer("/content/text").and_then(Value::as_str) {
                                        if !in_thought {
                                            if in_text {
                                                println!();
                                                in_text = false;
                                            }
                                            print!("\n[thought] ");
                                            in_thought = true;
                                        }
                                        print!("{t}");
                                        let _ = io::stdout().flush();
                                    }
                                }
                                "agent_message_chunk" => {
                                    if let Some(t) = upd.pointer("/content/text").and_then(Value::as_str) {
                                        if in_thought {
                                            println!();
                                            in_thought = false;
                                        }
                                        if !in_text {
                                            print!("\n● ");
                                            in_text = true;
                                        }
                                        print!("{t}");
                                        let _ = io::stdout().flush();
                                        if assistant_acc.len() < 4096 {
                                            assistant_acc.push_str(t);
                                        }
                                    }
                                }
                                "tool_call" => {
                                    if in_thought || in_text {
                                        println!();
                                        in_thought = false;
                                        in_text = false;
                                    }
                                    let cid = upd.get("toolCallId").and_then(Value::as_str).unwrap_or("").to_string();
                                    let title = upd.get("title").and_then(Value::as_str).unwrap_or("tool").to_string();
                                    let summary = summarize_tool_raw_input(upd.get("rawInput"));
                                    active_tools.insert(cid, title.clone());
                                    if summary.is_empty() {
                                        println!("● {title}");
                                    } else {
                                        println!("● {title}({summary})");
                                    }
                                    emit_dsh_event(&emit_ctx, "PreToolUse", Some(&title), Some(&summary), None, None);
                                }
                                "tool_call_update" => {
                                    let cid = upd.get("toolCallId").and_then(Value::as_str).unwrap_or("");
                                    let title = active_tools.remove(cid);
                                    let status = upd.get("status").and_then(Value::as_str).unwrap_or("completed");
                                    let preview = upd
                                        .pointer("/content/0/content/text")
                                        .and_then(Value::as_str)
                                        .map(|s| truncate_chars(&s.split_whitespace().collect::<Vec<_>>().join(" "), 120))
                                        .unwrap_or_default();
                                    if preview.is_empty() {
                                        println!("  ⎿ {status}");
                                    } else {
                                        println!("  ⎿ [{status}] {preview}");
                                    }
                                    emit_dsh_event(
                                        &emit_ctx,
                                        "PostToolUse",
                                        title.as_deref(),
                                        Some(&preview),
                                        None,
                                        (status == "failed").then_some(preview.as_str()),
                                    );
                                }
                                "config_option_update" => {
                                    if let Some(arr) = upd.get("configOptions").and_then(Value::as_array) {
                                        config_options = arr.clone();
                                        emit_ctx.model = current_model_name(&config_options);
                                    }
                                }
                                _ => {}
                            }
                        }
                        Some(AcpIncoming::Request { id, method, params }) => {
                            if method == "session/request_permission" {
                                let allow_opt = params
                                    .get("options")
                                    .and_then(Value::as_array)
                                    .and_then(|arr| {
                                        arr.iter()
                                            .find(|o| o.get("kind").and_then(Value::as_str) == Some("allow_once"))
                                            .and_then(|o| o.get("optionId").and_then(Value::as_str))
                                    })
                                    .unwrap_or("allow-once")
                                    .to_string();
                                let reject_opt = params
                                    .get("options")
                                    .and_then(Value::as_array)
                                    .and_then(|arr| {
                                        arr.iter()
                                            .find(|o| o.get("kind").and_then(Value::as_str) == Some("reject_once"))
                                            .and_then(|o| o.get("optionId").and_then(Value::as_str))
                                    })
                                    .unwrap_or("reject-once")
                                    .to_string();
                                let allow = if permission_mode == "danger-full-access" {
                                    true
                                } else {
                                    let call_id = params
                                        .pointer("/toolCall/toolCallId")
                                        .and_then(Value::as_str)
                                        .unwrap_or("tool");
                                    emit_dsh_event(
                                        &emit_ctx,
                                        "PermissionRequest",
                                        Some(call_id),
                                        Some("awaiting user approval"),
                                        None,
                                        None,
                                    );
                                    print!("\n[permission] Allow {call_id}? [y/N]: ");
                                    let _ = io::stdout().flush();
                                    let (rtx, rrx) = oneshot::channel();
                                    let _ = perm_tx.send(rtx);
                                    rrx.await.unwrap_or(false)
                                };
                                let chosen = if allow { allow_opt } else { reject_opt };
                                acp.send_reply(
                                    id,
                                    json!({
                                        "outcome": { "outcome": "selected", "optionId": chosen }
                                    }),
                                );
                            }
                        }
                        Some(AcpIncoming::Eof(e)) => {
                            turn_error = Some(e.unwrap_or_else(|| "dsh ACP closed mid-turn".into()));
                            break;
                        }
                        None => {
                            turn_error = Some("dsh ACP stream closed".into());
                            break;
                        }
                    }
                }
                _ = tokio::signal::ctrl_c() => {
                    was_cancelled = true;
                    eprintln!("\n^C [cancelling turn]");
                    acp.send_notification("session/cancel", json!({ "sessionId": session_id }));
                    emit_dsh_event(&emit_ctx, "Interrupt", None, None, None, None);
                }
            }
        }

        if in_thought || in_text {
            println!();
        }
        if !was_cancelled {
            let stop_event = if turn_error.is_some() {
                "StopFailure"
            } else {
                "Stop"
            };
            emit_dsh_event(
                &emit_ctx,
                stop_event,
                None,
                None,
                (!assistant_acc.trim().is_empty()).then_some(assistant_acc.as_str()),
                turn_error.as_deref(),
            );
        }
        print!("\n❯ ");
        let _ = io::stdout().flush();
    }

    let _ = acp
        .call("session/close", json!({ "sessionId": session_id }))
        .await;
    emit_dsh_event(&emit_ctx, "SessionEnd", None, None, None, None);
    exit_code
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_dsh_workspace_slug_and_resolves_model_options() {
        assert_eq!(
            encode_dsh_workspace_slug(Path::new("/Users/wujie/Work/workflow/")),
            "--Users-wujie-Work-workflow--"
        );
        let opts = vec![json!({
            "id": "model",
            "currentValue": "[\"deepseek-official\",\"deepseek-v4-flash\"]",
            "options": [
                {
                    "group": "deepseek-official",
                    "options": [{ "value": "[\"deepseek-official\",\"deepseek-v4-flash\"]", "name": "deepseek-v4-flash" }]
                },
                {
                    "group": "deepseek-account",
                    "options": [
                        { "value": "[\"deepseek-account\",\"deepseek-flash\"]", "name": "DeepSeek-V4.1-Flash" },
                        { "value": "[\"deepseek-account\",\"deepseek-v4-pro\"]", "name": "DeepSeek-V4-Pro" }
                    ]
                }
            ]
        })];
        assert_eq!(
            resolve_model_option(&opts, "deepseek-v4-pro"),
            Some((
                "[\"deepseek-account\",\"deepseek-v4-pro\"]".into(),
                "DeepSeek-V4-Pro".into()
            ))
        );
        assert_eq!(
            resolve_model_option(&opts, "DeepSeek-V4.1-Flash"),
            Some((
                "[\"deepseek-account\",\"deepseek-flash\"]".into(),
                "DeepSeek-V4.1-Flash".into()
            ))
        );
        assert_eq!(normalize_dsh_effort("xhigh"), Some("max"));
        assert_eq!(normalize_dsh_effort("off"), Some("off"));
    }

    #[test]
    fn resolves_effective_permission_mode_with_workspace_write_default() {
        let base = DshSessionArgs {
            cwd: None,
            resume: None,
            model: None,
            effort: None,
            name: None,
            bin: None,
            permission_mode: None,
            bypass_permissions: false,
            initial_prompt: None,
        };
        assert_eq!(effective_permission_mode(&base).unwrap(), "workspace-write");

        let bypass = DshSessionArgs {
            bypass_permissions: true,
            ..base.clone()
        };
        assert_eq!(
            effective_permission_mode(&bypass).unwrap(),
            "danger-full-access"
        );

        let ro = DshSessionArgs {
            permission_mode: Some("read-only".into()),
            bypass_permissions: true,
            ..base.clone()
        };
        assert_eq!(effective_permission_mode(&ro).unwrap(), "read-only");

        let bad = DshSessionArgs {
            permission_mode: Some("bogus".into()),
            ..base
        };
        assert!(effective_permission_mode(&bad).is_err());
    }
}
