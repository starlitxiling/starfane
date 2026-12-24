//! OS auto-start service lifecycle (`starfane service install|restart|uninstall|status`).
//!
//! Manages a macOS user `LaunchAgent` (`~/Library/LaunchAgents/io.starfane.daemon.plist`)
//! or a Linux `systemd --user` unit (`~/.config/systemd/user/starfane.service`) using only
//! `std` and workspace crates.

use serde_json::{json, Value};
use starfane_daemon::client::DaemonClient;
use starfane_proto::{paths, DaemonCommand};
use std::collections::HashSet;
use std::fs;
use std::io::Write;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

#[cfg(any(target_os = "macos", test))]
const MACOS_LABEL: &str = "io.starfane.daemon";
#[cfg(any(target_os = "macos", test))]
const MACOS_CODESIGN_IDENTIFIER: &str = "io.starfane.cli";
#[cfg(any(target_os = "macos", test))]
const MACOS_DEFAULT_SIGNER: &str = "Starfane Local Signer";
#[cfg(any(target_os = "macos", test))]
const MACOS_LAUNCHD_TARGET_ENV: &str = "STARFANE_LAUNCHD_TARGET";
#[cfg(any(target_os = "macos", test))]
const MACOS_TRAMPOLINE_MARKER: &str = "trampoline.v1";
#[cfg(target_os = "linux")]
const LINUX_UNIT_NAME: &str = "starfane.service";

const DISCOVER_TOOLS: &[&str] = &[
    "tmux", "zellij", "lark-cli", "agy", "claude", "codex", "node",
];

const PROXY_ENV_KEYS: &[&str] = &[
    "HTTPS_PROXY",
    "HTTP_PROXY",
    "ALL_PROXY",
    "NO_PROXY",
    "https_proxy",
    "http_proxy",
    "all_proxy",
    "no_proxy",
];

#[cfg(any(target_os = "macos", target_os = "linux", test))]
const LOCALE_ENV_KEYS: &[&str] = &["LANG", "LC_CTYPE", "LC_ALL"];

#[cfg(any(target_os = "macos", target_os = "linux"))]
const DAEMON_WAIT_TIMEOUT: Duration = Duration::from_secs(5);
#[cfg(any(target_os = "macos", target_os = "linux"))]
const POLL_INTERVAL: Duration = Duration::from_millis(25);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceAction {
    Install,
    Restart,
    Uninstall,
    Status,
}

impl ServiceAction {
    fn as_str(self) -> &'static str {
        match self {
            ServiceAction::Install => "install",
            ServiceAction::Restart => "restart",
            ServiceAction::Uninstall => "uninstall",
            ServiceAction::Status => "status",
        }
    }
}

/// Entry point for `starfane service <install|restart|uninstall|status> [--json]`.
pub fn run_service(action: ServiceAction, json: bool) -> i32 {
    match execute_service(action) {
        Ok(report) => {
            if json {
                print_json(&report.to_json(action));
            } else {
                println!("{}", report.format_human(action));
            }
            0
        }
        Err(msg) => {
            if json {
                print_json(&json!({
                    "ok": false,
                    "action": action.as_str(),
                    "error": msg,
                }));
            } else {
                eprintln!("starfane service {}: {msg}", action.as_str());
            }
            1
        }
    }
}

fn print_json(v: &Value) {
    println!(
        "{}",
        serde_json::to_string_pretty(v).unwrap_or_else(|_| v.to_string())
    );
}

#[derive(Debug, Clone)]
struct ServiceReport {
    platform: &'static str,
    manager: &'static str,
    unit_name: String,
    service_file: PathBuf,
    installed: bool,
    loaded: bool,
    running: bool,
    service_state: String,
    service_pid: Option<i32>,
    daemon_pid: Option<i32>,
    daemon_pid_alive: bool,
    socket_path: PathBuf,
    socket_reachable: bool,
    health_ok: bool,
    bin_path: Option<PathBuf>,
    stdout_log: Option<PathBuf>,
    stderr_log: Option<PathBuf>,
    removed: bool,
}

impl ServiceReport {
    fn to_json(&self, action: ServiceAction) -> Value {
        json!({
            "ok": true,
            "action": action.as_str(),
            "platform": self.platform,
            "manager": self.manager,
            "label": self.unit_name,
            "service_file": self.service_file.display().to_string(),
            "installed": self.installed,
            "loaded": self.loaded,
            "running": self.running,
            "service_state": self.service_state,
            "service_pid": self.service_pid,
            "daemon_pid": self.daemon_pid,
            "daemon_pid_alive": self.daemon_pid_alive,
            "socket_path": self.socket_path.display().to_string(),
            "socket_reachable": self.socket_reachable,
            "health_ok": self.health_ok,
            "bin_path": self.bin_path.as_ref().map(|p| p.display().to_string()),
            "stdout_log": self.stdout_log.as_ref().map(|p| p.display().to_string()),
            "stderr_log": self.stderr_log.as_ref().map(|p| p.display().to_string()),
            "removed": self.removed,
        })
    }

    fn format_human(&self, action: ServiceAction) -> String {
        let mut lines = Vec::new();
        match action {
            ServiceAction::Install | ServiceAction::Restart => {
                let verb = if action == ServiceAction::Install {
                    "installed"
                } else {
                    "restarted"
                };
                lines.push(format!(
                    "starfane service {verb} ({}: {})",
                    self.manager, self.unit_name
                ));
                lines.push(format!("  file:   {}", self.service_file.display()));
                if let Some(bin) = &self.bin_path {
                    lines.push(format!("  bin:    {}", bin.display()));
                }
                let sock_state = if self.health_ok {
                    "healthy"
                } else if self.socket_reachable {
                    "reachable"
                } else {
                    "unreachable"
                };
                let pid_note = self
                    .service_pid
                    .or(self.daemon_pid.filter(|_| self.daemon_pid_alive))
                    .map(|p| format!(", pid {p}"))
                    .unwrap_or_default();
                lines.push(format!(
                    "  socket: {} ({sock_state}{pid_note})",
                    self.socket_path.display()
                ));
                if let Some(err_log) = &self.stderr_log {
                    lines.push(format!("  logs:   {}", err_log.display()));
                }
            }
            ServiceAction::Uninstall => {
                lines.push(format!(
                    "starfane service uninstalled ({}: {})",
                    self.manager, self.unit_name
                ));
                let file_note = if self.removed {
                    "removed"
                } else {
                    "not present"
                };
                lines.push(format!(
                    "  file:   {} ({file_note})",
                    self.service_file.display()
                ));
            }
            ServiceAction::Status => {
                lines.push(format!(
                    "starfane service ({}: {})",
                    self.manager, self.unit_name
                ));
                lines.push(format!(
                    "  installed: {} ({})",
                    if self.installed { "yes" } else { "no" },
                    self.service_file.display()
                ));
                let svc_pid = self
                    .service_pid
                    .map(|p| format!(", pid {p}"))
                    .unwrap_or_default();
                lines.push(format!(
                    "  service:   {} (loaded={}{svc_pid})",
                    self.service_state,
                    if self.loaded { "yes" } else { "no" }
                ));
                let daemon_state = if self.health_ok {
                    "healthy"
                } else if self.socket_reachable {
                    "reachable"
                } else {
                    "down"
                };
                let pid_desc = match (self.daemon_pid, self.daemon_pid_alive) {
                    (Some(p), true) => format!(", pid {p}"),
                    (Some(p), false) => format!(", stale pid {p}"),
                    (None, _) => String::new(),
                };
                lines.push(format!(
                    "  daemon:    {daemon_state} ({}{pid_desc})",
                    self.socket_path.display()
                ));
                if let Some(err_log) = &self.stderr_log {
                    lines.push(format!("  stderr:    {}", err_log.display()));
                }
            }
        }
        lines.join("\n")
    }
}

fn execute_service(action: ServiceAction) -> Result<ServiceReport, String> {
    #[cfg(target_os = "macos")]
    {
        execute_macos(action)
    }
    #[cfg(target_os = "linux")]
    {
        execute_linux(action)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = action;
        Err(
            "service management is only supported on macOS (launchd) and Linux (systemd --user)"
                .into(),
        )
    }
}

/// Escape XML reserved characters (`&`, `<`, `>`, `"`, `'`) in a single pass.
#[cfg(any(target_os = "macos", test))]
fn xml_escape(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch == '\0' || ch == '\r' || ch == '\n' {
            continue;
        }
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            c => out.push(c),
        }
    }
    out
}

/// Render the macOS `LaunchAgent` XML plist (`io.starfane.daemon`).
#[cfg(any(target_os = "macos", test))]
pub fn render_macos_plist(
    bin_path: &Path,
    home_dir: &Path,
    state_dir: &Path,
    path_env: &str,
    env_vars: &[(String, String)],
) -> String {
    let bin = xml_escape(&bin_path.to_string_lossy());
    let home = xml_escape(&home_dir.to_string_lossy());
    let stdout_log = xml_escape(&state_dir.join("launchd.stdout.log").to_string_lossy());
    let stderr_log = xml_escape(&state_dir.join("launchd.stderr.log").to_string_lossy());
    let escaped_path = xml_escape(path_env);

    let mut env_entries = String::new();
    env_entries.push_str(&format!(
        "        <key>PATH</key>\n        <string>{escaped_path}</string>\n"
    ));
    for (k, v) in env_vars {
        if k.is_empty() || v.is_empty() || k == "PATH" {
            continue;
        }
        let ek = xml_escape(k);
        let ev = xml_escape(v);
        env_entries.push_str(&format!(
            "        <key>{ek}</key>\n        <string>{ev}</string>\n"
        ));
    }

    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{MACOS_LABEL}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{bin}</string>
        <string>daemon</string>
        <string>--foreground</string>
    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <dict>
        <key>SuccessfulExit</key>
        <false/>
    </dict>
    <key>ProcessType</key>
    <string>Interactive</string>
    <key>WorkingDirectory</key>
    <string>{home}</string>
    <key>StandardOutPath</key>
    <string>{stdout_log}</string>
    <key>StandardErrorPath</key>
    <string>{stderr_log}</string>
    <key>EnvironmentVariables</key>
    <dict>
{env_entries}    </dict>
</dict>
</plist>
"#
    )
}

fn sanitize_single_line(raw: &str) -> String {
    raw.chars()
        .filter(|&c| c != '\0' && c != '\r' && c != '\n')
        .collect()
}

#[cfg(any(target_os = "linux", test))]
fn format_systemd_exec_arg(raw: &str) -> String {
    let clean = sanitize_single_line(raw);
    let needs_quotes = clean.is_empty()
        || clean
            .chars()
            .any(|c| c.is_whitespace() || matches!(c, '"' | '\'' | '\\' | '$'));
    if !needs_quotes {
        return clean;
    }
    let mut quoted = String::with_capacity(clean.len() + 4);
    quoted.push('"');
    for ch in clean.chars() {
        match ch {
            '\\' | '"' => {
                quoted.push('\\');
                quoted.push(ch);
            }
            '%' => quoted.push_str("%%"),
            c => quoted.push(c),
        }
    }
    quoted.push('"');
    quoted
}

