//! On-demand local & SSH remote dev-server port auto-discovery for sessions.
//!
//! Combines two signals with a short 8-second bounded cache and `<= 4s` timeout:
//! 1. Descendant process tree of the session's live terminal pane (`ps -eo pid=,ppid=,comm=`)
//!    intersected with listening TCP sockets (`lsof -Pan -iTCP -sTCP:LISTEN` on macOS/BSD,
//!    `ss -ltnp` fallback on Linux).
//! 2. Explicit `http(s)://(localhost|127.0.0.1|0.0.0.0|<ip>):<port>` URLs extracted from
//!    recent terminal scrollback (ANSI-stripped) and `SessionRecord.last_message`, cross-checked
//!    against active `LISTEN` sockets on that host so stale dead URLs are never reported.

use super::git_diff::{build_remote_exec_for_host, shell_single_quote};
use super::{lock, strip_host_colon_prefix, Core};
use serde::{Deserialize, Serialize};
use starfane_proto::*;
use starfane_tmux::{CaptureRequest, ExecTransport, LocalExec, REMOTE_SHELL_ENV_BOOTSTRAP};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::time::Duration;

/// Cache TTL for per-session port discovery (`8s`).
pub const PORTS_CACHE_TTL_MS: u64 = 8_000;
/// Maximum cached session entries in `PortsCache`.
const MAX_PORTS_CACHE_ENTRIES: usize = 128;
/// Hard execution budget (`<= 4s`) for local or SSH port discovery.
const PORTS_PROBE_TIMEOUT: Duration = Duration::from_millis(3_600);
/// Number of recent scrollback lines scanned for explicit `http(s)://...:<port>` URLs.
const TERMINAL_SCAN_LINES: usize = 80;
/// Maximum BFS depth when walking `pane_pid` child processes.
const MAX_PID_TREE_DEPTH: usize = 12;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DetectedPort {
    pub port: u16,
    pub bind_addr: String,
    pub pid: Option<u32>,
    pub process: Option<String>,
    /// `"http"` or `"https"`.
    pub protocol: String,
    /// True when bound exclusively to loopback (`127.0.0.1`, `::1`, `localhost`).
    pub local_only: bool,
    pub preview_url: Option<String>,
    pub ssh_tunnel_cmd: Option<String>,
    /// `"process_tree"`, `"process_tree+url"`, or `"terminal_url"`.
    pub source: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionPortsResponse {
    pub session_id: String,
    pub host_id: String,
    pub is_remote: bool,
    pub ssh_target: Option<String>,
    pub ports: Vec<DetectedPort>,
}

#[derive(Debug, Clone)]
struct CachedPortsEntry {
    captured_ms: u64,
    response: SessionPortsResponse,
}

#[derive(Debug, Default)]
pub(crate) struct PortsCache {
    entries: HashMap<SessionId, CachedPortsEntry>,
}

impl PortsCache {
    pub fn get(&mut self, sid: &SessionId, now_ms: u64) -> Option<SessionPortsResponse> {
        let entry = self.entries.get(sid)?;
        if now_ms.saturating_sub(entry.captured_ms) <= PORTS_CACHE_TTL_MS {
            Some(entry.response.clone())
        } else {
            self.entries.remove(sid);
            None
        }
    }

    pub fn insert(&mut self, sid: SessionId, now_ms: u64, response: SessionPortsResponse) {
        self.entries
            .retain(|_, v| now_ms.saturating_sub(v.captured_ms) <= PORTS_CACHE_TTL_MS);
        if self.entries.len() >= MAX_PORTS_CACHE_ENTRIES && !self.entries.contains_key(&sid) {
            if let Some(oldest_key) = self
                .entries
                .iter()
                .min_by_key(|(_, v)| v.captured_ms)
                .map(|(k, _)| k.clone())
            {
                self.entries.remove(&oldest_key);
            }
        }
        self.entries.insert(
            sid,
            CachedPortsEntry {
                captured_ms: now_ms,
                response,
            },
        );
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawListener {
    pub port: u16,
    pub bind_addr: String,
    pub pid: Option<u32>,
    pub process: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractedUrlHint {
    pub protocol: String,
    pub host: String,
    pub port: u16,
    pub path: String,
}

#[derive(Debug, Default)]
struct RawProbeOutput {
    pane_pid: Option<u32>,
    ps_out: String,
    lsof_out: String,
    ss_out: String,
    scrollback: String,
}

fn is_safe_pane_token(pane: &str) -> bool {
    !pane.is_empty()
        && pane.len() <= 64
        && pane
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'%' | b'_' | b'-' | b'.' | b':'))
}

/// Strip ANSI CSI / OSC escape sequences so colored terminal URLs (e.g. Vite bold port numbers)
/// parse cleanly without splitting host and port.
pub fn strip_ansi_codes(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    for ch in chars.by_ref() {
                        if ('@'..='~').contains(&ch) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    while let Some(ch) = chars.next() {
                        if ch == '\x07' {
                            break;
                        }
                        if ch == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                Some(_) => {
                    chars.next();
                }
                None => {}
            }
        } else if c != '\r' {
            out.push(c);
        }
    }
    out
}

fn normalize_comm_basename(raw: &str) -> String {
    let unescaped = raw.trim().replace("\\x20", " ");
    let trimmed = unescaped.trim_start_matches('-').trim();
    let base = trimmed.rsplit('/').next().unwrap_or(trimmed).trim();
    base.to_string()
}

/// Parse `ps -eo pid=,ppid=,comm=` output into `(children_by_ppid, comm_by_pid)`.
pub fn parse_ps_tree(ps_out: &str) -> (HashMap<u32, Vec<u32>>, HashMap<u32, String>) {
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    let mut comms: HashMap<u32, String> = HashMap::new();
    for line in ps_out.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut it = trimmed.split_whitespace();
        let Some(pid_s) = it.next() else { continue };
        let Some(ppid_s) = it.next() else { continue };
        let Ok(pid) = pid_s.parse::<u32>() else {
            continue;
        };
        let Ok(ppid) = ppid_s.parse::<u32>() else {
            continue;
        };
        let rest_comm: Vec<&str> = it.collect();
        let comm = normalize_comm_basename(&rest_comm.join(" "));
        if !comm.is_empty() {
            comms.insert(pid, comm);
        }
        if pid != ppid {
            children.entry(ppid).or_default().push(pid);
        }
    }
    (children, comms)
}

