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
const TERMINAL_SCAN_LINES: usize = 120;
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
    other_pane_pids: Vec<u32>,
    ps_out: String,
    lsof_out: String,
    ss_out: String,
    cwd_out: String,
    ips_out: String,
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

fn parse_comm_from_args(raw_cmd: &str) -> String {
    let trimmed = raw_cmd.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    // Preserve `.app/Contents/MacOS/<Binary Name>` which frequently contains spaces on macOS.
    if let Some(pos) = trimmed.find(".app/Contents/MacOS/") {
        let after = &trimmed[pos + ".app/Contents/MacOS/".len()..];
        let name = after
            .split(" --")
            .next()
            .unwrap_or(after)
            .split(" -")
            .next()
            .unwrap_or(after)
            .trim();
        return normalize_comm_basename(name);
    }
    let first = trimmed.split_whitespace().next().unwrap_or(trimmed);
    normalize_comm_basename(first)
}

#[derive(Debug, Default)]
struct PsTreeInfo {
    children: HashMap<u32, Vec<u32>>,
    comms: HashMap<u32, String>,
    args: HashMap<u32, String>,
}

fn parse_ps_tree_with_args(ps_out: &str) -> PsTreeInfo {
    let mut info = PsTreeInfo::default();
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
        let rest_raw: Vec<&str> = it.collect();
        let full_args = rest_raw.join(" ").replace("\\x20", " ");
        let comm = parse_comm_from_args(&full_args);
        if !comm.is_empty() {
            info.comms.insert(pid, comm);
        }
        if !full_args.is_empty() {
            info.args.insert(pid, full_args);
        }
        if pid != ppid {
            info.children.entry(ppid).or_default().push(pid);
        }
    }
    info
}

/// Parse `ps -eo pid=,ppid=,args=` (or `comm=`) output into `(children_by_ppid, comm_by_pid)`.
pub fn parse_ps_tree(ps_out: &str) -> (HashMap<u32, Vec<u32>>, HashMap<u32, String>) {
    let info = parse_ps_tree_with_args(ps_out);
    (info.children, info.comms)
}

fn parse_lsof_cwds(cwd_out: &str) -> HashMap<u32, String> {
    let mut cwds = HashMap::new();
    let mut cur_pid: Option<u32> = None;
    for line in cwd_out.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(pid_s) = trimmed.strip_prefix('p') {
            cur_pid = pid_s.trim().parse::<u32>().ok().filter(|&p| p > 0);
        } else if let Some(path_s) = trimmed.strip_prefix('n') {
            if let Some(pid) = cur_pid {
                let norm = path_s.trim().trim_end_matches('/');
                if !norm.is_empty() {
                    cwds.insert(pid, norm.to_string());
                }
            }
        } else if let Some((pid_s, path_s)) = trimmed.split_once('\t') {
            if let Ok(pid) = pid_s.trim().parse::<u32>() {
                let norm = path_s.trim().trim_end_matches('/');
                if pid > 0 && !norm.is_empty() {
                    cwds.insert(pid, norm.to_string());
                }
            }
        }
    }
    cwds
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

fn is_valid_fqdn_domain(h: &str) -> bool {
    if h.len() > 253 || !h.contains('.') || h.starts_with('.') || h.ends_with('.') {
        return false;
    }
    let labels: Vec<&str> = h.split('.').collect();
    if labels.len() < 2 {
        return false;
    }
    let Some(tld) = labels.last() else {
        return false;
    };
    if tld.len() < 2 || !tld.chars().all(|c| c.is_ascii_alphabetic()) {
        return false;
    }
    labels.iter().all(|lbl| {
        !lbl.is_empty()
            && !lbl.starts_with('-')
            && !lbl.ends_with('-')
            && lbl.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
    })
}

fn is_supported_url_host(host: &str) -> bool {
    let h = host.trim();
    if h.eq_ignore_ascii_case("localhost") || is_valid_ipv4_literal(h) || is_valid_fqdn_domain(h) {
        return true;
    }
    if let Some(v6) = h.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        return !v6.is_empty()
            && v6.contains(':')
            && v6.chars().all(|c| c.is_ascii_hexdigit() || c == ':');
    }
    false
}

fn is_sensitive_or_non_dev_url(url_body: &str) -> bool {
    let lower = url_body.to_ascii_lowercase();
    lower.contains("token=")
        || lower.contains("secret=")
        || lower.contains("password=")
        || lower.contains("apikey=")
        || lower.contains("api_key=")
        || lower.contains("/subscribe")
}

fn normalize_preview_path(raw: &str) -> String {
    if raw.is_empty() || raw == "/" || raw == "/api" || raw.starts_with("/api/") {
        "/".to_string()
    } else {
        raw.to_string()
    }
}