#[cfg(any(target_os = "linux", test))]
fn format_systemd_env_pair(key: &str, val: &str) -> String {
    let k = sanitize_single_line(key);
    let v = sanitize_single_line(val);
    let mut escaped = String::with_capacity(k.len() + v.len() + 1);
    for ch in format!("{k}={v}").chars() {
        match ch {
            '\\' | '"' => {
                escaped.push('\\');
                escaped.push(ch);
            }
            '%' => escaped.push_str("%%"),
            c => escaped.push(c),
        }
    }
    format!("Environment=\"{escaped}\"")
}

/// Render the Linux `systemd --user` service unit (`starfane.service`).
#[cfg(any(target_os = "linux", test))]
pub fn render_systemd_unit(
    bin_path: &Path,
    home_dir: &Path,
    path_env: &str,
    env_vars: &[(String, String)],
) -> String {
    let exec_bin = format_systemd_exec_arg(&bin_path.to_string_lossy());
    let work_dir = format_systemd_exec_arg(&home_dir.to_string_lossy());
    let mut env_lines = Vec::new();
    env_lines.push(format_systemd_env_pair("PATH", path_env));
    for (k, v) in env_vars {
        if k.is_empty() || v.is_empty() || k == "PATH" {
            continue;
        }
        env_lines.push(format_systemd_env_pair(k, v));
    }
    let env_block = env_lines.join("\n");

    format!(
        "[Unit]\n\
Description=Starfane control-plane daemon\n\
After=network-online.target\n\
Wants=network-online.target\n\
\n\
[Service]\n\
Type=simple\n\
WorkingDirectory={work_dir}\n\
ExecStart={exec_bin} daemon --foreground\n\
Restart=on-failure\n\
RestartSec=3\n\
KillMode=process\n\
{env_block}\n\
\n\
[Install]\n\
WantedBy=default.target\n"
    )
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    #[cfg(unix)]
    {
        meta.is_file() && (meta.permissions().mode() & 0o111 != 0)
    }
    #[cfg(not(unix))]
    {
        meta.is_file()
    }
}

#[cfg(any(target_os = "macos", target_os = "linux", test))]
fn resolve_service_bin_with(
    home: Option<&Path>,
    current_exe: Option<PathBuf>,
) -> Result<PathBuf, String> {
    if let Some(h) = home {
        let preferred = h.join(".local").join("bin").join("starfane");
        if is_executable_file(&preferred) {
            return Ok(preferred);
        }
    }
    current_exe.ok_or_else(|| "cannot resolve starfane executable path".to_string())
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn resolve_service_bin(home: &Path) -> Result<PathBuf, String> {
    let current = std::env::current_exe().ok();
    resolve_service_bin_with(Some(home), current)
}

fn parse_node_version_key(name: &str) -> (u64, u64, u64) {
    let trimmed = name.trim().trim_start_matches(['v', 'V']);
    let mut parts = trimmed.split('.').map(|p| p.parse::<u64>().unwrap_or(0));
    (
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
    )
}

fn append_nvm_node_bins(dirs: &mut Vec<PathBuf>, base: &Path) {
    let versions = base.join("versions").join("node");
    let Ok(rd) = fs::read_dir(&versions) else {
        return;
    };
    let mut entries: Vec<(String, PathBuf)> = rd
        .flatten()
        .filter_map(|e| {
            let bin = e.path().join("bin");
            bin.is_dir()
                .then(|| (e.file_name().to_string_lossy().into_owned(), bin))
        })
        .collect();
    entries.sort_by(|(na, _), (nb, _)| {
        parse_node_version_key(nb)
            .cmp(&parse_node_version_key(na))
            .then_with(|| nb.cmp(na))
    });
    dirs.extend(entries.into_iter().map(|(_, p)| p));
}

fn append_homebrew_node_bins(dirs: &mut Vec<PathBuf>, opt_root: &Path) {
    let default_node = opt_root.join("node").join("bin");
    if default_node.is_dir() {
        dirs.push(default_node);
    }
    let Ok(rd) = fs::read_dir(opt_root) else {
        return;
    };
    let mut versioned: Vec<(String, PathBuf)> = rd
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            if !name.starts_with("node@") {
                return None;
            }
            let bin = e.path().join("bin");
            bin.is_dir().then_some((name, bin))
        })
        .collect();
    versioned.sort_by(|(a, _), (b, _)| b.cmp(a));
    dirs.extend(versioned.into_iter().map(|(_, p)| p));
}

fn normalize_path_entry(raw: &str) -> Option<String> {
    let clean = sanitize_single_line(raw.trim());
    if clean.is_empty() {
        return None;
    }
    if clean == "/" {
        return Some(clean);
    }
    let trimmed = clean.trim_end_matches('/');
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn push_unique_path(out: &mut Vec<String>, seen: &mut HashSet<String>, raw: &str) {
    if let Some(norm) = normalize_path_entry(raw) {
        if seen.insert(norm.clone()) {
            out.push(norm);
        }
    }
}

#[cfg(any(target_os = "macos", target_os = "linux", test))]
fn build_service_path_with(
    current_path: Option<&str>,
    home: Option<&Path>,
    nvm_dir: Option<&Path>,
    pnpm_home: Option<&Path>,
    extra_probe_dirs: &[PathBuf],
) -> String {
    let mut out = Vec::new();
    let mut seen = HashSet::new();

    if let Some(path_str) = current_path {
        for part in path_str.split(':') {
            push_unique_path(&mut out, &mut seen, part);
        }
    }

    push_unique_path(&mut out, &mut seen, "/opt/homebrew/bin");
    push_unique_path(&mut out, &mut seen, "/usr/local/bin");
    if let Some(h) = home {
        push_unique_path(&mut out, &mut seen, &h.join(".local/bin").to_string_lossy());
        push_unique_path(&mut out, &mut seen, &h.join(".cargo/bin").to_string_lossy());
    }

    // Build ordered probe dirs to locate tmux, zellij, lark-cli, agy, claude, codex, node.
    let mut probe_dirs: Vec<PathBuf> = Vec::new();
    if let Some(path_str) = current_path {
        for part in path_str.split(':').filter(|s| !s.is_empty()) {
            probe_dirs.push(PathBuf::from(part));
        }
    }
    probe_dirs.extend(extra_probe_dirs.iter().cloned());
    probe_dirs.push(PathBuf::from("/opt/homebrew/bin"));
    probe_dirs.push(PathBuf::from("/opt/homebrew/sbin"));
    probe_dirs.push(PathBuf::from("/usr/local/bin"));
    if let Some(pnpm) = pnpm_home {
        probe_dirs.push(pnpm.to_path_buf());
    }
    if let Some(nvm) = nvm_dir {
        append_nvm_node_bins(&mut probe_dirs, nvm);
    }
    if let Some(h) = home {
        probe_dirs.push(h.join(".local/bin"));
        probe_dirs.push(h.join(".cargo/bin"));
        probe_dirs.push(h.join(".npm-global/bin"));
        probe_dirs.push(h.join("bin"));
        probe_dirs.push(h.join(".volta/bin"));
        probe_dirs.push(h.join(".bun/bin"));
        probe_dirs.push(h.join(".local/share/pnpm"));
        probe_dirs.push(h.join(".fnm/aliases/default/bin"));
        probe_dirs.push(h.join(".local/share/fnm/aliases/default/bin"));
        probe_dirs.push(h.join(".asdf/shims"));
        probe_dirs.push(h.join(".local/share/mise/shims"));
        let home_nvm = h.join(".nvm");
        if nvm_dir != Some(home_nvm.as_path()) {
            append_nvm_node_bins(&mut probe_dirs, &home_nvm);
        }
    }
    append_homebrew_node_bins(&mut probe_dirs, Path::new("/opt/homebrew/opt"));
    append_homebrew_node_bins(&mut probe_dirs, Path::new("/usr/local/opt"));
    probe_dirs.push(PathBuf::from(
        "/Applications/Antigravity.app/Contents/Resources/app/bin",
    ));

    for tool in DISCOVER_TOOLS {
        for dir in &probe_dirs {
            let cand = dir.join(tool);
            if is_executable_file(&cand) {
                push_unique_path(&mut out, &mut seen, &dir.to_string_lossy());
                break;
            }
        }
    }

    push_unique_path(&mut out, &mut seen, "/usr/bin");
    push_unique_path(&mut out, &mut seen, "/bin");
    out.join(":")
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn build_service_path(home: &Path) -> String {
    let current_path = std::env::var("PATH").ok();
    let nvm_dir = std::env::var("NVM_DIR")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from);
    let pnpm_home = std::env::var("PNPM_HOME")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from);
    build_service_path_with(
        current_path.as_deref(),
        Some(home),
        nvm_dir.as_deref(),
        pnpm_home.as_deref(),
        &[],
    )
}

#[cfg(any(target_os = "macos", target_os = "linux", test))]
fn collect_proxy_env_with(get: &dyn Fn(&str) -> Option<String>) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for &key in PROXY_ENV_KEYS {
        if let Some(raw) = get(key) {
            let clean = sanitize_single_line(raw.trim());
            if !clean.is_empty() {
                out.push((key.to_string(), clean));
            }
        }
    }
    out
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn collect_proxy_env() -> Vec<(String, String)> {
    collect_proxy_env_with(&|k| std::env::var(k).ok())
}

#[cfg(any(target_os = "macos", target_os = "linux", test))]
fn is_utf8_locale(raw: &str) -> bool {
    let lower = raw.trim().to_ascii_lowercase();
    lower.contains("utf-8") || lower.contains("utf8")
}

#[cfg(any(target_os = "macos", target_os = "linux", test))]
fn default_utf8_locale() -> &'static str {
    #[cfg(target_os = "macos")]
    {
        "en_US.UTF-8"
    }
    #[cfg(not(target_os = "macos"))]
    {
        "C.UTF-8"
    }
}