/// Walk `root_pid` and its descendants up to `MAX_PID_TREE_DEPTH`.
pub fn collect_descendant_pids(root_pid: u32, children: &HashMap<u32, Vec<u32>>) -> HashSet<u32> {
    let mut visited = HashSet::new();
    if root_pid == 0 {
        return visited;
    }
    let mut q = VecDeque::new();
    visited.insert(root_pid);
    q.push_back((root_pid, 0usize));
    while let Some((pid, depth)) = q.pop_front() {
        if depth >= MAX_PID_TREE_DEPTH {
            continue;
        }
        if let Some(kids) = children.get(&pid) {
            for &kid in kids {
                if kid > 0 && visited.insert(kid) {
                    q.push_back((kid, depth + 1));
                }
            }
        }
    }
    visited
}

fn normalize_bind_addr(raw: &str) -> String {
    let mut s = raw.trim();
    if let Some(inner) = s.strip_prefix('[').and_then(|v| v.strip_suffix(']')) {
        s = inner;
    }
    if let Some((before_zone, _)) = s.split_once('%') {
        s = before_zone;
    }
    if let Some(v4) = s
        .strip_prefix("::ffff:")
        .or_else(|| s.strip_prefix("::FFFF:"))
    {
        return v4.to_string();
    }
    if s.is_empty() {
        "*".to_string()
    } else {
        s.to_string()
    }
}

pub fn is_loopback_bind(addr: &str) -> bool {
    let a = addr.trim();
    a == "127.0.0.1" || a == "::1" || a.eq_ignore_ascii_case("localhost") || a.starts_with("127.")
}

fn parse_endpoint_addr_port(ep: &str) -> Option<(String, u16)> {
    let clean = ep.trim();
    if clean.is_empty() || clean.contains("->") {
        return None;
    }
    let (addr_raw, port_raw) = clean.rsplit_once(':')?;
    let port = port_raw.parse::<u16>().ok().filter(|&p| p > 0)?;
    Some((normalize_bind_addr(addr_raw), port))
}

/// Parse `lsof -Pan -iTCP -sTCP:LISTEN` tabular output.
pub fn parse_lsof_listeners(lsof_out: &str) -> Vec<RawListener> {
    let mut out = Vec::new();
    for line in lsof_out.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with("COMMAND ") {
            continue;
        }
        let without_listen = trimmed
            .strip_suffix("(LISTEN)")
            .map(str::trim_end)
            .unwrap_or(trimmed);
        let tokens: Vec<&str> = without_listen.split_whitespace().collect();
        if tokens.len() < 8 {
            continue;
        }
        let Ok(pid) = tokens[1].parse::<u32>() else {
            continue;
        };
        let Some(&ep) = tokens.last() else {
            continue;
        };
        let Some((bind_addr, port)) = parse_endpoint_addr_port(ep) else {
            continue;
        };
        let proc_name = normalize_comm_basename(tokens[0]);
        out.push(RawListener {
            port,
            bind_addr,
            pid: Some(pid),
            process: (!proc_name.is_empty()).then_some(proc_name),
        });
    }
    out
}