/// Extract explicit `http(s)://(localhost|<ip>|<fqdn>):<port>[/path]` hints from text.
pub fn extract_http_port_urls(raw_text: &str) -> Vec<ExtractedUrlHint> {
    let clean = strip_ansi_codes(raw_text);
    let mut results: Vec<ExtractedUrlHint> = Vec::new();
    let mut seen_keys: HashSet<(u16, String)> = HashSet::new();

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
                        || !c.is_ascii()
                        || matches!(c, '"' | '\'' | '`' | ')' | '>' | '<' | ',' | ';')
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
                if is_supported_url_host(host) && !is_sensitive_or_non_dev_url(url_body) {
                    if let Ok(port) = port_str.parse::<u16>() {
                        if port > 0 {
                            let path = normalize_preview_path(path_raw);
                            let host_key = host.to_ascii_lowercase();
                            let candidate = ExtractedUrlHint {
                                protocol: protocol.to_string(),
                                host: host.to_string(),
                                port,
                                path,
                            };
                            if let Some(pos_existing) = results
                                .iter()
                                .position(|u| u.port == port && u.host.eq_ignore_ascii_case(host))
                            {
                                // Prefer root `/` preview URLs over non-root paths; otherwise keep newer URL.
                                let keep_existing_root =
                                    results[pos_existing].path == "/" && candidate.path != "/";
                                if !keep_existing_root {
                                    results[pos_existing] = candidate;
                                }
                            } else if seen_keys.insert((port, host_key)) {
                                results.push(candidate);
                            }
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

    results.sort_by(|a, b| a.port.cmp(&b.port).then_with(|| a.host.cmp(&b.host)));
    results
}

/// Filter out internal agent-CLI, IDE, browser debug, proxy, OS daemon, and LSP/MCP IPC sockets
/// so non-dev background listeners never masquerade as active web dev servers.
#[cfg(test)]
fn is_internal_harness_ipc(process_name: Option<&str>, _port: u16) -> bool {
    is_non_dev_listener(process_name, None)
}

fn is_non_dev_listener(process_name: Option<&str>, full_args: Option<&str>) -> bool {
    if let Some(proc_raw) = process_name {
        let lower = proc_raw.to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "agy"
                | "antigravity"
                | "claude"
                | "codex"
                | "tmux"
                | "zellij"
                | "sshd"
                | "mosh-server"
                | "git"
                | "google"
                | "google chrome"
                | "chromium"
                | "chrome"
                | "headless_shell"
                | "chromedriver"
                | "msedge"
                | "code"
                | "code helper"
                | "cursor"
                | "cursor helper"
                | "electron"
                | "gost"
                | "clash"
                | "clash-ver"
                | "clash-verge"
                | "clash-meta"
                | "mihomo"
                | "v2ray"
                | "xray"
                | "sing-box"
                | "privoxy"
                | "polipo"
                | "sslocal"
                | "surge"
                | "controlce"
                | "controlcenter"
                | "rapportd"
                | "airplayxpchelper"
                | "mdnsresponder"
                | "feishu"
                | "lark"
                | "larkshell"
                | "wechat"
                | "quarkcloud"
                | "leigod-au"
                | "mumuplaye"
                | "mumuplayer"
                | "airhand"
                | "ipnextens"
                | "tailscaled"
                | "easytier-core"
        ) || lower.starts_with("language_server")
            || lower.starts_with("google chrome")
            || lower.starts_with("chromium")
            || lower.starts_with("code helper")
            || lower.starts_with("cursor helper")
        {
            return true;
        }
        if lower == "ssh" {
            let has_local_fwd = full_args.is_some_and(|a| {
                a.split_whitespace().any(|arg| {
                    arg.starts_with('-')
                        && !arg.starts_with("--")
                        && arg.contains('L')
                        && !arg.contains('D')
                })
            });
            let is_socks = full_args.is_some_and(|a| {
                a.split_whitespace()
                    .any(|arg| arg.starts_with('-') && !arg.starts_with("--") && arg.contains('D'))
            });
            if !has_local_fwd || is_socks {
                return true;
            }
        }
    }
    if let Some(args) = full_args {
        let alower = args.to_ascii_lowercase();
        if alower.contains(" --stdio")
            || alower.contains("--remote-debugging-port")
            || alower.contains(" --headless")
            || alower.contains("playwright-mcp")
            || alower.contains("chrome-devtools-mcp")
            || alower.contains("modelcontextprotocol")
            || alower.contains("/mcp-server")
            || alower.contains("/mcp_server")
            || alower.contains("rust-analyzer")
            || alower.contains("typescript-language-server")
            || alower.contains("pyright")
            || alower.contains("gopls")
            || alower.contains("clangd")
            || alower.contains(".antigravity-cli/")
            || alower.contains("larkshell/sandbox_runtime")
        {
            return true;
        }
    }
    false
}

fn is_specific_project_dir(dir: &str) -> bool {
    let norm = dir.trim().trim_end_matches('/');
    if norm.is_empty() || norm == "/" || norm.ends_with("/.agent_session") {
        return false;
    }
    // Reject bare `/Users/<name>` or `/home/<name>` so unrelated daemon services with cwd=$HOME never leak.
    let comps: Vec<&str> = norm.split('/').filter(|s| !s.is_empty()).collect();
    !(comps.len() <= 2 && matches!(comps.first().copied(), Some("Users" | "home")))
}

fn is_cwd_within_project(proc_cwd: &str, project_roots: &[&str]) -> bool {
    let p_norm = proc_cwd.trim().trim_end_matches('/');
    if p_norm.is_empty() {
        return false;
    }
    for &root in project_roots {
        if !is_specific_project_dir(root) {
            continue;
        }
        let r_norm = root.trim().trim_end_matches('/');
        if p_norm == r_norm || p_norm.starts_with(&format!("{r_norm}/")) {
            return true;
        }
    }
    false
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

fn is_bare_single_label_alias(host: &str) -> bool {
    let h = host.trim();
    !h.is_empty() && !h.contains('.') && !h.contains(':')
}

fn is_non_loopback_routable_ip(ip: &str) -> bool {
    let clean = ip
        .trim()
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(ip.trim());
    if clean.is_empty() || is_loopback_bind(clean) {
        return false;
    }
    if clean.starts_with("169.254.") || clean.starts_with("fe80:") || clean.starts_with("0.") {
        return false;
    }
    is_valid_ipv4_literal(clean) || clean.contains(':')
}

/// Extract the effective `hostname` line from `ssh -G <target>` output.
pub(crate) fn parse_ssh_g_hostname(stdout: &str) -> Option<String> {
    for line in stdout.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("hostname ") {
            let val = rest.trim();
            if let Some(host) = extract_ssh_host_part(val) {
                return Some(host);
            }
        }
    }
    None
}

/// Resolve an SSH `Host` alias (such as `mac-xiling` in `~/.ssh/config`) to its browser-reachable
/// `HostName` (e.g. `10.144.144.2`) via local `ssh -G` (zero network I/O).
fn resolve_ssh_preview_host(
    ssh_bin: &str,
    ssh_target: &str,
    ssh_args: &[String],
) -> Option<String> {
    let target = ssh_target.trim();
    if target.is_empty() || target.starts_with('-') {
        return None;
    }
    let raw_host = extract_ssh_host_part(target)?;
    if is_valid_ipv4_literal(&raw_host) || raw_host.contains(':') {
        return Some(raw_host);
    }
    let bin = if ssh_bin.trim().is_empty() {
        "ssh"
    } else {
        ssh_bin.trim()
    };
    let mut cmd = std::process::Command::new(bin);
    // Preserve explicit `-F <config>` overrides from node `ssh_args` when evaluating `ssh -G`.
    let mut i = 0;
    while i < ssh_args.len() {
        if ssh_args[i] == "-F" && i + 1 < ssh_args.len() {
            cmd.arg("-F").arg(&ssh_args[i + 1]);
            i += 2;
            continue;
        }
        if let Some(rest) = ssh_args[i].strip_prefix("-F") {
            if !rest.is_empty() {
                cmd.arg(&ssh_args[i]);
            }
        }
        i += 1;
    }
    cmd.arg("-G")
        .arg("--")
        .arg(target)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    match cmd.output() {
        Ok(out) if out.status.success() => {
            let stdout = String::from_utf8_lossy(&out.stdout);
            parse_ssh_g_hostname(&stdout).or(Some(raw_host))
        }
        _ => Some(raw_host),
    }
}

fn pick_remote_preview_host(
    concrete_bind: Option<&str>,
    resolved_ssh_host: Option<&str>,
    ssh_alias_host: Option<&str>,
    url_hint: Option<&ExtractedUrlHint>,
    remote_local_ips: &HashSet<String>,
) -> Option<String> {
    if let Some(ip) = concrete_bind {
        return Some(format_url_host(ip));
    }
    if let Some(h) = resolved_ssh_host.filter(|h| !h.is_empty() && !is_bare_single_label_alias(h)) {
        return Some(format_url_host(h));
    }
    if let Some(u) = url_hint {
        let uh = u
            .host
            .trim()
            .strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .unwrap_or(u.host.trim());
        if is_non_loopback_routable_ip(uh) && remote_local_ips.contains(uh) {
            return Some(format_url_host(uh));
        }
    }
    let mut candidate_v4: Vec<&str> = remote_local_ips
        .iter()
        .map(String::as_str)
        .filter(|ip| is_valid_ipv4_literal(ip) && is_non_loopback_routable_ip(ip))
        .collect();
    candidate_v4.sort_unstable();
    if let Some(ip) = candidate_v4.first() {
        return Some(format_url_host(ip));
    }
    resolved_ssh_host
        .or(ssh_alias_host)
        .filter(|h| !h.is_empty())
        .map(format_url_host)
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

#[cfg(test)]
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
    resolve_detected_ports_with_context(
        pane_pid,
        &[],
        ps_out,
        lsof_out,
        ss_out,
        "",
        &[],
        scrollback,
        last_message,
        is_remote,
        ssh_target,
        ssh_port_override,
    )
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn resolve_detected_ports_with_context(
    pane_pid: Option<u32>,
    other_pane_pids: &[u32],
    ps_out: &str,
    lsof_out: &str,
    ss_out: &str,
    cwd_out: &str,
    project_roots: &[&str],
    scrollback: &str,
    last_message: Option<&str>,
    is_remote: bool,
    ssh_target: Option<&str>,
    ssh_port_override: Option<u16>,
) -> Vec<DetectedPort> {
    let empty_ips = HashSet::new();
    resolve_detected_ports_with_hosts(
        pane_pid,
        other_pane_pids,
        ps_out,
        lsof_out,
        ss_out,
        cwd_out,
        project_roots,
        scrollback,
        last_message,
        is_remote,
        ssh_target,
        None,
        &empty_ips,
        ssh_port_override,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn resolve_detected_ports_with_hosts(
    pane_pid: Option<u32>,
    other_pane_pids: &[u32],
    ps_out: &str,
    lsof_out: &str,
    ss_out: &str,
    cwd_out: &str,
    project_roots: &[&str],
    scrollback: &str,
    last_message: Option<&str>,
    is_remote: bool,
    ssh_target: Option<&str>,
    resolved_remote_host: Option<&str>,
    remote_local_ips: &HashSet<String>,
    ssh_port_override: Option<u16>,
) -> Vec<DetectedPort> {
    let ps_info = parse_ps_tree_with_args(ps_out);
    let tree_pids = pane_pid
        .map(|root| collect_descendant_pids(root, &ps_info.children))
        .unwrap_or_default();
    let mut other_tree_pids = HashSet::new();
    for &opid in other_pane_pids {
        if Some(opid) == pane_pid {
            continue;
        }
        other_tree_pids.extend(collect_descendant_pids(opid, &ps_info.children));
    }
    other_tree_pids.retain(|pid| !tree_pids.contains(pid));
    let pid_cwds = parse_lsof_cwds(cwd_out);

    let mut raw_listeners = parse_lsof_listeners(lsof_out);
    raw_listeners.extend(parse_ss_listeners(ss_out));

    // Enrich listener process names from full `ps -eo pid=,ppid=,args=` basenames when available.
    for l in &mut raw_listeners {
        if let Some(pid) = l.pid {
            if let Some(ps_comm) = ps_info.comms.get(&pid) {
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
        let cwd_listener = if tree_listener.is_none() && !project_roots.is_empty() {
            listeners.iter().find(|l| {
                l.pid
                    .and_then(|p| pid_cwds.get(&p))
                    .is_some_and(|c| is_cwd_within_project(c, project_roots))
            })
        } else {
            None
        };
        let matched_proc = tree_listener.or(cwd_listener);
        let in_scope = matched_proc.is_some();

        if !in_scope && url_hint.is_none() {
            continue;
        }

        // Prevent cross-session port theft: if this port is ONLY matched via URL text in chat/scrollback
        // (not owned by this pane's process tree or project directory), reject it whenever another
        // live session pane owns the listening PID OR the listener lives inside a different project dir.
        if !in_scope {
            let owned_by_other_pane = listeners
                .iter()
                .any(|l| l.pid.is_some_and(|p| other_tree_pids.contains(&p)));
            let listener_project_cwds: Vec<&str> = listeners
                .iter()
                .filter_map(|l| l.pid.and_then(|p| pid_cwds.get(&p)).map(String::as_str))
                .filter(|c| is_specific_project_dir(c))
                .collect();
            let disjoint_project_cwd = !listener_project_cwds.is_empty()
                && !listener_project_cwds
                    .iter()
                    .any(|c| is_cwd_within_project(c, project_roots));
            if owned_by_other_pane || disjoint_project_cwd {
                continue;
            }
        }

        let primary = matched_proc.unwrap_or(&listeners[0]);
        let primary_args = primary
            .pid
            .and_then(|p| ps_info.args.get(&p))
            .map(String::as_str);
        if is_non_dev_listener(primary.process.as_deref(), primary_args) {
            continue;
        }

        // Determine effective bind_addr & loopback exclusivity across dual-stack sockets.
        let non_loopback = listeners.iter().find(|l| !is_loopback_bind(&l.bind_addr));
        let has_loopback_or_wildcard = listeners.iter().any(|l| {
            is_loopback_bind(&l.bind_addr) || matches!(l.bind_addr.as_str(), "*" | "0.0.0.0" | "::")
        });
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
            let concrete_bind = (!has_loopback_or_wildcard
                && !matches!(bind_addr.as_str(), "*" | "0.0.0.0" | "::"))
            .then_some(bind_addr.as_str());
            let host = if let Some(ip) = concrete_bind {
                format_url_host(ip)
            } else if url_hint.is_some_and(|u| u.host.eq_ignore_ascii_case("localhost")) {
                "localhost".to_string()
            } else {
                "127.0.0.1".to_string()
            };
            Some(format!("{protocol}://{host}:{port}{path}"))
        } else if !local_only {
            let concrete_bind = (!matches!(bind_addr.as_str(), "*" | "0.0.0.0" | "::"))
                .then_some(bind_addr.as_str());
            pick_remote_preview_host(
                concrete_bind,
                resolved_remote_host,
                remote_host.as_deref(),
                url_hint,
                remote_local_ips,
            )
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

        let source = match (in_scope, url_hint.is_some()) {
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
                    "printf '__SF_OTHER_PANES_BEGIN__\\n'\n",
                    "{tmux_cmd} list-panes -a -F '#{{pane_id}}\t#{{pane_pid}}' 2>/dev/null || true\n",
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
            "ps -eo pid=,ppid=,args= 2>/dev/null | cut -c1-240 | head -c 524288\n",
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
            "printf '\\n__SF_CWD_BEGIN__\\n'\n",
            "if command -v lsof >/dev/null 2>&1; then\n",
            "  if [ -n \"$_uid\" ]; then\n",
            "    lsof -Pan -a -u \"$_uid\" -d cwd -F pn 2>/dev/null | head -c 131072\n",
            "  else\n",
            "    lsof -Pan -d cwd -F pn 2>/dev/null | head -c 131072\n",
            "  fi\n",
            "elif [ -d /proc ]; then\n",
            "  for _p in /proc/[0-9]*; do\n",
            "    _pid=${{_p#/proc/}}\n",
            "    _c=$(readlink \"$_p/cwd\" 2>/dev/null || true)\n",
            "    [ -n \"$_c\" ] && printf 'p%s\\nn%s\\n' \"$_pid\" \"$_c\"\n",
            "  done | head -c 131072\n",
            "fi\n",
            "printf '\\n__SF_IPS_BEGIN__\\n'\n",
            "(hostname -I 2>/dev/null || true; ifconfig 2>/dev/null | sed -n 's/.*inet \\([0-9.]*\\).*/\\1/p' || true)\n",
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
    let other_panes_block = extract_between("__SF_OTHER_PANES_BEGIN__\n", "__SF_SCROLL_BEGIN__");
    for line in other_panes_block.lines() {
        if let Some((_, pid_s)) = line.trim().split_once('\t') {
            if let Ok(pid) = pid_s.trim().parse::<u32>() {
                if pid > 0 && Some(pid) != out.pane_pid && !out.other_pane_pids.contains(&pid) {
                    out.other_pane_pids.push(pid);
                }
            }
        }
    }
    out.scrollback = extract_between("__SF_SCROLL_BEGIN__\n", "__SF_PS_BEGIN__");
    out.ps_out = extract_between("__SF_PS_BEGIN__\n", "__SF_LSOF_BEGIN__");
    out.lsof_out = extract_between("__SF_LSOF_BEGIN__\n", "__SF_SS_BEGIN__");
    out.ss_out = extract_between("__SF_SS_BEGIN__\n", "__SF_CWD_BEGIN__");
    out.cwd_out = extract_between("__SF_CWD_BEGIN__\n", "__SF_IPS_BEGIN__");
    out.ips_out = extract_between("__SF_IPS_BEGIN__\n", "__SF_PORTS_END__");
    out
}

fn parse_local_ips(ips_out: &str) -> HashSet<String> {
    let mut set = HashSet::new();
    for tok in ips_out.split_whitespace() {
        let clean = tok.trim();
        if is_valid_ipv4_literal(clean) || clean.contains(':') {
            set.insert(clean.to_string());
        }
    }
    set
}

fn is_local_host_ref(host: &str, local_ips: &HashSet<String>) -> bool {
    let h = host.trim();
    let lower = h.to_ascii_lowercase();
    if lower == "localhost"
        || lower == "0.0.0.0"
        || lower == "::"
        || lower == "[::]"
        || lower == "::1"
        || lower == "[::1]"
        || lower.starts_with("127.")
    {
        return true;
    }
    let stripped = h
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(h);
    local_ips.contains(stripped)
}

fn build_combined_url_text(scrollback: &str, last_message: Option<&str>) -> String {
    let mut combined =
        String::with_capacity(scrollback.len() + last_message.map_or(0, str::len) + 2);
    combined.push_str(scrollback);
    if let Some(msg) = last_message {
        combined.push('\n');
        combined.push_str(msg);
    }
    combined
}

/// Collect candidate cloud/remote-hosted HTTP(S) endpoints mentioned in session output/transcript
/// whose host is not local to the session host.
pub(crate) fn collect_remote_url_candidates(
    scrollback: &str,
    last_message: Option<&str>,
    local_ips: &HashSet<String>,
) -> Vec<ExtractedUrlHint> {
    let combined = build_combined_url_text(scrollback, last_message);
    let mut candidates: Vec<ExtractedUrlHint> = extract_http_port_urls(&combined)
        .into_iter()
        .filter(|h| !is_local_host_ref(&h.host, local_ips))
        .collect();
    if candidates.len() > 8 {
        candidates.truncate(8);
    }
    candidates
}

async fn probe_reachable_remote_candidates_local(
    candidates: &[ExtractedUrlHint],
) -> HashSet<(String, u16)> {
    let mut reachable = HashSet::new();
    let mut set = tokio::task::JoinSet::new();
    for hint in candidates {
        let host = hint.host.clone();
        let connect_host = host
            .strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .unwrap_or(&host)
            .to_string();
        let port = hint.port;
        set.spawn(async move {
            let ok = tokio::time::timeout(
                Duration::from_millis(650),
                tokio::net::TcpStream::connect((connect_host.as_str(), port)),
            )
            .await
            .is_ok_and(|res| res.is_ok());
            (host, port, ok)
        });
    }
    while let Some(res) = set.join_next().await {
        if let Ok((host, port, true)) = res {
            reachable.insert((host.to_ascii_lowercase(), port));
        }
    }
    reachable
}

fn append_reachable_remote_ports(
    ports: &mut Vec<DetectedPort>,
    candidates: &[ExtractedUrlHint],
    reachable: &HashSet<(String, u16)>,
) {
    for hint in candidates {
        let key = (hint.host.to_ascii_lowercase(), hint.port);
        if !reachable.contains(&key) {
            continue;
        }
        let already = ports
            .iter()
            .any(|p| p.port == hint.port && p.bind_addr.eq_ignore_ascii_case(&hint.host));
        if already {
            continue;
        }
        let url = format!(
            "{}://{}:{}{}",
            hint.protocol,
            format_url_host(&hint.host),
            hint.port,
            hint.path
        );
        ports.push(DetectedPort {
            port: hint.port,
            bind_addr: hint.host.clone(),
            pid: None,
            process: None,
            protocol: hint.protocol.clone(),
            local_only: false,
            preview_url: Some(url),
            ssh_tunnel_cmd: None,
            source: "remote_url".to_string(),
        });
    }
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

        let mut remote_exec_opt = None;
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
            remote_exec_opt = Some(remote_exec.clone());
            let node_cfg = self.node_config_for(&host_id);
            let tmux_bin = node_cfg
                .as_ref()
                .map(|n| n.tmux_bin.clone())
                .unwrap_or_else(|| "tmux".to_string());
            let tmux_sock = node_cfg
                .as_ref()
                .map(|n| n.tmux_socket.trim().to_string())
                .filter(|s| !s.is_empty());
            let ssh_port = node_cfg
                .as_ref()
                .and_then(|n| extract_ssh_port_flag(&n.ssh_args));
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

        let mut url_corpus = probe.scrollback.clone();
        if let Ok(Ok(tr)) = tokio::time::timeout(
            Duration::from_millis(800),
            self.session_transcript(
                session_id,
                crate::core::transcript::TranscriptQuery::tail(150),
            ),
        )
        .await
        {
            for msg in &tr.messages {
                if !msg.text.is_empty() {
                    url_corpus.push('\n');
                    url_corpus.push_str(&msg.text);
                }
            }
        }
        let mut project_roots: Vec<&str> = Vec::new();
        if let Some(gr) = session
            .git_root
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            project_roots.push(gr);
        }
        if let Some(cw) = session
            .cwd
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if !project_roots.contains(&cw) {
                project_roots.push(cw);
            }
        }

        let local_ips = parse_local_ips(&probe.ips_out);
        let resolved_remote_host = if is_remote {
            if let Some(target) = ssh_target.clone() {
                let node_cfg = self.node_config_for(&host_id);
                let ssh_bin = node_cfg
                    .as_ref()
                    .and_then(|n| n.ssh_bin_override())
                    .unwrap_or_else(|| "ssh".to_string());
                let ssh_args = node_cfg
                    .as_ref()
                    .map(|n| n.ssh_args.clone())
                    .unwrap_or_default();
                tokio::task::spawn_blocking(move || {
                    resolve_ssh_preview_host(&ssh_bin, &target, &ssh_args)
                })
                .await
                .ok()
                .flatten()
            } else {
                None
            }
        } else {
            None
        };

        let mut ports = resolve_detected_ports_with_hosts(
            probe.pane_pid,
            &probe.other_pane_pids,
            &probe.ps_out,
            &probe.lsof_out,
            &probe.ss_out,
            &probe.cwd_out,
            &project_roots,
            &url_corpus,
            session.last_message.as_deref(),
            is_remote,
            ssh_target.as_deref(),
            resolved_remote_host.as_deref(),
            &local_ips,
            ssh_port_override,
        );

        let remote_candidates =
            collect_remote_url_candidates(&url_corpus, session.last_message.as_deref(), &local_ips);
        if !remote_candidates.is_empty() {
            let mut reachable = probe_reachable_remote_candidates_local(&remote_candidates).await;
            if is_remote && reachable.len() < remote_candidates.len() {
                if let Some(remote_exec) = remote_exec_opt {
                    let missing: Vec<(String, u16)> = remote_candidates
                        .iter()
                        .filter(|h| !reachable.contains(&(h.host.to_ascii_lowercase(), h.port)))
                        .map(|h| (h.host.clone(), h.port))
                        .collect();
                    if let Ok(Ok(res)) = tokio::task::spawn_blocking(move || {
                        let pairs: String = missing
                            .iter()
                            .filter(|(h, _)| {
                                h.chars()
                                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '[' | ']' | ':'))
                            })
                            .map(|(h, p)| {
                                let stripped = h.strip_prefix('[').and_then(|s| s.strip_suffix(']')).unwrap_or(h);
                                format!("'{stripped}:{p}'")
                            })
                            .collect::<Vec<_>>()
                            .join(" ");
                        let script = format!(
                            concat!(
                                "for _hp in {pairs}; do\n",
                                "  _h=${{_hp%:*}}; _p=${{_hp##*:}}\n",
                                "  if command -v nc >/dev/null 2>&1 && nc -z -w 1 \"$_h\" \"$_p\" 2>/dev/null; then\n",
                                "    printf '%s\\t%s\\n' \"$_h\" \"$_p\"\n",
                                "  fi\n",
                                "done\n",
                            ),
                            pairs = pairs
                        );
                        remote_exec.run_shell_bytes(&script, None, Duration::from_millis(1800))
                    })
                    .await
                    {
                        if res.exit_code == Some(0) {
                            for line in String::from_utf8_lossy(&res.stdout).lines() {
                                if let Some((h, ps)) = line.trim().split_once('\t') {
                                    if let Ok(p) = ps.trim().parse::<u16>() {
                                        reachable.insert((h.to_ascii_lowercase(), p));
                                    }
                                }
                            }
                        }
                    }
                }
            }
            append_reachable_remote_ports(&mut ports, &remote_candidates, &reachable);
        }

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

        // Headless Chrome / Chromium CDP debugging sockets are suppressed.
        assert!(is_internal_harness_ipc(Some("Google Chrome"), 53325));
        assert!(is_internal_harness_ipc(Some("Google Chrome Helper"), 53325));
        assert!(is_internal_harness_ipc(Some("headless_shell"), 9222));
        assert!(is_non_dev_listener(
            Some("node"),
            Some("node /Users/me/.npm/playwright-mcp --stdio")
        ));
        assert!(is_non_dev_listener(Some("ControlCe"), None));
        assert!(is_non_dev_listener(Some("gost"), None));
        assert!(!is_internal_harness_ipc(Some("node"), 5173));
    }

    #[test]
    fn detects_detached_project_cwd_server_fixes_nonloopback_bind_and_filters_proxy_noise() {
        let ps = concat!(
            " 1000     1 /bin/zsh\n",
            " 2000     1 /Users/dev/my-app/.venv/bin/python -m uvicorn app:main --port 8790\n",
            " 2682     1 gost -L :18080\n",
            " 2686     1 clash-verge\n",
            " 3000  1000 node /opt/mcp/playwright-mcp --stdio\n",
        );
        let lsof = concat!(
            "COMMAND     PID USER FD TYPE DEVICE SIZE/OFF NODE NAME\n",
            "python3.1  2000 dev  10u IPv4 0x1 0t0 TCP 10.144.144.3:8790 (LISTEN)\n",
            "gost       2682 dev   4u IPv4 0x2 0t0 TCP 127.0.0.1:18080 (LISTEN)\n",
            "clash-ver  2686 dev   5u IPv4 0x3 0t0 TCP 127.0.0.1:7890 (LISTEN)\n",
            "node       3000 dev   6u IPv4 0x4 0t0 TCP 127.0.0.1:53325 (LISTEN)\n",
        );
        let cwds = "p2000\nfcwd\nn/Users/dev/my-app/backend\n";
        let transcript = "Proxy is http://127.0.0.1:7890 and gost http://127.0.0.1:18080\n";

        let ports = resolve_detected_ports_with_context(
            Some(1000),
            &[],
            ps,
            lsof,
            "",
            cwds,
            &["/Users/dev/my-app"],
            transcript,
            None,
            false,
            None,
            None,
        );
        assert_eq!(ports.len(), 1);
        assert_eq!(ports[0].port, 8790);
        assert_eq!(
            ports[0].preview_url.as_deref(),
            Some("http://10.144.144.3:8790/")
        );
        assert!(!ports[0].local_only);
    }

    #[test]
    fn url_extraction_stops_on_cjk_punctuation_and_blocks_cross_session_port_theft() {
        // CJK comma/punctuation immediately after URL must not leak into preview path.
        let text =
            "Check http://10.144.144.3:8790/，而非 127.0.0.1，以及 http://127.0.0.1:7878/ 控制台";
        let hints = extract_http_port_urls(text);
        assert_eq!(hints.len(), 2);
        assert_eq!(hints[0].port, 7878);
        assert_eq!(hints[0].path, "/");
        assert_eq!(hints[1].port, 8790);
        assert_eq!(hints[1].path, "/");

        // Session A (%12, pane_pid=1000, repo=/Users/wujie/Work/workflow) quotes Session B's :8790
        // and also mentions detached :7878 (PPID=1, generic home cwd).
        let ps = concat!(
            " 1000     1 /bin/zsh\n",
            " 2000     1 /bin/zsh\n",
            "68546  2000 /Users/wujie/Work/geometry-annotation/eval-hub/.venv/bin/python\n",
            "74664     1 /Users/wujie/.local/bin/starfane daemon --foreground\n",
        );
        let lsof = concat!(
            "COMMAND    PID  USER FD TYPE DEVICE SIZE/OFF NODE NAME\n",
            "python3.1 68546 wujie 10u IPv4 0x1 0t0 TCP 10.144.144.3:8790 (LISTEN)\n",
            "starfane  74664 wujie 13u IPv4 0x2 0t0 TCP *:7878 (LISTEN)\n",
        );
        let cwds = "p68546\nfcwd\nn/Users/wujie/Work/geometry-annotation/eval-hub\np74664\nfcwd\nn/Users/wujie\n";

        let session_a_ports = resolve_detected_ports_with_context(
            Some(1000),
            &[2000],
            ps,
            lsof,
            "",
            cwds,
            &["/Users/wujie/Work/workflow"],
            text,
            None,
            false,
            None,
            None,
        );
        // Session A must NOT steal :8790 from Session B (pid 2000 / disjoint repo),
        // while keeping :7878 (detached daemon with generic cwd).
        assert_eq!(session_a_ports.len(), 1);
        assert_eq!(session_a_ports[0].port, 7878);
        assert_eq!(
            session_a_ports[0].preview_url.as_deref(),
            Some("http://127.0.0.1:7878/")
        );

        // Session B (pane_pid=2000) accurately gets :8790 with clean URL!
        let session_b_ports = resolve_detected_ports_with_context(
            Some(2000),
            &[1000],
            ps,
            lsof,
            "",
            cwds,
            &["/Users/wujie/Work/geometry-annotation"],
            "",
            None,
            false,
            None,
            None,
        );
        assert_eq!(session_b_ports.len(), 1);
        assert_eq!(session_b_ports[0].port, 8790);
        assert_eq!(
            session_b_ports[0].preview_url.as_deref(),
            Some("http://10.144.144.3:8790/")
        );

        // Truncated `lsof` `COMMAND = "Google"` and headless Chrome `--remote-debugging-port`
        // must never leak into detected dev ports even when running with cwd = repo root.
        assert!(is_non_dev_listener(Some("Google"), None));
        assert!(is_non_dev_listener(
            Some("chrome"),
            Some("/Applications/Google Chrome.app --headless --remote-debugging-port=53299")
        ));
        let chrome_ps = concat!(
            " 1000     1 /bin/zsh\n",
            "53299     1 /Applications/Google Chrome.app/Contents/MacOS/Google Chrome --headless --remote-debugging-port=53299\n",
            "74664     1 /Users/wujie/.local/bin/starfane daemon --foreground\n",
        );
        let chrome_lsof = concat!(
            "COMMAND    PID  USER FD TYPE DEVICE SIZE/OFF NODE NAME\n",
            "Google    53299 wujie 22u IPv4 0x1 0t0 TCP 127.0.0.1:53299 (LISTEN)\n",
            "starfane  74664 wujie 13u IPv4 0x2 0t0 TCP *:7878 (LISTEN)\n",
        );
        let chrome_cwds =
            "p53299\nfcwd\nn/Users/wujie/Work/workflow\np74664\nfcwd\nn/Users/wujie\n";
        let chrome_filtered = resolve_detected_ports_with_context(
            Some(1000),
            &[],
            chrome_ps,
            chrome_lsof,
            "",
            chrome_cwds,
            &["/Users/wujie/Work/workflow"],
            "http://127.0.0.1:7878/",
            None,
            false,
            None,
            None,
        );
        assert_eq!(chrome_filtered.len(), 1);
        assert_eq!(chrome_filtered[0].port, 7878);
    }

    #[test]
    fn collects_and_appends_reachable_cloud_endpoints_filters_local_ips_secrets_and_allows_ssh_tunnels(
    ) {
        // Explicit `ssh -L` tunnel inside pane is a valid forwarded port; plain ssh / -D SOCKS is filtered.
        assert!(!is_non_dev_listener(
            Some("ssh"),
            Some("ssh -NL 8688:127.0.0.1:8688 ubuntu@tencent")
        ));
        assert!(is_non_dev_listener(Some("ssh"), Some("ssh ubuntu@tencent")));
        assert!(is_non_dev_listener(
            Some("ssh"),
            Some("ssh -D 1080 ubuntu@tencent")
        ));

        let local_ips = parse_local_ips("127.0.0.1 10.144.144.3 100.127.145.86");
        let text = concat!(
            "Old endpoint: http://100.88.69.71:8688/api/overview\n",
            "Live cloud dashboard: http://10.144.144.1:8688/api/overview\n",
            "HTTPS domain panel: https://panel.example.com:8443/login\n",
            "Local sibling IP (must stay local): http://10.144.144.3:8790/\n",
            "Clash secret subscription (must filter): https://47.76.191.105:4300/api/v1/client/subscribe?token=abc123\n",
        );

        let candidates = collect_remote_url_candidates(text, None, &local_ips);
        // Should extract 10.144.144.1:8688 (normalized to `/`), 100.88.69.71:8688, and panel.example.com:8443,
        // while excluding local 10.144.144.3:8790 and `?token=` subscription URL!
        assert_eq!(candidates.len(), 3);
        assert!(candidates
            .iter()
            .any(|c| c.host == "10.144.144.1" && c.port == 8688 && c.path == "/"));
        assert!(candidates
            .iter()
            .any(|c| c.host == "100.88.69.71" && c.port == 8688 && c.path == "/"));
        assert!(candidates
            .iter()
            .any(|c| c.host == "panel.example.com" && c.port == 8443 && c.path == "/login"));
        assert!(!candidates.iter().any(|c| c.host == "10.144.144.3"));
        assert!(!candidates.iter().any(|c| c.port == 4300));

        // Only hosts verified TCP-reachable get appended to final session ports.
        let mut reachable = HashSet::new();
        reachable.insert(("10.144.144.1".to_string(), 8688));
        reachable.insert(("panel.example.com".to_string(), 8443));

        let mut ports = Vec::new();
        append_reachable_remote_ports(&mut ports, &candidates, &reachable);
        assert_eq!(ports.len(), 2);
        assert_eq!(ports[0].port, 8443);
        assert_eq!(ports[0].bind_addr, "panel.example.com");
        assert_eq!(
            ports[0].preview_url.as_deref(),
            Some("https://panel.example.com:8443/login")
        );
        assert_eq!(ports[0].source, "remote_url");
        assert!(!ports[0].local_only);

        assert_eq!(ports[1].port, 8688);
        assert_eq!(ports[1].bind_addr, "10.144.144.1");
        assert_eq!(
            ports[1].preview_url.as_deref(),
            Some("http://10.144.144.1:8688/")
        );
        assert_eq!(ports[1].source, "remote_url");
    }

    #[test]
    fn resolves_ssh_config_alias_to_reachable_ip_for_remote_preview_url() {
        let ssh_g_out = "user xiling\nhostname 10.144.144.2\nport 22\n";
        assert_eq!(
            parse_ssh_g_hostname(ssh_g_out).as_deref(),
            Some("10.144.144.2")
        );

        let ps = "  500   1 zsh\n 96762 500 python3 -m http.server 8088\n";
        let lsof = "COMMAND PID USER FD TYPE DEVICE SIZE/OFF NODE NAME\n\
                    python3 96762 xiling 4u IPv6 0x1 0t0 TCP *:8088 (LISTEN)\n";
        let mut local_ips = HashSet::new();
        local_ips.insert("127.0.0.1".to_string());
        local_ips.insert("10.144.144.2".to_string());

        // Case 1: `ssh -G mac-xiling` resolved HostName -> 10.144.144.2.
        // Preview URL uses reachable IP, while ssh_tunnel_cmd keeps the `mac-xiling` alias.
        let ports = resolve_detected_ports_with_hosts(
            Some(500),
            &[],
            ps,
            lsof,
            "",
            "",
            &[],
            "Serving HTTP on http://0.0.0.0:8088/",
            None,
            true,
            Some("mac-xiling"),
            Some("10.144.144.2"),
            &local_ips,
            None,
        );
        assert_eq!(ports.len(), 1);
        assert_eq!(
            ports[0].preview_url.as_deref(),
            Some("http://10.144.144.2:8088/")
        );
        assert_eq!(
            ports[0].ssh_tunnel_cmd.as_deref(),
            Some("ssh -NL 8088:127.0.0.1:8088 mac-xiling")
        );

        // Case 2: Bare SSH alias could not be resolved by `ssh -G` (or Bridge node without ssh_target):
        // falls back to remote host's non-loopback IP from `local_ips` instead of unresolvable `mac-xiling`.
        let fallback_ports = resolve_detected_ports_with_hosts(
            Some(500),
            &[],
            ps,
            lsof,
            "",
            "",
            &[],
            "EasyTier http://10.144.144.2:8088/index.html",
            None,
            true,
            Some("mac-xiling"),
            Some("mac-xiling"),
            &local_ips,
            None,
        );
        assert_eq!(fallback_ports.len(), 1);
        assert_eq!(
            fallback_ports[0].preview_url.as_deref(),
            Some("http://10.144.144.2:8088/index.html")
        );
    }
}