/// Preserve UTF-8 locale variables for `launchd`/`systemd` so child `tmux -F` commands keep
/// TAB delimiters instead of falling back to `C` locale (`_` sanitization).
#[cfg(any(target_os = "macos", target_os = "linux", test))]
fn collect_locale_env_with(get: &dyn Fn(&str) -> Option<String>) -> Vec<(String, String)> {
    let mut vals = Vec::new();
    for &key in LOCALE_ENV_KEYS {
        if let Some(raw) = get(key) {
            let clean = sanitize_single_line(raw.trim());
            if !clean.is_empty() {
                vals.push((key, clean));
            }
        }
    }

    let lc_all_utf8 = vals
        .iter()
        .find(|(k, _)| *k == "LC_ALL")
        .is_some_and(|(_, v)| is_utf8_locale(v));
    let has_any_utf8 = vals.iter().any(|(_, v)| is_utf8_locale(v));

    let mut out = Vec::new();
    for (k, v) in vals {
        if k == "LC_ALL" && !lc_all_utf8 {
            continue;
        }
        if !has_any_utf8 {
            continue;
        }
        out.push((k.to_string(), v));
    }
    if !has_any_utf8 {
        out.push(("LANG".to_string(), default_utf8_locale().to_string()));
    }
    out
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn collect_service_env() -> Vec<(String, String)> {
    let mut env = collect_proxy_env();
    env.extend(collect_locale_env_with(&|k| std::env::var(k).ok()));
    env
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn home_dir() -> Result<PathBuf, String> {
    std::env::var("HOME")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| "$HOME is not set".to_string())
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn read_daemon_pid(pid_path: &Path) -> Option<i32> {
    let raw = fs::read_to_string(pid_path).ok()?;
    let pid: i32 = raw.trim().parse().ok()?;
    (pid > 0).then_some(pid)
}

#[cfg(all(unix, any(target_os = "macos", target_os = "linux")))]
fn unix_pid_alive(pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    extern "C" {
        fn kill(pid: std::ffi::c_int, sig: std::ffi::c_int) -> std::ffi::c_int;
    }
    // SAFETY: `kill(pid, 0)` only queries process existence for `pid > 0`.
    unsafe { kill(pid, 0) == 0 }
}

#[cfg(all(unix, any(target_os = "macos", target_os = "linux")))]
fn unix_send_sigterm(pid: i32) {
    if pid <= 0 {
        return;
    }
    const SIGTERM: std::ffi::c_int = 15;
    extern "C" {
        fn kill(pid: std::ffi::c_int, sig: std::ffi::c_int) -> std::ffi::c_int;
    }
    // SAFETY: POSIX `kill(pid, SIGTERM)` on validated positive PID.
    unsafe {
        let _ = kill(pid, SIGTERM);
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn probe_socket_and_health(socket_path: &Path) -> (bool, bool) {
    #[cfg(unix)]
    let socket_ok = UnixStream::connect(socket_path).is_ok();
    #[cfg(not(unix))]
    let socket_ok = false;

    if !socket_ok {
        return (false, false);
    }
    let health_ok = DaemonClient::connect(socket_path, false)
        .and_then(|mut c| c.call(DaemonCommand::Ping))
        .is_ok();
    (true, health_ok)
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn stop_existing_daemon(socket_path: &Path, pid_path: &Path) -> Result<(), String> {
    let pid = read_daemon_pid(pid_path);
    #[cfg(unix)]
    let sock_live = UnixStream::connect(socket_path).is_ok();
    #[cfg(not(unix))]
    let sock_live = false;
    #[cfg(unix)]
    let proc_live = pid.is_some_and(unix_pid_alive);
    #[cfg(not(unix))]
    let proc_live = false;

    if !sock_live && !proc_live {
        return Ok(());
    }

    if sock_live {
        if let Ok(mut client) = DaemonClient::connect(socket_path, false) {
            let _ = client.call(DaemonCommand::Shutdown);
        }
    }
    #[cfg(unix)]
    if let Some(p) = pid.filter(|&p| unix_pid_alive(p)) {
        unix_send_sigterm(p);
    }

    let deadline = Instant::now() + DAEMON_WAIT_TIMEOUT;
    while Instant::now() < deadline {
        #[cfg(unix)]
        let s_up = UnixStream::connect(socket_path).is_ok();
        #[cfg(not(unix))]
        let s_up = false;
        #[cfg(unix)]
        let p_up = pid.is_some_and(unix_pid_alive);
        #[cfg(not(unix))]
        let p_up = false;
        if !s_up && !p_up {
            return Ok(());
        }
        std::thread::sleep(POLL_INTERVAL);
    }
    Err("timed out waiting for existing daemon to stop".into())
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn read_tail_lines(path: &Path, max_lines: usize) -> Option<String> {
    let raw = fs::read_to_string(path).ok()?;
    let lines: Vec<&str> = raw.lines().collect();
    if lines.is_empty() {
        return None;
    }
    let start = lines.len().saturating_sub(max_lines);
    Some(lines[start..].join(" | "))
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn wait_for_daemon_ready(socket_path: &Path, stderr_log: Option<&Path>) -> Result<(), String> {
    let deadline = Instant::now() + DAEMON_WAIT_TIMEOUT;
    while Instant::now() < deadline {
        let (_, health_ok) = probe_socket_and_health(socket_path);
        if health_ok {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let log_hint = stderr_log
        .and_then(|p| read_tail_lines(p, 5))
        .map(|tail| format!(" (stderr tail: {tail})"))
        .unwrap_or_default();
    Err(format!(
        "timed out waiting for starfane daemon at {}{log_hint}",
        socket_path.display()
    ))
}

#[cfg(any(target_os = "macos", target_os = "linux", test))]
type TempFileValidator<'a> = &'a dyn Fn(&Path) -> Result<(), String>;

#[cfg(unix)]
const UNIX_EXDEV: i32 = 18;

/// Atomically write `contents` with mode `0644`.
///
/// Returns `Ok(false)` without touching disk or `mtime` if `dest` already has identical bytes.
/// When `stage_dir` is provided, temp files are created there so directories watched by `smd`
/// (such as `~/Library/LaunchAgents`) never see hidden `.tmp` files; falls back to `dest.parent()`
/// only on `EXDEV`.
#[cfg(any(target_os = "macos", target_os = "linux", test))]
fn write_file_0644_atomic(
    dest: &Path,
    contents: &str,
    stage_dir: Option<&Path>,
    validate_tmp: Option<TempFileValidator<'_>>,
) -> Result<bool, String> {
    if fs::read_to_string(dest).ok().as_deref() == Some(contents) {
        return Ok(false);
    }
    let parent = dest
        .parent()
        .ok_or_else(|| format!("invalid destination path {}", dest.display()))?;
    fs::create_dir_all(parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
    let file_name = dest
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("service");
    let tmp_name = format!(".{file_name}.tmp.{}", std::process::id());
    let primary_dir = match stage_dir {
        Some(dir) if fs::create_dir_all(dir).is_ok() => dir,
        _ => parent,
    };
    let tmp_path = primary_dir.join(&tmp_name);
    let sibling_tmp = parent.join(&tmp_name);
    let mut created_sibling = false;

    let write_res: Result<(), String> = (|| {
        let mut f = fs::File::create(&tmp_path)
            .map_err(|e| format!("create {}: {e}", tmp_path.display()))?;
        f.write_all(contents.as_bytes())
            .map_err(|e| format!("write {}: {e}", tmp_path.display()))?;
        f.sync_all()
            .map_err(|e| format!("sync {}: {e}", tmp_path.display()))?;
        #[cfg(unix)]
        fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o644))
            .map_err(|e| format!("chmod 0644 {}: {e}", tmp_path.display()))?;
        if let Some(check) = validate_tmp {
            check(&tmp_path)?;
        }
        match fs::rename(&tmp_path, dest) {
            Ok(()) => Ok(()),
            #[cfg(unix)]
            Err(e) if primary_dir != parent && e.raw_os_error() == Some(UNIX_EXDEV) => {
                created_sibling = true;
                fs::copy(&tmp_path, &sibling_tmp).map_err(|ce| {
                    format!(
                        "copy {} -> {}: {ce}",
                        tmp_path.display(),
                        sibling_tmp.display()
                    )
                })?;
                let sf = fs::File::open(&sibling_tmp)
                    .map_err(|oe| format!("open {}: {oe}", sibling_tmp.display()))?;
                sf.sync_all()
                    .map_err(|se| format!("sync {}: {se}", sibling_tmp.display()))?;
                fs::set_permissions(&sibling_tmp, fs::Permissions::from_mode(0o644))
                    .map_err(|pe| format!("chmod 0644 {}: {pe}", sibling_tmp.display()))?;
                fs::rename(&sibling_tmp, dest).map_err(|re| {
                    format!(
                        "rename {} -> {}: {re}",
                        sibling_tmp.display(),
                        dest.display()
                    )
                })?;
                let _ = fs::remove_file(&tmp_path);
                Ok(())
            }
            Err(e) => Err(format!(
                "rename {} -> {}: {e}",
                tmp_path.display(),
                dest.display()
            )),
        }
    })();

    if write_res.is_err() {
        let _ = fs::remove_file(&tmp_path);
        if created_sibling {
            let _ = fs::remove_file(&sibling_tmp);
        }
    }
    write_res.map(|()| true)
}

// ---------------------------------------------------------------------------
// macOS (launchd LaunchAgent)
// ---------------------------------------------------------------------------

#[cfg(any(target_os = "macos", test))]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct LaunchdInspect {
    loaded: bool,
    running: bool,
    state: String,
    pid: Option<i32>,
}

#[cfg(any(target_os = "macos", test))]
fn parse_launchctl_print(stdout: &str) -> LaunchdInspect {
    let mut info = LaunchdInspect {
        loaded: true,
        running: false,
        state: "unknown".into(),
        pid: None,
    };
    for line in stdout.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("state = ") {
            let st = rest.trim().to_string();
            info.running = st.eq_ignore_ascii_case("running");
            if !st.is_empty() {
                info.state = st;
            }
        } else if let Some(rest) = trimmed.strip_prefix("pid = ") {
            if let Ok(pid) = rest.trim().parse::<i32>() {
                if pid > 0 {
                    info.pid = Some(pid);
                }
            }
        }
    }
    if info.pid.is_some() && info.state == "unknown" {
        info.state = "running".into();
        info.running = true;
    }
    info
}

#[cfg(any(target_os = "macos", test))]
fn parse_launchctl_list_entry(stdout: &str) -> Option<LaunchdInspect> {
    let mut pid = None;
    let mut found_label = false;
    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.contains("\"Label\"") {
            found_label = true;
        }
        if let Some(rest) = trimmed.strip_prefix("\"PID\" = ") {
            let num = rest.trim().trim_end_matches(';').trim();
            if let Ok(p) = num.parse::<i32>() {
                if p > 0 {
                    pid = Some(p);
                }
            }
        }
    }
    if !found_label && pid.is_none() {
        return None;
    }
    let running = pid.is_some();
    Some(LaunchdInspect {
        loaded: true,
        running,
        state: if running {
            "running".into()
        } else {
            "loaded".into()
        },
        pid,
    })
}

#[cfg(target_os = "macos")]
fn current_uid() -> u32 {
    extern "C" {
        fn getuid() -> u32;
    }
    // SAFETY: POSIX `getuid()` has no preconditions and always succeeds.
    unsafe { getuid() }
}

#[cfg(target_os = "macos")]
fn launchd_not_loaded_error(stderr: &str, stdout: &str, code: Option<i32>) -> bool {
    let combined = format!("{stdout}\n{stderr}").to_ascii_lowercase();
    code == Some(3)
        || code == Some(113)
        || combined.contains("could not find service")
        || combined.contains("no such process")
        || combined.contains("service not found")
}

#[cfg(target_os = "macos")]
fn launchctl_bootout(service_target: &str) -> Result<bool, String> {
    let out = Command::new("launchctl")
        .args(["bootout", service_target])
        .output()
        .map_err(|e| format!("run launchctl bootout: {e}"))?;
    if out.status.success() {
        return Ok(true);
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    let stdout = String::from_utf8_lossy(&out.stdout);
    if launchd_not_loaded_error(&stderr, &stdout, out.status.code()) {
        return Ok(false);
    }
    Err(format!(
        "launchctl bootout {service_target} failed ({}): {}",
        out.status,
        stderr.trim()
    ))
}

#[cfg(target_os = "macos")]
fn launchctl_kickstart(service_target: &str) -> Result<(), String> {
    let out = Command::new("launchctl")
        .args(["kickstart", "-k", service_target])
        .output()
        .map_err(|e| format!("run launchctl kickstart: {e}"))?;
    if out.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    Err(format!(
        "launchctl kickstart -k {service_target} failed ({}): {}",
        out.status,
        stderr.trim()
    ))
}

#[cfg(target_os = "macos")]
fn launchctl_bootstrap(domain_target: &str, plist_path: &Path) -> Result<(), String> {
    let boot = Command::new("launchctl")
        .arg("bootstrap")
        .arg(domain_target)
        .arg(plist_path)
        .output()
        .map_err(|e| format!("run launchctl bootstrap: {e}"))?;
    if boot.status.success() {
        return Ok(());
    }
    let err_txt = String::from_utf8_lossy(&boot.stderr);
    Err(format!(
        "launchctl bootstrap {} {} failed ({}): {}",
        domain_target,
        plist_path.display(),
        boot.status,
        err_txt.trim()
    ))
}

#[cfg(target_os = "macos")]
fn inspect_launchd(service_target: &str) -> LaunchdInspect {
    if let Ok(out) = Command::new("launchctl")
        .args(["print", service_target])
        .output()
    {
        if out.status.success() {
            return parse_launchctl_print(&String::from_utf8_lossy(&out.stdout));
        }
    }
    if let Ok(out) = Command::new("launchctl")
        .args(["list", MACOS_LABEL])
        .output()
    {
        if out.status.success() {
            if let Some(parsed) = parse_launchctl_list_entry(&String::from_utf8_lossy(&out.stdout))
            {
                return parsed;
            }
        }
    }
    LaunchdInspect {
        loaded: false,
        running: false,
        state: "unloaded".into(),
        pid: None,
    }
}

#[cfg(target_os = "macos")]
fn validate_plist_with_plutil(path: &Path) -> Result<(), String> {
    let out = Command::new("plutil")
        .arg("-lint")
        .arg(path)
        .output()
        .map_err(|e| format!("run plutil -lint: {e}"))?;
    if out.status.success() {
        return Ok(());
    }
    let msg = format!(
        "{} {}",
        String::from_utf8_lossy(&out.stdout).trim(),
        String::from_utf8_lossy(&out.stderr).trim()
    );
    Err(format!("plutil -lint failed: {}", msg.trim()))
}

#[cfg(any(target_os = "macos", test))]
#[derive(Debug, Clone, PartialEq, Eq)]
enum MacosCodesignStatus {
    Persistent {
        identifier: Option<String>,
        authority: Option<String>,
        team_id: Option<String>,
    },
    Adhoc,
    Unsigned,
    Unknown(String),
}

#[cfg(any(target_os = "macos", test))]
fn code_directory_has_adhoc_flag(line: &str) -> bool {
    let Some(flags_pos) = line.find("flags=") else {
        return false;
    };
    let rest = &line[flags_pos..];
    let (Some(open), Some(close)) = (rest.find('('), rest.find(')')) else {
        return false;
    };
    open < close
        && rest[open + 1..close]
            .split(',')
            .any(|f| f.trim() == "adhoc")
}

#[cfg(any(target_os = "macos", test))]
fn parse_codesign_display(stderr: &str) -> MacosCodesignStatus {
    let lower = stderr.to_ascii_lowercase();
    if lower.contains("code object is not signed at all") {
        return MacosCodesignStatus::Unsigned;
    }

    let mut identifier: Option<String> = None;
    let mut authority: Option<String> = None;
    let mut team_id: Option<String> = None;
    let mut is_adhoc = false;
    let mut flags_adhoc = false;
    let mut has_cms_signature = false;

    for raw_line in stderr.lines() {
        let line = raw_line.trim();
        if let Some(val) = line.strip_prefix("Identifier=") {
            let v = val.trim();
            if !v.is_empty() {
                identifier = Some(v.to_string());
            }
        } else if let Some(val) = line.strip_prefix("Authority=") {
            let v = val.trim();
            if !v.is_empty() && authority.is_none() {
                authority = Some(v.to_string());
            }
        } else if let Some(val) = line.strip_prefix("TeamIdentifier=") {
            let v = val.trim();
            if !v.is_empty() && v != "not set" {
                team_id = Some(v.to_string());
            }
        } else if line == "Signature=adhoc" {
            is_adhoc = true;
        } else if line.starts_with("Signature size=") || line.starts_with("Platform identifier=") {
            has_cms_signature = true;
        } else if line.starts_with("CodeDirectory ") && code_directory_has_adhoc_flag(line) {
            flags_adhoc = true;
        }
    }

    if is_adhoc || (flags_adhoc && authority.is_none() && !has_cms_signature) {
        MacosCodesignStatus::Adhoc
    } else if authority.is_some() || has_cms_signature || team_id.is_some() {
        MacosCodesignStatus::Persistent {
            identifier,
            authority,
            team_id,
        }
    } else {
        let summary = stderr
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or("unrecognized codesign output")
            .to_string();
        MacosCodesignStatus::Unknown(summary)
    }
}

#[cfg(any(target_os = "macos", test))]
fn parse_codesign_identity_for_autosign(
    env_override: Option<&str>,
    find_identity_stdout: &str,
) -> Option<String> {
    if let Some(raw) = env_override {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }

    let mut local_signer_hashes: Vec<String> = Vec::new();
    for raw_line in find_identity_stdout.lines() {
        if raw_line.contains("CSSMERR_") {
            continue;
        }
        let Some(paren_idx) = raw_line.find(')') else {
            continue;
        };
        let after_paren = raw_line[paren_idx + 1..].trim_start();
        let Some((hash, rest)) = after_paren.split_once(char::is_whitespace) else {
            continue;
        };
        if hash.len() < 16 || !hash.chars().all(|c| c.is_ascii_hexdigit()) {
            continue;
        }
        let rest = rest.trim_start();
        let Some(after_open_quote) = rest.strip_prefix('"') else {
            continue;
        };
        let Some(close_quote_idx) = after_open_quote.find('"') else {
            continue;
        };
        let name = &after_open_quote[..close_quote_idx];
        if name == MACOS_DEFAULT_SIGNER {
            local_signer_hashes.push(hash.to_string());
        }
    }

    match local_signer_hashes.len() {
        0 => None,
        1 => Some(MACOS_DEFAULT_SIGNER.to_string()),
        _ => local_signer_hashes.into_iter().next(),
    }
}

#[cfg(any(target_os = "macos", test))]
fn format_macos_codesign_finding(
    bin: &Path,
    status: &MacosCodesignStatus,
) -> starfane_adapters::DoctorFinding {
    match status {
        MacosCodesignStatus::Persistent {
            identifier,
            authority,
            team_id,
        } => {
            let mut parts = Vec::new();
            if let Some(auth) = authority.as_deref().filter(|s| !s.is_empty()) {
                parts.push(auth.to_string());
            }
            if let Some(tid) = team_id.as_deref().filter(|s| !s.is_empty()) {
                let already_in_auth = authority.as_deref().is_some_and(|a| a.contains(tid));
                if !already_in_auth {
                    parts.push(format!("team {tid}"));
                }
            }
            if let Some(id) = identifier.as_deref().filter(|s| !s.is_empty()) {
                parts.push(format!("identifier {id}"));
            }
            let detail = if parts.is_empty() {
                "verified".to_string()
            } else {
                parts.join(", ")
            };
            starfane_adapters::DoctorFinding {
                id: "macos.codesign".into(),
                agent: None,
                level: starfane_adapters::Level::Ok,
                message: format!(
                    "[macos] {} signed with persistent identity ({detail})",
                    bin.display()
                ),
                fix_hint: None,
            }
        }
        MacosCodesignStatus::Adhoc => starfane_adapters::DoctorFinding {
            id: "macos.codesign".into(),
            agent: None,
            level: starfane_adapters::Level::Warn,
            message: format!(
                "[macos] {} uses ad-hoc signature (macOS TCC folder permissions reset on rebuild)",
                bin.display()
            ),
            fix_hint: Some("run ./scripts/setup-macos-codesign.sh".into()),
        },
        MacosCodesignStatus::Unsigned => starfane_adapters::DoctorFinding {
            id: "macos.codesign".into(),
            agent: None,
            level: starfane_adapters::Level::Warn,
            message: format!(
                "[macos] {} is unsigned (macOS TCC folder permissions reset on rebuild)",
                bin.display()
            ),
            fix_hint: Some("run ./scripts/setup-macos-codesign.sh".into()),
        },
        MacosCodesignStatus::Unknown(reason) => starfane_adapters::DoctorFinding {
            id: "macos.codesign".into(),
            agent: None,
            level: starfane_adapters::Level::Warn,
            message: format!(
                "[macos] {} code signature could not be verified ({reason})",
                bin.display()
            ),
            fix_hint: Some("run ./scripts/codesign-macos.sh".into()),
        },
    }
}

#[cfg(target_os = "macos")]
fn inspect_macos_codesign(bin: &Path) -> MacosCodesignStatus {
    match Command::new("codesign").arg("-dvv").arg(bin).output() {
        Ok(out) => {
            let stderr = String::from_utf8_lossy(&out.stderr);
            if stderr.trim().is_empty() {
                let stdout = String::from_utf8_lossy(&out.stdout);
                parse_codesign_display(&stdout)
            } else {
                parse_codesign_display(&stderr)
            }
        }
        Err(e) => MacosCodesignStatus::Unknown(format!("run codesign: {e}")),
    }
}

#[cfg(target_os = "macos")]
pub(crate) fn doctor_macos_codesign(
    home: &Path,
    fallback_bin: &Path,
) -> starfane_adapters::DoctorFinding {
    let target_bin = resolve_service_bin_with(Some(home), Some(fallback_bin.to_path_buf()))
        .unwrap_or_else(|_| fallback_bin.to_path_buf());
    let status = inspect_macos_codesign(&target_bin);
    format_macos_codesign_finding(&target_bin, &status)
}

#[cfg(any(target_os = "macos", test))]
fn macos_plist_uses_trampoline(plist_contents: &str, launcher_bin: &Path) -> bool {
    let launcher_escaped = xml_escape(&launcher_bin.to_string_lossy());
    let target_key = format!("<key>{MACOS_LAUNCHD_TARGET_ENV}</key>");
    plist_contents.contains(&target_key)
        && plist_contents.contains(&format!("<string>{launcher_escaped}</string>"))
}

#[cfg(any(target_os = "macos", test))]
fn trampoline_matches_real_identity(
    trampoline_status: &MacosCodesignStatus,
    real_status: &MacosCodesignStatus,
) -> bool {
    match (trampoline_status, real_status) {
        (
            MacosCodesignStatus::Persistent {
                identifier: ti,
                authority: ta,
                team_id: tt,
            },
            MacosCodesignStatus::Persistent {
                identifier: ri,
                authority: ra,
                team_id: rt,
            },
        ) => ti == ri && ta == ra && tt == rt,
        // When `real_bin` is not persistently signed, keep an already-valid trampoline untouched
        // so deploys never churn its CDHash/LWCR.
        (
            MacosCodesignStatus::Persistent { .. } | MacosCodesignStatus::Adhoc,
            MacosCodesignStatus::Adhoc
            | MacosCodesignStatus::Unsigned
            | MacosCodesignStatus::Unknown(_),
        ) => true,
        _ => false,
    }
}

#[cfg(target_os = "macos")]
fn verify_macos_codesign(bin: &Path) -> Result<(), String> {
    let out = Command::new("codesign")
        .args(["--verify", "--verbose=1"])
        .arg(bin)
        .output()
        .map_err(|e| format!("failed to execute codesign --verify: {e}"))?;
    if out.status.success() {
        return Ok(());
    }
    Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
}

#[cfg(target_os = "macos")]
fn resolve_macos_autosign_identity() -> (Option<String>, Option<String>) {
    let env_id = std::env::var("STARFANE_CODESIGN_IDENTITY").ok();
    let find_out = match Command::new("security")
        .args(["find-identity", "-v", "-p", "codesigning"])
        .output()
    {
        Ok(o) => String::from_utf8_lossy(&o.stdout).into_owned(),
        Err(_) => String::new(),
    };
    let sign_spec = parse_codesign_identity_for_autosign(env_id.as_deref(), &find_out);
    (env_id, sign_spec)
}

#[cfg(target_os = "macos")]
fn maybe_autosign_macos_service_bin(bin_path: &Path) {
    let real_bin = if fs::symlink_metadata(bin_path).is_ok_and(|m| m.file_type().is_symlink()) {
        fs::canonicalize(bin_path).unwrap_or_else(|_| bin_path.to_path_buf())
    } else {
        bin_path.to_path_buf()
    };

    match inspect_macos_codesign(&real_bin) {
        MacosCodesignStatus::Persistent { .. } | MacosCodesignStatus::Unknown(_) => return,
        MacosCodesignStatus::Adhoc | MacosCodesignStatus::Unsigned => {}
    }

    let (env_id, Some(sign_spec)) = resolve_macos_autosign_identity() else {
        return;
    };

    let parent = real_bin.parent().unwrap_or_else(|| Path::new("."));
    let file_name = real_bin
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("starfane");
    let tmp_bin = parent.join(format!(".{file_name}.codesign.{}", std::process::id()));
    if let Err(e) = fs::copy(&real_bin, &tmp_bin) {
        eprintln!(
            "starfane service install: warning: could not stage {} for codesign: {e}",
            real_bin.display()
        );
        return;
    }
    let _ = fs::set_permissions(&tmp_bin, fs::Permissions::from_mode(0o755));

    let sign_res = Command::new("codesign")
        .args([
            "--force",
            "--sign",
            &sign_spec,
            "--identifier",
            MACOS_CODESIGN_IDENTIFIER,
        ])
        .arg(&tmp_bin)
        .output();
    match sign_res {
        Ok(out) if out.status.success() => {}
        Ok(out) => {
            let _ = fs::remove_file(&tmp_bin);
            let err_txt = String::from_utf8_lossy(&out.stderr);
            eprintln!(
                "starfane service install: warning: codesign failed for {} ({}): {}",
                real_bin.display(),
                out.status,
                err_txt.trim()
            );
            return;
        }
        Err(e) => {
            let _ = fs::remove_file(&tmp_bin);
            eprintln!("starfane service install: warning: failed to execute codesign: {e}");
            return;
        }
    }

    if let Err(detail) = verify_macos_codesign(&tmp_bin) {
        let _ = fs::remove_file(&tmp_bin);
        eprintln!(
            "starfane service install: warning: codesign verify failed for {}: {detail}",
            real_bin.display()
        );
        return;
    }

    if let Err(e) = fs::rename(&tmp_bin, &real_bin) {
        let _ = fs::remove_file(&tmp_bin);
        eprintln!(
            "starfane service install: warning: could not replace signed binary {}: {e}",
            real_bin.display()
        );
        return;
    }
    let display_identity = env_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(MACOS_DEFAULT_SIGNER);
    eprintln!(
        "[starfane] signed {} with identity '{}' ({})",
        real_bin.display(),
        display_identity,
        MACOS_CODESIGN_IDENTIFIER
    );
}

/// Ensure the immutable signed macOS LaunchAgent trampoline exists at
/// `<state_dir>/launchd/starfane`.
///
/// The basename stays `starfane` so macOS Login Items keeps displaying `"starfane"`.
/// Once valid and matching `real_bin`'s persistent signing identity, the trampoline is
/// NEVER overwritten on subsequent deploys (0 writes, 0 `mtime` change, 0 `CDHash`/`LWCR` change).
#[cfg(target_os = "macos")]
fn ensure_macos_launchd_trampoline(state_dir: &Path, real_bin: &Path) -> Result<PathBuf, String> {
    maybe_autosign_macos_service_bin(real_bin);

    let launchd_dir = state_dir.join("launchd");
    let trampoline = launchd_dir.join("starfane");
    let marker = launchd_dir.join(MACOS_TRAMPOLINE_MARKER);

    if is_executable_file(&trampoline)
        && marker.is_file()
        && verify_macos_codesign(&trampoline).is_ok()
    {
        let tramp_status = inspect_macos_codesign(&trampoline);
        let real_status = inspect_macos_codesign(real_bin);
        if trampoline_matches_real_identity(&tramp_status, &real_status) {
            return Ok(trampoline);
        }
    }

    fs::create_dir_all(&launchd_dir)
        .map_err(|e| format!("create {}: {e}", launchd_dir.display()))?;
    let tmp_bin = launchd_dir.join(format!(".starfane.tmp.{}", std::process::id()));

    let res: Result<(), String> = (|| {
        fs::copy(real_bin, &tmp_bin).map_err(|e| {
            format!(
                "copy trampoline {} -> {}: {e}",
                real_bin.display(),
                tmp_bin.display()
            )
        })?;
        fs::set_permissions(&tmp_bin, fs::Permissions::from_mode(0o755))
            .map_err(|e| format!("chmod 0755 {}: {e}", tmp_bin.display()))?;

        let (_, sign_spec) = resolve_macos_autosign_identity();
        let sign_target = sign_spec.as_deref().unwrap_or("-");
        let sign_out = Command::new("codesign")
            .args([
                "--force",
                "--sign",
                sign_target,
                "--identifier",
                MACOS_CODESIGN_IDENTIFIER,
            ])
            .arg(&tmp_bin)
            .output()
            .map_err(|e| format!("run codesign for trampoline: {e}"))?;
        if !sign_out.status.success() {
            let err_txt = String::from_utf8_lossy(&sign_out.stderr);
            return Err(format!(
                "codesign trampoline {} failed ({}): {}",
                tmp_bin.display(),
                sign_out.status,
                err_txt.trim()
            ));
        }

        verify_macos_codesign(&tmp_bin)
            .map_err(|detail| format!("codesign verify trampoline failed: {detail}"))?;
        fs::rename(&tmp_bin, &trampoline).map_err(|e| {
            format!(
                "rename {} -> {}: {e}",
                tmp_bin.display(),
                trampoline.display()
            )
        })?;
        write_file_0644_atomic(&marker, "v1\n", Some(&launchd_dir), None)?;
        Ok(())
    })();

    if res.is_err() {
        let _ = fs::remove_file(&tmp_bin);
    }
    res.map(|()| trampoline)
}

#[cfg(target_os = "macos")]
fn execute_macos(action: ServiceAction) -> Result<ServiceReport, String> {
    let home = home_dir()?;
    let state_dir = paths::state_dir();
    let socket_path = paths::socket_path();
    let pid_path = paths::pid_path();
    let plist_path = home
        .join("Library")
        .join("LaunchAgents")
        .join(format!("{MACOS_LABEL}.plist"));
    let stdout_log = state_dir.join("launchd.stdout.log");
    let stderr_log = state_dir.join("launchd.stderr.log");
    let uid = current_uid();
    let domain_target = format!("gui/{uid}");
    let service_target = format!("{domain_target}/{MACOS_LABEL}");

    match action {
        ServiceAction::Install => {
            fs::create_dir_all(&state_dir)
                .map_err(|e| format!("create {}: {e}", state_dir.display()))?;
            let real_bin = resolve_service_bin(&home)?;
            let launcher_bin = ensure_macos_launchd_trampoline(&state_dir, &real_bin)?;
            let path_env = build_service_path(&home);
            let mut service_env = collect_service_env();
            service_env.push((
                MACOS_LAUNCHD_TARGET_ENV.to_string(),
                real_bin.to_string_lossy().into_owned(),
            ));
            let plist =
                render_macos_plist(&launcher_bin, &home, &state_dir, &path_env, &service_env);
            let plist_changed = write_file_0644_atomic(
                &plist_path,
                &plist,
                Some(&state_dir),
                Some(&validate_plist_with_plutil),
            )?;
            let loaded_before = inspect_launchd(&service_target).loaded;

            if !plist_changed && loaded_before {
                stop_existing_daemon(&socket_path, &pid_path)?;
                if let Err(kick_err) = launchctl_kickstart(&service_target) {
                    if !inspect_launchd(&service_target).loaded {
                        let _ = Command::new("launchctl")
                            .args(["enable", &service_target])
                            .output();
                        launchctl_bootstrap(&domain_target, &plist_path)?;
                    } else {
                        return Err(kick_err);
                    }
                }
            } else {
                if plist_changed {
                    validate_plist_with_plutil(&plist_path)?;
                }
                let unloaded_existing = launchctl_bootout(&service_target)?;
                if unloaded_existing {
                    let wait_gone = Instant::now() + Duration::from_secs(2);
                    while Instant::now() < wait_gone && inspect_launchd(&service_target).loaded {
                        std::thread::sleep(POLL_INTERVAL);
                    }
                }

                stop_existing_daemon(&socket_path, &pid_path)?;
                let _ = Command::new("launchctl")
                    .args(["enable", &service_target])
                    .output();
                launchctl_bootstrap(&domain_target, &plist_path)?;
            }

            wait_for_daemon_ready(&socket_path, Some(&stderr_log))?;
            let inspect = inspect_launchd(&service_target);
            let daemon_pid = read_daemon_pid(&pid_path);
            let daemon_pid_alive = daemon_pid.is_some_and(unix_pid_alive);
            let (socket_reachable, health_ok) = probe_socket_and_health(&socket_path);

            Ok(ServiceReport {
                platform: "macos",
                manager: "launchd",
                unit_name: MACOS_LABEL.into(),
                service_file: plist_path,
                installed: true,
                loaded: inspect.loaded,
                running: inspect.running || health_ok,
                service_state: inspect.state,
                service_pid: inspect.pid.or(daemon_pid.filter(|_| daemon_pid_alive)),
                daemon_pid,
                daemon_pid_alive,
                socket_path,
                socket_reachable,
                health_ok,
                bin_path: Some(real_bin),
                stdout_log: Some(stdout_log),
                stderr_log: Some(stderr_log),
                removed: false,
            })
        }
        ServiceAction::Restart => {
            let real_bin = resolve_service_bin(&home)?;
            maybe_autosign_macos_service_bin(&real_bin);

            let launchd_dir = state_dir.join("launchd");
            let launcher_bin = launchd_dir.join("starfane");
            let marker_path = launchd_dir.join(MACOS_TRAMPOLINE_MARKER);
            let plist_ready = fs::read_to_string(&plist_path)
                .ok()
                .is_some_and(|raw| macos_plist_uses_trampoline(&raw, &launcher_bin));
            if !plist_ready || !marker_path.is_file() || !is_executable_file(&launcher_bin) {
                return execute_macos(ServiceAction::Install);
            }

            stop_existing_daemon(&socket_path, &pid_path)?;
            if inspect_launchd(&service_target).loaded {
                if let Err(kick_err) = launchctl_kickstart(&service_target) {
                    if !inspect_launchd(&service_target).loaded {
                        let _ = Command::new("launchctl")
                            .args(["enable", &service_target])
                            .output();
                        launchctl_bootstrap(&domain_target, &plist_path)?;
                    } else {
                        return Err(kick_err);
                    }
                }
            } else {
                let _ = Command::new("launchctl")
                    .args(["enable", &service_target])
                    .output();
                launchctl_bootstrap(&domain_target, &plist_path)?;
            }

            wait_for_daemon_ready(&socket_path, Some(&stderr_log))?;
            let inspect = inspect_launchd(&service_target);
            let daemon_pid = read_daemon_pid(&pid_path);
            let daemon_pid_alive = daemon_pid.is_some_and(unix_pid_alive);
            let (socket_reachable, health_ok) = probe_socket_and_health(&socket_path);

            Ok(ServiceReport {
                platform: "macos",
                manager: "launchd",
                unit_name: MACOS_LABEL.into(),
                service_file: plist_path,
                installed: true,
                loaded: inspect.loaded,
                running: inspect.running || health_ok,
                service_state: inspect.state,
                service_pid: inspect.pid.or(daemon_pid.filter(|_| daemon_pid_alive)),
                daemon_pid,
                daemon_pid_alive,
                socket_path,
                socket_reachable,
                health_ok,
                bin_path: Some(real_bin),
                stdout_log: Some(stdout_log),
                stderr_log: Some(stderr_log),
                removed: false,
            })
        }
        ServiceAction::Uninstall => {
            let unloaded = launchctl_bootout(&service_target)?;
            if unloaded {
                let wait_gone = Instant::now() + Duration::from_secs(3);
                while Instant::now() < wait_gone && UnixStream::connect(&socket_path).is_ok() {
                    std::thread::sleep(POLL_INTERVAL);
                }
            }
            let removed = match fs::remove_file(&plist_path) {
                Ok(()) => true,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
                Err(e) => return Err(format!("remove {}: {e}", plist_path.display())),
            };
            let _ = fs::remove_dir_all(state_dir.join("launchd"));
            let inspect = inspect_launchd(&service_target);
            let daemon_pid = read_daemon_pid(&pid_path);
            let daemon_pid_alive = daemon_pid.is_some_and(unix_pid_alive);
            let (socket_reachable, health_ok) = probe_socket_and_health(&socket_path);

            Ok(ServiceReport {
                platform: "macos",
                manager: "launchd",
                unit_name: MACOS_LABEL.into(),
                service_file: plist_path,
                installed: false,
                loaded: inspect.loaded,
                running: inspect.running,
                service_state: inspect.state,
                service_pid: inspect.pid,
                daemon_pid,
                daemon_pid_alive,
                socket_path,
                socket_reachable,
                health_ok,
                bin_path: None,
                stdout_log: Some(stdout_log),
                stderr_log: Some(stderr_log),
                removed,
            })
        }
        ServiceAction::Status => {
            let installed = plist_path.is_file();
            let inspect = inspect_launchd(&service_target);
            let daemon_pid = read_daemon_pid(&pid_path);
            let daemon_pid_alive = daemon_pid.is_some_and(unix_pid_alive);
            let (socket_reachable, health_ok) = probe_socket_and_health(&socket_path);
            let bin_path = resolve_service_bin(&home).ok();

            Ok(ServiceReport {
                platform: "macos",
                manager: "launchd",
                unit_name: MACOS_LABEL.into(),
                service_file: plist_path,
                installed,
                loaded: inspect.loaded,
                running: inspect.running,
                service_state: inspect.state,
                service_pid: inspect.pid,
                daemon_pid,
                daemon_pid_alive,
                socket_path,
                socket_reachable,
                health_ok,
                bin_path,
                stdout_log: Some(stdout_log),
                stderr_log: Some(stderr_log),
                removed: false,
            })
        }
    }
}

// ---------------------------------------------------------------------------
// Linux (systemd --user)
// ---------------------------------------------------------------------------

#[cfg(any(target_os = "linux", test))]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct SystemdInspect {
    loaded: bool,
    running: bool,
    state: String,
    pid: Option<i32>,
}

#[cfg(any(target_os = "linux", test))]
fn parse_systemctl_show(stdout: &str) -> SystemdInspect {
    let mut load_state = String::new();
    let mut active_state = String::new();
    let mut sub_state = String::new();
    let mut pid = None;

    for line in stdout.lines() {
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let v = v.trim();
        match k.trim() {
            "LoadState" => load_state = v.to_string(),
            "ActiveState" => active_state = v.to_string(),
            "SubState" => sub_state = v.to_string(),
            "MainPID" => {
                if let Ok(p) = v.parse::<i32>() {
                    if p > 0 {
                        pid = Some(p);
                    }
                }
            }
            _ => {}
        }
    }

    let loaded = !load_state.is_empty() && load_state != "not-found";
    let running = active_state == "active";
    let state = match (active_state.as_str(), sub_state.as_str()) {
        ("", _) => "unknown".into(),
        (a, "") => a.to_string(),
        (a, s) => format!("{a} ({s})"),
    };
    SystemdInspect {
        loaded,
        running,
        state,
        pid,
    }
}

#[cfg(target_os = "linux")]
fn systemd_unit_path(home: &Path) -> PathBuf {
    let cfg_home = std::env::var("XDG_CONFIG_HOME")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".config"));
    cfg_home.join("systemd").join("user").join(LINUX_UNIT_NAME)
}

#[cfg(target_os = "linux")]
fn inspect_systemd() -> SystemdInspect {
    let Ok(out) = Command::new("systemctl")
        .args([
            "--user",
            "show",
            LINUX_UNIT_NAME,
            "--property=LoadState,ActiveState,SubState,MainPID",
            "--no-pager",
        ])
        .output()
    else {
        return SystemdInspect {
            loaded: false,
            running: false,
            state: "unavailable".into(),
            pid: None,
        };
    };
    if !out.status.success() {
        return SystemdInspect {
            loaded: false,
            running: false,
            state: "unloaded".into(),
            pid: None,
        };
    }
    parse_systemctl_show(&String::from_utf8_lossy(&out.stdout))
}

#[cfg(target_os = "linux")]
fn run_systemctl(args: &[&str]) -> Result<(), String> {
    let out = Command::new("systemctl")
        .args(args)
        .output()
        .map_err(|e| format!("run systemctl {}: {e}", args.join(" ")))?;
    if out.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    Err(format!(
        "systemctl {} failed ({}): {}",
        args.join(" "),
        out.status,
        stderr.trim()
    ))
}

#[cfg(target_os = "linux")]
fn execute_linux(action: ServiceAction) -> Result<ServiceReport, String> {
    let home = home_dir()?;
    let state_dir = paths::state_dir();
    let socket_path = paths::socket_path();
    let pid_path = paths::pid_path();
    let unit_path = systemd_unit_path(&home);

    match action {
        ServiceAction::Install => {
            fs::create_dir_all(&state_dir)
                .map_err(|e| format!("create {}: {e}", state_dir.display()))?;
            let bin_path = resolve_service_bin(&home)?;
            let path_env = build_service_path(&home);
            let service_env = collect_service_env();
            let unit = render_systemd_unit(&bin_path, &home, &path_env, &service_env);
            let _ = write_file_0644_atomic(&unit_path, &unit, None, None)?;

            let _ = Command::new("systemctl")
                .args(["--user", "stop", LINUX_UNIT_NAME])
                .output();
            stop_existing_daemon(&socket_path, &pid_path)?;
            run_systemctl(&["--user", "daemon-reload"])?;
            run_systemctl(&["--user", "enable", "--now", LINUX_UNIT_NAME])?;

            wait_for_daemon_ready(&socket_path, None)?;
            let inspect = inspect_systemd();
            let daemon_pid = read_daemon_pid(&pid_path);
            let daemon_pid_alive = daemon_pid.is_some_and(unix_pid_alive);
            let (socket_reachable, health_ok) = probe_socket_and_health(&socket_path);

            Ok(ServiceReport {
                platform: "linux",
                manager: "systemd",
                unit_name: LINUX_UNIT_NAME.into(),
                service_file: unit_path,
                installed: true,
                loaded: inspect.loaded,
                running: inspect.running || health_ok,
                service_state: inspect.state,
                service_pid: inspect.pid.or(daemon_pid.filter(|_| daemon_pid_alive)),
                daemon_pid,
                daemon_pid_alive,
                socket_path,
                socket_reachable,
                health_ok,
                bin_path: Some(bin_path),
                stdout_log: None,
                stderr_log: None,
                removed: false,
            })
        }
        ServiceAction::Restart => {
            if !unit_path.is_file() {
                return execute_linux(ServiceAction::Install);
            }
            stop_existing_daemon(&socket_path, &pid_path)?;
            run_systemctl(&["--user", "restart", LINUX_UNIT_NAME])?;

            wait_for_daemon_ready(&socket_path, None)?;
            let inspect = inspect_systemd();
            let daemon_pid = read_daemon_pid(&pid_path);
            let daemon_pid_alive = daemon_pid.is_some_and(unix_pid_alive);
            let (socket_reachable, health_ok) = probe_socket_and_health(&socket_path);
            let bin_path = resolve_service_bin(&home).ok();

            Ok(ServiceReport {
                platform: "linux",
                manager: "systemd",
                unit_name: LINUX_UNIT_NAME.into(),
                service_file: unit_path,
                installed: true,
                loaded: inspect.loaded,
                running: inspect.running || health_ok,
                service_state: inspect.state,
                service_pid: inspect.pid.or(daemon_pid.filter(|_| daemon_pid_alive)),
                daemon_pid,
                daemon_pid_alive,
                socket_path,
                socket_reachable,
                health_ok,
                bin_path,
                stdout_log: None,
                stderr_log: None,
                removed: false,
            })
        }
        ServiceAction::Uninstall => {
            let _ = Command::new("systemctl")
                .args(["--user", "disable", "--now", LINUX_UNIT_NAME])
                .output();
            let removed = match fs::remove_file(&unit_path) {
                Ok(()) => true,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
                Err(e) => return Err(format!("remove {}: {e}", unit_path.display())),
            };
            let _ = Command::new("systemctl")
                .args(["--user", "daemon-reload"])
                .output();
            let inspect = inspect_systemd();
            let daemon_pid = read_daemon_pid(&pid_path);
            let daemon_pid_alive = daemon_pid.is_some_and(unix_pid_alive);
            let (socket_reachable, health_ok) = probe_socket_and_health(&socket_path);

            Ok(ServiceReport {
                platform: "linux",
                manager: "systemd",
                unit_name: LINUX_UNIT_NAME.into(),
                service_file: unit_path,
                installed: false,
                loaded: inspect.loaded,
                running: inspect.running,
                service_state: inspect.state,
                service_pid: inspect.pid,
                daemon_pid,
                daemon_pid_alive,
                socket_path,
                socket_reachable,
                health_ok,
                bin_path: None,
                stdout_log: None,
                stderr_log: None,
                removed,
            })
        }
        ServiceAction::Status => {
            let installed = unit_path.is_file();
            let inspect = inspect_systemd();
            let daemon_pid = read_daemon_pid(&pid_path);
            let daemon_pid_alive = daemon_pid.is_some_and(unix_pid_alive);
            let (socket_reachable, health_ok) = probe_socket_and_health(&socket_path);
            let bin_path = resolve_service_bin(&home).ok();

            Ok(ServiceReport {
                platform: "linux",
                manager: "systemd",
                unit_name: LINUX_UNIT_NAME.into(),
                service_file: unit_path,
                installed,
                loaded: inspect.loaded,
                running: inspect.running,
                service_state: inspect.state,
                service_pid: inspect.pid,
                daemon_pid,
                daemon_pid_alive,
                socket_path,
                socket_reachable,
                health_ok,
                bin_path,
                stdout_log: None,
                stderr_log: None,
                removed: false,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn make_temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "starfane_service_test_{label}_{}_{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn make_exec(path: &Path) {
        if let Some(p) = path.parent() {
            fs::create_dir_all(p).unwrap();
        }
        fs::write(path, "#!/bin/sh\nexit 0\n").unwrap();
        #[cfg(unix)]
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn render_macos_plist_includes_path_proxy_and_non_crashing_keepalive() {
        let plist = render_macos_plist(
            Path::new("/Users/demo/.local/bin/starfane"),
            Path::new("/Users/demo"),
            Path::new("/Users/demo/.local/state/starfane"),
            "/opt/homebrew/bin:/Users/demo/.nvm/versions/node/v22.23.1/bin:/usr/bin:/bin",
            &[
                ("HTTPS_PROXY".into(), "http://127.0.0.1:7890".into()),
                ("http_proxy".into(), "http://127.0.0.1:7890".into()),
                ("NO_PROXY".into(), "localhost,127.0.0.1".into()),
            ],
        );

        assert!(plist.contains("<key>Label</key>\n    <string>io.starfane.daemon</string>"));
        assert!(plist.contains("<string>/Users/demo/.local/bin/starfane</string>\n        <string>daemon</string>\n        <string>--foreground</string>"));
        assert!(plist.contains("<key>RunAtLoad</key>\n    <true/>"));
        assert!(plist.contains(
            "<key>KeepAlive</key>\n    <dict>\n        <key>SuccessfulExit</key>\n        <false/>\n    </dict>"
        ));
        assert!(plist.contains("<key>ProcessType</key>\n    <string>Interactive</string>"));
        assert!(plist.contains("<key>WorkingDirectory</key>\n    <string>/Users/demo</string>"));
        assert!(plist.contains(
            "<key>StandardOutPath</key>\n    <string>/Users/demo/.local/state/starfane/launchd.stdout.log</string>"
        ));
        assert!(plist.contains(
            "<key>StandardErrorPath</key>\n    <string>/Users/demo/.local/state/starfane/launchd.stderr.log</string>"
        ));
        assert!(plist.contains(
            "<key>PATH</key>\n        <string>/opt/homebrew/bin:/Users/demo/.nvm/versions/node/v22.23.1/bin:/usr/bin:/bin</string>"
        ));
        assert!(plist
            .contains("<key>HTTPS_PROXY</key>\n        <string>http://127.0.0.1:7890</string>"));
        assert!(
            plist.contains("<key>http_proxy</key>\n        <string>http://127.0.0.1:7890</string>")
        );
        assert!(plist.contains("<key>NO_PROXY</key>\n        <string>localhost,127.0.0.1</string>"));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn render_macos_plist_passes_plutil_lint() {
        let plist = render_macos_plist(
            Path::new("/Users/demo/.local/bin/starfane"),
            Path::new("/Users/demo"),
            Path::new("/Users/demo/.local/state/starfane"),
            "/opt/homebrew/bin:/usr/bin:/bin",
            &[
                ("HTTPS_PROXY".into(), "http://127.0.0.1:7890".into()),
                ("NO_PROXY".into(), "localhost,127.0.0.1".into()),
            ],
        );
        let mut child = Command::new("plutil")
            .args(["-lint", "-"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("spawn plutil");
        child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(plist.as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(
            out.status.success(),
            "plutil -lint failed: {} {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[test]
    fn render_macos_plist_escapes_xml_special_chars() {
        let plist = render_macos_plist(
            Path::new("/Users/a&b/<bin>'\"/starfane"),
            Path::new("/Users/a&b"),
            Path::new("/Users/a&b/.local/state/starfane"),
            "/usr/bin:/dir&1/<x>",
            &[(
                "HTTPS_PROXY".into(),
                "http://u:p&q=\"1\"'<2>@127.0.0.1:7890".into(),
            )],
        );

        assert!(plist.contains("/Users/a&amp;b/&lt;bin&gt;&apos;&quot;/starfane"));
        assert!(plist.contains("/usr/bin:/dir&amp;1/&lt;x&gt;"));
        assert!(plist.contains("http://u:p&amp;q=&quot;1&quot;&apos;&lt;2&gt;@127.0.0.1:7890"));
    }

    #[test]
    fn render_systemd_unit_formats_path_and_exec() {
        let unit = render_systemd_unit(
            Path::new("/home/demo/.local/bin/starfane"),
            Path::new("/home/demo"),
            "/home/demo/.local/bin:/usr/local/bin:/usr/bin:/bin",
            &[("HTTPS_PROXY".into(), "http://127.0.0.1:7890".into())],
        );

        assert!(unit.contains("WorkingDirectory=/home/demo\n"));
        assert!(unit.contains("ExecStart=/home/demo/.local/bin/starfane daemon --foreground\n"));
        assert!(unit.contains("Restart=on-failure\n"));
        assert!(unit
            .contains("Environment=\"PATH=/home/demo/.local/bin:/usr/local/bin:/usr/bin:/bin\"\n"));
        assert!(unit.contains("Environment=\"HTTPS_PROXY=http://127.0.0.1:7890\"\n"));
        assert!(unit.contains("WantedBy=default.target\n"));

        let spaced = render_systemd_unit(
            Path::new("/home/my user/bin/starfane"),
            Path::new("/home/my user"),
            "/usr/bin:/bin",
            &[],
        );
        assert!(spaced.contains("WorkingDirectory=\"/home/my user\"\n"));
        assert!(spaced.contains("ExecStart=\"/home/my user/bin/starfane\" daemon --foreground\n"));
    }

    #[test]
    fn resolve_service_bin_prefers_local_bin_starfane() {
        let tmp = make_temp_dir("bin_pref");
        let preferred = tmp.join(".local/bin/starfane");
        let fallback = tmp.join("target/release/starfane");
        make_exec(&fallback);

        let r1 = resolve_service_bin_with(Some(&tmp), Some(fallback.clone())).unwrap();
        assert_eq!(r1, fallback);

        make_exec(&preferred);
        let r2 = resolve_service_bin_with(Some(&tmp), Some(fallback)).unwrap();
        assert_eq!(r2, preferred);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn build_service_path_deduplicates_and_discovers_nvm_tools() {
        let tmp = make_temp_dir("path_disc");
        let nvm_dir = tmp.join("nvm");
        let v20 = nvm_dir.join("versions/node/v20.11.0/bin");
        let v22 = nvm_dir.join("versions/node/v22.23.1/bin");
        make_exec(&v20.join("node"));
        make_exec(&v22.join("lark-cli"));
        make_exec(&v22.join("codex"));
        make_exec(&v22.join("node"));
        let custom_tool_dir = tmp.join("custom/bin");
        make_exec(&custom_tool_dir.join("agy"));

        let built = build_service_path_with(
            Some("/usr/local/bin/:/usr/bin:/usr/local/bin"),
            Some(&tmp),
            Some(&nvm_dir),
            None,
            std::slice::from_ref(&custom_tool_dir),
        );
        let entries: Vec<&str> = built.split(':').collect();
        let uniq: HashSet<&str> = entries.iter().copied().collect();
        assert_eq!(
            entries.len(),
            uniq.len(),
            "PATH entries must be deduplicated: {built}"
        );
        assert!(entries.contains(&"/opt/homebrew/bin"));
        assert!(entries.contains(&"/usr/local/bin"));
        assert!(entries.contains(&tmp.join(".local/bin").to_string_lossy().as_ref()));
        assert!(entries.contains(&tmp.join(".cargo/bin").to_string_lossy().as_ref()));
        assert!(entries.contains(&v22.to_string_lossy().as_ref()));
        assert!(entries.contains(&custom_tool_dir.to_string_lossy().as_ref()));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn collect_proxy_env_preserves_upper_and_lower() {
        let mut map = HashMap::new();
        map.insert("HTTPS_PROXY", "http://127.0.0.1:7890");
        map.insert("https_proxy", "http://127.0.0.1:7890");
        map.insert("NO_PROXY", "localhost,127.0.0.1");
        map.insert("HTTP_PROXY", "  ");

        let collected = collect_proxy_env_with(&|k| map.get(k).map(|v| (*v).to_string()));
        assert_eq!(
            collected,
            vec![
                ("HTTPS_PROXY".into(), "http://127.0.0.1:7890".into()),
                ("NO_PROXY".into(), "localhost,127.0.0.1".into()),
                ("https_proxy".into(), "http://127.0.0.1:7890".into()),
            ]
        );
    }

    #[test]
    fn collect_locale_env_preserves_utf8_and_injects_fallback_when_unset() {
        let empty = HashMap::<&str, &str>::new();
        let fallback = collect_locale_env_with(&|k| empty.get(k).map(|v| (*v).to_string()));
        assert_eq!(
            fallback,
            vec![("LANG".into(), default_utf8_locale().to_string())]
        );

        let mut c_only = HashMap::new();
        c_only.insert("LC_ALL", "C");
        c_only.insert("LANG", "C");
        let fixed_c = collect_locale_env_with(&|k| c_only.get(k).map(|v| (*v).to_string()));
        assert_eq!(
            fixed_c,
            vec![("LANG".into(), default_utf8_locale().to_string())]
        );

        let mut utf8 = HashMap::new();
        utf8.insert("LANG", "zh_CN.UTF-8");
        utf8.insert("LC_CTYPE", "zh_CN.UTF-8");
        let kept = collect_locale_env_with(&|k| utf8.get(k).map(|v| (*v).to_string()));
        assert_eq!(
            kept,
            vec![
                ("LANG".into(), "zh_CN.UTF-8".into()),
                ("LC_CTYPE".into(), "zh_CN.UTF-8".into()),
            ]
        );
    }

    #[test]
    fn parses_launchctl_and_systemctl_outputs() {
        let print_out = "\
gui/501/io.starfane.daemon = {
    active count = 1
    state = running
    pid = 54015
}
";
        let lp = parse_launchctl_print(print_out);
        assert!(lp.loaded);
        assert!(lp.running);
        assert_eq!(lp.state, "running");
        assert_eq!(lp.pid, Some(54015));

        let list_out = "{\n\t\"Label\" = \"io.starfane.daemon\";\n\t\"PID\" = 4242;\n};\n";
        let ll = parse_launchctl_list_entry(list_out).unwrap();
        assert!(ll.loaded);
        assert!(ll.running);
        assert_eq!(ll.pid, Some(4242));

        let sys_out = "LoadState=loaded\nActiveState=active\nSubState=running\nMainPID=7788\n";
        let si = parse_systemctl_show(sys_out);
        assert!(si.loaded);
        assert!(si.running);
        assert_eq!(si.state, "active (running)");
        assert_eq!(si.pid, Some(7788));
    }

    #[test]
    fn parses_macos_codesign_display_variants_and_formats_findings() {
        let bin = Path::new("/Users/example/.local/bin/starfane");
        assert_eq!(MACOS_CODESIGN_IDENTIFIER, "io.starfane.cli");
        assert_eq!(MACOS_DEFAULT_SIGNER, "Starfane Local Signer");

        // 1. Linker-signed ad-hoc output from `codesign -dv`
        let linker_adhoc = "\
Executable=/Users/example/.local/bin/starfane
Identifier=starfane-6f21b65d59736cf4
Format=Mach-O thin (arm64)
CodeDirectory v=20400 size=94168 flags=0x20002(adhoc,linker-signed) hashes=2939+0 location=embedded
Signature=adhoc
Info.plist=not bound
TeamIdentifier=not set
Sealed Resources=none
Internal requirements=none
";
        let st_adhoc = parse_codesign_display(linker_adhoc);
        assert_eq!(st_adhoc, MacosCodesignStatus::Adhoc);
        let finding_adhoc = format_macos_codesign_finding(bin, &st_adhoc);
        assert_eq!(finding_adhoc.level, starfane_adapters::Level::Warn);
        assert_eq!(
            finding_adhoc.message,
            "[macos] /Users/example/.local/bin/starfane uses ad-hoc signature (macOS TCC folder permissions reset on rebuild)"
        );
        assert_eq!(
            finding_adhoc.fix_hint.as_deref(),
            Some("run ./scripts/setup-macos-codesign.sh")
        );

        // 2. Persistent local certificate output from `codesign -dvv`
        let local_cert_dvv = "\
Executable=/Users/example/.local/bin/starfane
Identifier=io.starfane.cli
Format=Mach-O thin (arm64)
CodeDirectory v=20400 size=23752 flags=0x0(none) hashes=735+2 location=embedded
Signature size=1697
Authority=Starfane Local Signer
Signed Time=Dec 4, 2026 at 00:20:00
Info.plist=not bound
TeamIdentifier=not set
Sealed Resources=none
Internal requirements count=1 size=92
";
        let st_local = parse_codesign_display(local_cert_dvv);
        assert_eq!(
            st_local,
            MacosCodesignStatus::Persistent {
                identifier: Some("io.starfane.cli".into()),
                authority: Some("Starfane Local Signer".into()),
                team_id: None,
            }
        );
        let finding_local = format_macos_codesign_finding(bin, &st_local);
        assert_eq!(finding_local.level, starfane_adapters::Level::Ok);
        assert_eq!(
            finding_local.message,
            "[macos] /Users/example/.local/bin/starfane signed with persistent identity (Starfane Local Signer, identifier io.starfane.cli)"
        );
        assert!(finding_local.fix_hint.is_none());

        // 3. Persistent certificate output from `codesign -dv` (verbose=1 omits Authority=)
        let local_cert_dv = "\
Executable=/Users/example/.local/bin/starfane
Identifier=io.starfane.cli
Format=Mach-O thin (arm64)
CodeDirectory v=20400 size=23752 flags=0x0(none) hashes=735+2 location=embedded
Signature size=1697
Signed Time=Dec 4, 2026 at 00:20:00
Info.plist=not bound
TeamIdentifier=H7V7XYVQ7D
Sealed Resources=none
Internal requirements count=1 size=92
";
        let st_dv = parse_codesign_display(local_cert_dv);
        assert_eq!(
            st_dv,
            MacosCodesignStatus::Persistent {
                identifier: Some("io.starfane.cli".into()),
                authority: None,
                team_id: Some("H7V7XYVQ7D".into()),
            }
        );
        let finding_dv = format_macos_codesign_finding(bin, &st_dv);
        assert_eq!(finding_dv.level, starfane_adapters::Level::Ok);
        assert_eq!(
            finding_dv.message,
            "[macos] /Users/example/.local/bin/starfane signed with persistent identity (team H7V7XYVQ7D, identifier io.starfane.cli)"
        );

        // 4. Unsigned binary
        let unsigned_err = "/Users/example/.local/bin/starfane: code object is not signed at all\n";
        assert_eq!(
            parse_codesign_display(unsigned_err),
            MacosCodesignStatus::Unsigned
        );
    }

    #[test]
    fn parses_security_find_identity_for_autosign() {
        let empty = "     0 valid identities found\n";
        assert_eq!(parse_codesign_identity_for_autosign(None, empty), None);

        let untrusted = "  1) 4A1B2C3D4E5F60718293A4B5C6D7E8F901234567 \"Starfane Local Signer\" (CSSMERR_TP_NOT_TRUSTED)\n     0 valid identities found\n";
        assert_eq!(parse_codesign_identity_for_autosign(None, untrusted), None);

        let valid_single = "  1) 4A1B2C3D4E5F60718293A4B5C6D7E8F901234567 \"Starfane Local Signer\"\n     1 valid identities found\n";
        assert_eq!(
            parse_codesign_identity_for_autosign(None, valid_single).as_deref(),
            Some("Starfane Local Signer")
        );
        assert_eq!(
            parse_codesign_identity_for_autosign(Some("Custom Cert"), empty).as_deref(),
            Some("Custom Cert")
        );

        let valid_duplicate = "\
  1) 4A1B2C3D4E5F60718293A4B5C6D7E8F901234567 \"Starfane Local Signer\"
  2) 99887766554433221100FFEEDDCCBBAA99887766 \"Starfane Local Signer\"
     2 valid identities found
";
        assert_eq!(
            parse_codesign_identity_for_autosign(None, valid_duplicate).as_deref(),
            Some("4A1B2C3D4E5F60718293A4B5C6D7E8F901234567")
        );
    }

    #[test]
    fn write_file_0644_atomic_is_idempotent_and_stages_outside_dest_dir() {
        let tmp = make_temp_dir("atomic_idempotent");
        let dest_dir = tmp.join("LaunchAgents");
        let stage_dir = tmp.join("state");
        fs::create_dir_all(&dest_dir).unwrap();
        let dest = dest_dir.join("io.starfane.daemon.plist");

        let first = write_file_0644_atomic(&dest, "v1\n", Some(&stage_dir), None).unwrap();
        assert!(first);
        assert_eq!(fs::read_to_string(&dest).unwrap(), "v1\n");
        let mtime1 = fs::metadata(&dest).unwrap().modified().unwrap();

        let second = write_file_0644_atomic(&dest, "v1\n", Some(&stage_dir), None).unwrap();
        assert!(!second);
        let mtime2 = fs::metadata(&dest).unwrap().modified().unwrap();
        assert_eq!(mtime1, mtime2);

        let err = write_file_0644_atomic(
            &dest,
            "bad\n",
            Some(&stage_dir),
            Some(&|_p| Err("lint rejected".into())),
        );
        assert!(err.is_err());
        assert_eq!(fs::read_to_string(&dest).unwrap(), "v1\n");

        let dest_entries: Vec<_> = fs::read_dir(&dest_dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(dest_entries, vec!["io.starfane.daemon.plist"]);
        assert_eq!(fs::read_dir(&stage_dir).unwrap().count(), 0);

        let third = write_file_0644_atomic(&dest, "v2\n", Some(&stage_dir), None).unwrap();
        assert!(third);
        assert_eq!(fs::read_to_string(&dest).unwrap(), "v2\n");

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn macos_plist_trampoline_detection_and_identity_matching() {
        let launcher = Path::new("/Users/demo/.local/state/starfane/launchd/starfane");
        let real = Path::new("/Users/demo/.local/bin/starfane");
        let legacy = render_macos_plist(
            real,
            Path::new("/Users/demo"),
            Path::new("/Users/demo/.local/state/starfane"),
            "/usr/bin:/bin",
            &[],
        );
        assert!(!macos_plist_uses_trampoline(&legacy, launcher));

        let tramp_plist = render_macos_plist(
            launcher,
            Path::new("/Users/demo"),
            Path::new("/Users/demo/.local/state/starfane"),
            "/usr/bin:/bin",
            &[(
                MACOS_LAUNCHD_TARGET_ENV.into(),
                real.to_string_lossy().into_owned(),
            )],
        );
        assert!(tramp_plist.contains("<key>STARFANE_LAUNCHD_TARGET</key>"));
        assert!(tramp_plist.contains("<string>/Users/demo/.local/bin/starfane</string>"));
        assert!(macos_plist_uses_trampoline(&tramp_plist, launcher));

        let p_a = MacosCodesignStatus::Persistent {
            identifier: Some("io.starfane.cli".into()),
            authority: Some("Starfane Local Signer".into()),
            team_id: None,
        };
        let p_b = MacosCodesignStatus::Persistent {
            identifier: Some("io.starfane.cli".into()),
            authority: Some("Developer ID Application: Demo".into()),
            team_id: Some("TEAM123".into()),
        };
        assert!(trampoline_matches_real_identity(&p_a, &p_a));
        assert!(!trampoline_matches_real_identity(&p_a, &p_b));
        assert!(!trampoline_matches_real_identity(
            &MacosCodesignStatus::Adhoc,
            &p_a
        ));
        assert!(trampoline_matches_real_identity(
            &MacosCodesignStatus::Adhoc,
            &MacosCodesignStatus::Adhoc
        ));
        assert!(trampoline_matches_real_identity(
            &p_a,
            &MacosCodesignStatus::Unsigned
        ));
        assert!(!trampoline_matches_real_identity(
            &MacosCodesignStatus::Unsigned,
            &MacosCodesignStatus::Unsigned
        ));
    }

    #[test]
    fn service_action_restart_formats_json_and_human() {
        assert_eq!(ServiceAction::Restart.as_str(), "restart");
        let rep = ServiceReport {
            platform: "macos",
            manager: "launchd",
            unit_name: MACOS_LABEL.into(),
            service_file: PathBuf::from(
                "/Users/demo/Library/LaunchAgents/io.starfane.daemon.plist",
            ),
            installed: true,
            loaded: true,
            running: true,
            service_state: "running".into(),
            service_pid: Some(1234),
            daemon_pid: Some(1234),
            daemon_pid_alive: true,
            socket_path: PathBuf::from("/Users/demo/.local/state/starfane/starfaned.sock"),
            socket_reachable: true,
            health_ok: true,
            bin_path: Some(PathBuf::from("/Users/demo/.local/bin/starfane")),
            stdout_log: Some(PathBuf::from(
                "/Users/demo/.local/state/starfane/launchd.stdout.log",
            )),
            stderr_log: Some(PathBuf::from(
                "/Users/demo/.local/state/starfane/launchd.stderr.log",
            )),
            removed: false,
        };
        let j = rep.to_json(ServiceAction::Restart);
        assert_eq!(j["action"], "restart");
        assert_eq!(j["ok"], true);
        let h = rep.format_human(ServiceAction::Restart);
        assert!(h.starts_with("starfane service restarted (launchd: io.starfane.daemon)"));
        assert!(h.contains("bin:    /Users/demo/.local/bin/starfane"));
    }
}