fn extract_ss_users_procs(rest: &str) -> Vec<(Option<String>, u32)> {
    let mut found = Vec::new();
    let Some(idx) = rest.find("users:(") else {
        return found;
    };
    let mut cursor = &rest[idx + "users:(".len()..];
    while let Some(pid_pos) = cursor.find("pid=") {
        let before = &cursor[..pid_pos];
        let proc_name = before.rfind("(\"").and_then(|q_start| {
            let after_q = &before[q_start + 2..];
            after_q
                .find('"')
                .map(|q_end| normalize_comm_basename(&after_q[..q_end]))
                .filter(|s| !s.is_empty())
        });
        let after_pid = &cursor[pid_pos + 4..];
        let digits: String = after_pid
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .collect();
        if let Ok(pid) = digits.parse::<u32>() {
            found.push((proc_name, pid));
        }
        cursor = &after_pid[digits.len()..];
    }
    found
}

/// Parse Linux `ss -ltnp` output (including unprivileged rows without `users:(...)`).
pub fn parse_ss_listeners(ss_out: &str) -> Vec<RawListener> {
    let mut out = Vec::new();
    for line in ss_out.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with("State ") {
            continue;
        }
        let tokens: Vec<&str> = trimmed.split_whitespace().collect();
        if tokens.len() < 5 || tokens[0] != "LISTEN" {
            continue;
        }
        let Some((bind_addr, port)) = parse_endpoint_addr_port(tokens[3]) else {
            continue;
        };
        let procs = extract_ss_users_procs(trimmed);
        if procs.is_empty() {
            out.push(RawListener {
                port,
                bind_addr,
                pid: None,
                process: None,
            });
        } else {
            for (process, pid) in procs {
                out.push(RawListener {
                    port,
                    bind_addr: bind_addr.clone(),
                    pid: Some(pid),
                    process,
                });
            }
        }
    }
    out
}

fn is_valid_ipv4_literal(s: &str) -> bool {
    let parts: Vec<&str> = s.split('.').collect();
    parts.len() == 4 && parts.iter().all(|p| p.parse::<u8>().is_ok())
}

fn is_supported_url_host(host: &str) -> bool {
    let h = host.trim();
    if h.eq_ignore_ascii_case("localhost") || is_valid_ipv4_literal(h) {
        return true;
    }
    if let Some(v6) = h.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        return !v6.is_empty()
            && v6.contains(':')
            && v6.chars().all(|c| c.is_ascii_hexdigit() || c == ':');
    }
    false
}

/// Extract explicit `http(s)://(localhost|127.0.0.1|0.0.0.0|<ip>):<port>[/path]` hints from text.
pub fn extract_http_port_urls(raw_text: &str) -> Vec<ExtractedUrlHint> {
    let clean = strip_ansi_codes(raw_text);
    let mut results = Vec::new();
    let mut seen_ports = HashSet::new();

    for scheme in ["http://", "https://"] {
        let protocol = scheme.trim_end_matches("://");
        let mut rest = clean.as_str();
        while let Some(pos) = rest.find(scheme) {
            // Ensure scheme is not glued to the middle of an identifier.
            if pos > 0 {
                if let Some(prev) = rest[..pos].chars().next_back() {
                    if prev.is_ascii_alphanumeric() {
                        rest = &rest[pos + scheme.len()..];
                        continue;
                    }
                }
            }
            let after_scheme = &rest[pos + scheme.len()..];
            let token_end = after_scheme
                .find(|c: char| {
                    c.is_whitespace()
                        || matches!(
                            c,
                            '"' | '\'' | '`' | ')' | '>' | '<' | ',' | ';' | '（' | '）' | '】'
                        )
                })
                .unwrap_or(after_scheme.len());
            let url_body = after_scheme[..token_end].trim_end_matches(['.', '!', '?']);
            let (authority, path_raw) = match url_body.find('/') {
                Some(slash_idx) => (&url_body[..slash_idx], &url_body[slash_idx..]),
                None => (url_body, "/"),
            };

            let host_port = if authority.starts_with('[') {
                authority
                    .find("]:")
                    .map(|idx| (&authority[..=idx], &authority[idx + 2..]))
            } else {
                authority.rsplit_once(':')
            };

            if let Some((host, port_str)) = host_port {
                if is_supported_url_host(host) {
                    if let Ok(port) = port_str.parse::<u16>() {
                        if port > 0 && seen_ports.insert(port) {
                            let path = if path_raw.is_empty() {
                                "/".to_string()
                            } else {
                                path_raw.to_string()
                            };
                            results.push(ExtractedUrlHint {
                                protocol: protocol.to_string(),
                                host: host.to_string(),
                                port,
                                path,
                            });
                        }
                    }
                }
            }

            let step = if token_end > 0 {
                token_end
            } else {
                after_scheme.chars().next().map_or(0, char::len_utf8)
            };
            rest = &after_scheme[step..];
        }
    }

    results.sort_by_key(|u| u.port);
    results
}

/// Filter out internal agent-CLI / multiplexer IPC sockets (e.g. `agy` ephemeral gRPC ports)
/// unless that exact port was explicitly printed as an `http(s)://...:<port>` URL.
fn is_internal_harness_ipc(process_name: Option<&str>, _port: u16) -> bool {
    let Some(proc_raw) = process_name else {
        return false;
    };
    let lower = proc_raw.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "agy"
            | "antigravity"
            | "claude"
            | "codex"
            | "tmux"
            | "zellij"
            | "ssh"
            | "sshd"
            | "mosh-server"
            | "git"
            | "google chrome"
            | "chromium"
            | "chrome"
            | "headless_shell"
            | "chromedriver"
            | "msedge"
    ) || lower.starts_with("language_server")
        || lower.starts_with("google chrome")
        || lower.starts_with("chromium")
}

fn extract_ssh_host_part(ssh_target: &str) -> Option<String> {
    let t = ssh_target.trim();
    if t.is_empty() {
        return None;
    }
    let host = t.rsplit_once('@').map(|(_, h)| h).unwrap_or(t).trim();
    if host.is_empty() {
        return None;
    }
    let inner = host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host);
    if inner
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ':'))
    {
        Some(inner.to_string())
    } else {
        None
    }
}

fn format_url_host(host: &str) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_string()
    }
}

fn extract_ssh_port_flag(ssh_args: &[String]) -> Option<u16> {
    let mut i = 0;
    while i < ssh_args.len() {
        if ssh_args[i] == "-p" && i + 1 < ssh_args.len() {
            if let Ok(p) = ssh_args[i + 1].trim().parse::<u16>() {
                return Some(p);
            }
            i += 2;
            continue;
        }
        if let Some(rest) = ssh_args[i].strip_prefix("-p") {
            if !rest.is_empty() {
                if let Ok(p) = rest.trim().parse::<u16>() {
                    return Some(p);
                }
            }
        }
        i += 1;
    }
    None
}

pub(crate) fn build_ssh_tunnel_command(
    port: u16,
    ssh_target: &str,
    ssh_port_override: Option<u16>,
) -> String {
    match ssh_port_override {
        Some(ssh_p) if ssh_p != 22 => {
            format!("ssh -p {ssh_p} -NL {port}:127.0.0.1:{port} {ssh_target}")
        }
        _ => format!("ssh -NL {port}:127.0.0.1:{port} {ssh_target}"),
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn resolve_detected_ports(
    pane_pid: Option<u32>,
    ps_out: &str,
    lsof_out: &str,
    ss_out: &str,
    scrollback: &str,
    last_message: Option<&str>,
    is_remote: bool,
    ssh_target: Option<&str>,
    ssh_port_override: Option<u16>,
) -> Vec<DetectedPort> {
    let (children, comms) = parse_ps_tree(ps_out);
    let tree_pids = pane_pid
        .map(|root| collect_descendant_pids(root, &children))
        .unwrap_or_default();

    let mut raw_listeners = parse_lsof_listeners(lsof_out);
    raw_listeners.extend(parse_ss_listeners(ss_out));

    // Enrich listener process names from full `ps -eo pid=,ppid=,comm=` basenames when available.
    for l in &mut raw_listeners {
        if let Some(pid) = l.pid {
            if let Some(ps_comm) = comms.get(&pid) {
                l.process = Some(ps_comm.clone());
            }
        }
    }

    let mut combined_text =
        String::with_capacity(scrollback.len() + last_message.map_or(0, str::len) + 2);
    combined_text.push_str(scrollback);
    if let Some(msg) = last_message {
        combined_text.push('\n');
        combined_text.push_str(msg);
    }
    let url_hints = extract_http_port_urls(&combined_text);
    let url_by_port: HashMap<u16, &ExtractedUrlHint> =
        url_hints.iter().map(|u| (u.port, u)).collect();

    // Group all active LISTEN entries by port.
    let mut by_port: BTreeMap<u16, Vec<RawListener>> = BTreeMap::new();
    for l in raw_listeners {
        by_port.entry(l.port).or_default().push(l);
    }

    let remote_host = ssh_target.and_then(extract_ssh_host_part);
    let mut detected = Vec::new();

    for (port, listeners) in by_port {
        let url_hint = url_by_port.get(&port).copied();
        let tree_listener = listeners
            .iter()
            .find(|l| l.pid.is_some_and(|p| tree_pids.contains(&p)));
        let in_tree = tree_listener.is_some();

        if !in_tree && url_hint.is_none() {
            continue;
        }

        let primary = tree_listener.unwrap_or(&listeners[0]);
        if in_tree
            && url_hint.is_none()
            && is_internal_harness_ipc(primary.process.as_deref(), port)
        {
            continue;
        }

        // Determine effective bind_addr & loopback exclusivity across dual-stack sockets.
        let non_loopback = listeners.iter().find(|l| !is_loopback_bind(&l.bind_addr));
        let local_only = non_loopback.is_none();
        let bind_addr = match non_loopback {
            Some(nl) => nl.bind_addr.clone(),
            None => primary.bind_addr.clone(),
        };

        let protocol = url_hint.map(|u| u.protocol.clone()).unwrap_or_else(|| {
            if port == 443 || port == 8443 {
                "https".to_string()
            } else {
                "http".to_string()
            }
        });
        let path = url_hint.map(|u| u.path.as_str()).unwrap_or("/");

        let preview_url = if !is_remote {
            let host = if url_hint.is_some_and(|u| u.host.eq_ignore_ascii_case("localhost")) {
                "localhost"
            } else {
                "127.0.0.1"
            };
            Some(format!("{protocol}://{host}:{port}{path}"))
        } else if !local_only {
            let concrete_bind = (!matches!(bind_addr.as_str(), "*" | "0.0.0.0" | "::"))
                .then_some(bind_addr.as_str());
            concrete_bind
                .map(format_url_host)
                .or_else(|| remote_host.as_deref().map(format_url_host))
                .map(|h| format!("{protocol}://{h}:{port}{path}"))
        } else {
            Some(format!("{protocol}://127.0.0.1:{port}{path}"))
        };

        let ssh_tunnel_cmd = if is_remote {
            ssh_target
                .filter(|t| !t.trim().is_empty())
                .map(|t| build_ssh_tunnel_command(port, t.trim(), ssh_port_override))
        } else {
            None
        };

        let source = match (in_tree, url_hint.is_some()) {
            (true, true) => "process_tree+url",
            (true, false) => "process_tree",
            (false, true) => "terminal_url",
            (false, false) => unreachable!(),
        }
        .to_string();

        detected.push(DetectedPort {
            port,
            bind_addr,
            pid: primary.pid,
            process: primary.process.clone(),
            protocol,
            local_only,
            preview_url,
            ssh_tunnel_cmd,
            source,
        });
    }

    detected.sort_by(|a, b| {
        let rank = |s: &str| match s {
            "process_tree+url" => 0u8,
            "process_tree" => 1u8,
            _ => 2u8,
        };
        rank(&a.source)
            .cmp(&rank(&b.source))
            .then_with(|| a.port.cmp(&b.port))
    });
    detected
}

fn build_probe_shell_script(
    tmux_bin: &str,
    tmux_socket: Option<&str>,
    local_pane: Option<&str>,
    capture_tmux_scrollback: bool,
) -> String {
    let mut tmux_cmd = shell_single_quote(if tmux_bin.trim().is_empty() {
        "tmux"
    } else {
        tmux_bin.trim()
    });
    if let Some(sock) = tmux_socket.map(str::trim).filter(|s| !s.is_empty()) {
        tmux_cmd.push_str(if sock.contains('/') { " -S " } else { " -L " });
        tmux_cmd.push_str(&shell_single_quote(sock));
    }

    let pane_snippet = match local_pane.filter(|p| p.starts_with('%') && is_safe_pane_token(p)) {
        Some(p) => {
            let pq = shell_single_quote(p);
            let cap = if capture_tmux_scrollback {
                format!(
                    "{tmux_cmd} capture-pane -p -t {pq} -S -{TERMINAL_SCAN_LINES} 2>/dev/null | head -c 32768\n"
                )
            } else {
                String::new()
            };
            format!(
                concat!(
                    "_ppid=$({tmux_cmd} display-message -p -t {pq} '#{{pane_pid}}' 2>/dev/null || true)\n",
                    "printf '__SF_PANE_PID__\\t%s\\n' \"$_ppid\"\n",
                    "printf '__SF_SCROLL_BEGIN__\\n'\n",
                    "{cap}",
                    "printf '\\n__SF_PS_BEGIN__\\n'\n",
                ),
                tmux_cmd = tmux_cmd,
                pq = pq,
                cap = cap,
            )
        }
        None => concat!(
            "printf '__SF_PANE_PID__\\t\\n'\n",
            "printf '__SF_SCROLL_BEGIN__\\n\\n__SF_PS_BEGIN__\\n'\n",
        )
        .to_string(),
    };

    format!(
        concat!(
            "{bootstrap}\n",
            "{pane_snippet}",
            "ps -eo pid=,ppid=,comm= 2>/dev/null | head -c 262144\n",
            "printf '\\n__SF_LSOF_BEGIN__\\n'\n",
            "if command -v lsof >/dev/null 2>&1; then\n",
            "  _uid=$(id -u 2>/dev/null || printf '')\n",
            "  if [ -n \"$_uid\" ]; then\n",
            "    lsof -Pan -a -u \"$_uid\" -iTCP -sTCP:LISTEN 2>/dev/null | head -c 262144\n",
            "  else\n",
            "    lsof -Pan -iTCP -sTCP:LISTEN 2>/dev/null | head -c 262144\n",
            "  fi\n",
            "fi\n",
            "printf '\\n__SF_SS_BEGIN__\\n'\n",
            "if command -v ss >/dev/null 2>&1; then\n",
            "  ss -ltnp 2>/dev/null | head -c 262144\n",
            "fi\n",
            "printf '\\n__SF_PORTS_END__\\n'\n",
        ),
        bootstrap = REMOTE_SHELL_ENV_BOOTSTRAP,
        pane_snippet = pane_snippet,
    )
}

fn parse_probe_shell_output(stdout: &str) -> RawProbeOutput {
    let mut out = RawProbeOutput::default();
    for line in stdout.lines() {
        if let Some(rest) = line.strip_prefix("__SF_PANE_PID__\t") {
            out.pane_pid = rest.trim().parse::<u32>().ok().filter(|&p| p > 0);
            break;
        }
    }
    let extract_between = |start_tag: &str, end_tag: &str| -> String {
        let Some(s_pos) = stdout.find(start_tag) else {
            return String::new();
        };
        let body_start = s_pos + start_tag.len();
        let body_end = stdout[body_start..]
            .find(end_tag)
            .map(|rel| body_start + rel)
            .unwrap_or(stdout.len());
        stdout[body_start..body_end].trim_matches('\n').to_string()
    };
    out.scrollback = extract_between("__SF_SCROLL_BEGIN__\n", "__SF_PS_BEGIN__");
    out.ps_out = extract_between("__SF_PS_BEGIN__\n", "__SF_LSOF_BEGIN__");
    out.lsof_out = extract_between("__SF_LSOF_BEGIN__\n", "__SF_SS_BEGIN__");
    out.ss_out = extract_between("__SF_SS_BEGIN__\n", "__SF_PORTS_END__");
    out
}

impl Core {
    /// Discover active listening dev ports for `session_id` on local or SSH hosts.
    pub async fn session_ports(
        &self,
        session_id: &SessionId,
        force_refresh: bool,
    ) -> Result<SessionPortsResponse, ApiError> {
        let now_ms = id::now_ms();
        if !force_refresh {
            if let Some(cached) = lock(&self.inner.ports_cache).get(session_id, now_ms) {
                return Ok(cached);
            }
        }

        let session = {
            let st = lock(&self.inner.state);
            st.sessions.get(session_id).cloned()
        }
        .ok_or_else(|| ApiError::not_found(format!("session {session_id} not found")))?;

        let host_id = session.effective_host_id().to_string();
        let is_remote = !session.is_local_host();

        if session.state == SessionState::Ended || session.state == SessionState::Suspended {
            let empty = SessionPortsResponse {
                session_id: session_id.as_str().to_string(),
                host_id,
                is_remote,
                ssh_target: None,
                ports: Vec::new(),
            };
            lock(&self.inner.ports_cache).insert(session_id.clone(), now_ms, empty.clone());
            return Ok(empty);
        }

        let raw_pane_opt = session
            .pane
            .as_ref()
            .map(PaneId::as_str)
            .map(|p| strip_host_colon_prefix(p, &host_id).to_string())
            .filter(|p| !p.is_empty());

        let (probe, ssh_target, ssh_port_override) = if !is_remote {
            let tmux_bin = self.inner.cfg.tmux_bin().to_string();
            let tmux_sock = self.inner.cfg.tmux_socket();
            let local_pane = raw_pane_opt.clone();
            let script = build_probe_shell_script(
                &tmux_bin,
                tmux_sock.as_deref(),
                local_pane.as_deref(),
                false,
            );
            let mut raw = tokio::task::spawn_blocking(move || {
                LocalExec::with_timeout(PORTS_PROBE_TIMEOUT)
                    .run_shell_bytes(&script, None, PORTS_PROBE_TIMEOUT)
                    .map(|b| parse_probe_shell_output(&String::from_utf8_lossy(&b.stdout)))
            })
            .await
            .map_err(|e| ApiError::internal(format!("local ports probe join: {e}")))?
            .map_err(|e| ApiError::internal(format!("local ports probe failed: {e}")))?;

            if let Some(ref pane_id) = session.pane {
                if let Ok(pv) = self
                    .capture_pane(pane_id, CaptureRequest::tail(TERMINAL_SCAN_LINES))
                    .await
                {
                    raw.scrollback = pv.text;
                }
            }
            (raw, None, None)
        } else {
            let (remote_exec, target) =
                build_remote_exec_for_host(self, &host_id, PORTS_PROBE_TIMEOUT)?;
            let node_cfg = self.inner.cfg.nodes.iter().find(|n| n.id.trim() == host_id);
            let tmux_bin = node_cfg
                .map(|n| n.tmux_bin.clone())
                .unwrap_or_else(|| "tmux".to_string());
            let tmux_sock = node_cfg
                .map(|n| n.tmux_socket.trim().to_string())
                .filter(|s| !s.is_empty());
            let ssh_port = node_cfg.and_then(|n| extract_ssh_port_flag(&n.ssh_args));
            let local_pane = raw_pane_opt.clone();
            let script = build_probe_shell_script(
                &tmux_bin,
                tmux_sock.as_deref(),
                local_pane.as_deref(),
                true,
            );

            let out = tokio::task::spawn_blocking(move || {
                remote_exec.run_shell_bytes(&script, None, PORTS_PROBE_TIMEOUT)
            })
            .await
            .map_err(|e| ApiError::internal(format!("remote ports probe join: {e}")))?
            .map_err(|e| {
                ApiError::new(
                    ErrorCode::Unavailable,
                    format!("remote {host_id} ports probe failed: {e}"),
                )
            })?;

            if out.exit_code == Some(255) {
                return Err(ApiError::new(
                    ErrorCode::Unavailable,
                    format!("remote {host_id} connection failed: {}", out.stderr.trim()),
                ));
            }
            let mut raw = parse_probe_shell_output(&String::from_utf8_lossy(&out.stdout));
            if raw.scrollback.is_empty() {
                if let Some(ref pane_id) = session.pane {
                    if let Ok(pv) = self
                        .capture_pane(pane_id, CaptureRequest::tail(TERMINAL_SCAN_LINES))
                        .await
                    {
                        raw.scrollback = pv.text;
                    }
                }
            }
            (raw, target, ssh_port)
        };

        let ports = resolve_detected_ports(
            probe.pane_pid,
            &probe.ps_out,
            &probe.lsof_out,
            &probe.ss_out,
            &probe.scrollback,
            session.last_message.as_deref(),
            is_remote,
            ssh_target.as_deref(),
            ssh_port_override,
        );

        let resp = SessionPortsResponse {
            session_id: session_id.as_str().to_string(),
            host_id,
            is_remote,
            ssh_target,
            ports,
        };
        lock(&self.inner.ports_cache).insert(session_id.clone(), id::now_ms(), resp.clone());
        Ok(resp)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_macos_lsof_ipv4_ipv6_and_wildcard_listeners() {
        let sample = concat!(
            "COMMAND     PID  USER   FD   TYPE             DEVICE SIZE/OFF NODE NAME\n",
            "node      48210 wujie   21u  IPv4 0x1234567890      0t0  TCP 127.0.0.1:5173 (LISTEN)\n",
            "node      48210 wujie   22u  IPv6 0x1234567891      0t0  TCP [::1]:5173 (LISTEN)\n",
            "starfane  12900 wujie    9u  IPv4 0x1234567892      0t0  TCP *:7878 (LISTEN)\n",
            "Code\\x20H 99102 wujie   14u  IPv4 0x1234567893      0t0  TCP 0.0.0.0:3000 (LISTEN)\n",
        );
        let parsed = parse_lsof_listeners(sample);
        assert_eq!(parsed.len(), 4);
        assert_eq!(parsed[0].port, 5173);
        assert_eq!(parsed[0].bind_addr, "127.0.0.1");
        assert_eq!(parsed[0].pid, Some(48210));
        assert_eq!(parsed[0].process.as_deref(), Some("node"));

        assert_eq!(parsed[1].bind_addr, "::1");
        assert_eq!(parsed[2].port, 7878);
        assert_eq!(parsed[2].bind_addr, "*");
        assert_eq!(parsed[3].port, 3000);
        assert_eq!(parsed[3].process.as_deref(), Some("Code H"));
    }

    #[test]
    fn parses_linux_ss_listeners_with_and_without_users_column() {
        let sample = concat!(
            "State  Recv-Q Send-Q Local Address:Port  Peer Address:Port Process\n",
            "LISTEN 0      511        127.0.0.1:5173       0.0.0.0:*    users:((\"node\",pid=22100,fd=18))\n",
            "LISTEN 0      4096   [::ffff:0.0.0.0]:8000      [::]:*    users:((\"uvicorn\",pid=31002,fd=6))\n",
            "LISTEN 0      4096      0.0.0.0%eth0:8080     0.0.0.0:*\n",
        );
        let parsed = parse_ss_listeners(sample);
        assert_eq!(parsed.len(), 3);
        assert_eq!(parsed[0].port, 5173);
        assert_eq!(parsed[0].bind_addr, "127.0.0.1");
        assert_eq!(parsed[0].pid, Some(22100));
        assert_eq!(parsed[0].process.as_deref(), Some("node"));

        assert_eq!(parsed[1].port, 8000);
        assert_eq!(parsed[1].bind_addr, "0.0.0.0");
        assert_eq!(parsed[1].pid, Some(31002));
        assert_eq!(parsed[1].process.as_deref(), Some("uvicorn"));

        assert_eq!(parsed[2].port, 8080);
        assert_eq!(parsed[2].bind_addr, "0.0.0.0");
        assert_eq!(parsed[2].pid, None);
    }

    #[test]
    fn extracts_ansi_colored_vite_and_https_dev_urls() {
        let term = concat!(
            "  \x1b[32m➜\x1b[39m  \x1b[1mLocal\x1b[22m:   \x1b[36mhttp://localhost:\x1b[1m5173\x1b[22m/app/\x1b[39m\n",
            "  \x1b[32m➜\x1b[39m  Network: https://10.144.144.8:8443/dashboard)\n",
            "  Malformed CJK delimiters: http://（测试） https://】中文:3000 http://中文:9000\n",
            "  External docs: https://github.com/starlitxiling/starfane\n",
        );
        let urls = extract_http_port_urls(term);
        assert_eq!(urls.len(), 2);
        assert_eq!(urls[0].port, 5173);
        assert_eq!(urls[0].protocol, "http");
        assert_eq!(urls[0].host, "localhost");
        assert_eq!(urls[0].path, "/app/");

        assert_eq!(urls[1].port, 8443);
        assert_eq!(urls[1].protocol, "https");
        assert_eq!(urls[1].host, "10.144.144.8");
        assert_eq!(urls[1].path, "/dashboard");
    }

    #[test]
    fn resolves_tree_vs_terminal_ports_filters_internal_ipc_and_formats_remote_tunnels() {
        let ps = concat!(
            " 1000     1 /bin/zsh\n",
            " 1010  1000 /Users/wujie/.local/bin/agy\n",
            " 1020  1010 /opt/homebrew/bin/node\n",
            " 9999     1 /usr/bin/docker-proxy\n",
        );
        let lsof = concat!(
            "COMMAND  PID  USER FD TYPE DEVICE SIZE/OFF NODE NAME\n",
            "agy     1010 wujie 10u IPv4 0x1 0t0 TCP 127.0.0.1:50737 (LISTEN)\n",
            "node    1020 wujie 21u IPv4 0x2 0t0 TCP 127.0.0.1:5173 (LISTEN)\n",
            "node    1020 wujie 22u IPv4 0x3 0t0 TCP *:3000 (LISTEN)\n",
            "docker  9999 wujie  8u IPv4 0x4 0t0 TCP 0.0.0.0:8080 (LISTEN)\n",
            "other   8888 wujie  9u IPv4 0x5 0t0 TCP 127.0.0.1:9999 (LISTEN)\n",
        );
        let scrollback = concat!(
            "Vite ready at http://localhost:5173/\n",
            "Docker API ready at http://127.0.0.1:8080/health\n",
            "Stale dead server http://localhost:4444/ (no longer listening)\n",
        );

        let remote_ports = resolve_detected_ports(
            Some(1000),
            ps,
            lsof,
            "",
            scrollback,
            None,
            true,
            Some("wujie@10.144.144.2"),
            None,
        );

        // Expect:
        // - 50737 (agy internal IPC) filtered out!
        // - 9999 (unrelated PID, not in scrollback) filtered out!
        // - 4444 (in scrollback, but NOT listening) filtered out!
        // - 5173 (`process_tree+url`, remote loopback -> ssh tunnel cmd)
        // - 3000 (`process_tree`, wildcard `*` -> direct preview on 10.144.144.2:3000)
        // - 8080 (`terminal_url`, listening via docker-proxy -> direct preview on 10.144.144.2:8080)
        assert_eq!(remote_ports.len(), 3);

        assert_eq!(remote_ports[0].port, 5173);
        assert_eq!(remote_ports[0].source, "process_tree+url");
        assert!(remote_ports[0].local_only);
        assert_eq!(
            remote_ports[0].ssh_tunnel_cmd.as_deref(),
            Some("ssh -NL 5173:127.0.0.1:5173 wujie@10.144.144.2")
        );

        assert_eq!(remote_ports[1].port, 3000);
        assert_eq!(remote_ports[1].source, "process_tree");
        assert!(!remote_ports[1].local_only);
        assert_eq!(
            remote_ports[1].preview_url.as_deref(),
            Some("http://10.144.144.2:3000/")
        );

        assert_eq!(remote_ports[2].port, 8080);
        assert_eq!(remote_ports[2].source, "terminal_url");
        assert!(!remote_ports[2].local_only);
        assert_eq!(
            remote_ports[2].preview_url.as_deref(),
            Some("http://10.144.144.2:8080/health")
        );
    }

    #[test]
    fn build_probe_shell_script_uses_minus_l_for_socket_name_and_minus_s_for_path() {
        let named = build_probe_shell_script("tmux", Some("starfane_dev"), Some("%3"), true);
        assert!(named.contains("'tmux' -L 'starfane_dev' display-message"));
        assert!(named.contains("'tmux' -L 'starfane_dev' capture-pane"));

        let path_sock = build_probe_shell_script(
            "tmux",
            Some("/tmp/tmux-1000/custom.sock"),
            Some("%3"),
            false,
        );
        assert!(path_sock.contains("'tmux' -S '/tmp/tmux-1000/custom.sock' display-message"));

        // Headless Chrome / Chromium CDP debugging sockets are suppressed unless explicitly printed as URLs.
        assert!(is_internal_harness_ipc(Some("Google Chrome"), 53325));
        assert!(is_internal_harness_ipc(Some("Google Chrome Helper"), 53325));
        assert!(is_internal_harness_ipc(Some("headless_shell"), 9222));
        assert!(!is_internal_harness_ipc(Some("node"), 5173));
    }
}
