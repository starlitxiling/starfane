//! Interactive tmux terminal ACP bridge for DeepSeek Harness (`starfane dsh-session`).
//!
//! Spawns `dsh --profile acp` over JSON-RPC stdio, mounts `starfane mcp --agent dsh` natively
//! into the ACP session, drives multi-turn prompts in raw TTY mode with DECSET bracketed paste
//! (`\x1b[?2004h`), ephemeral busy spinner, `Esc` / `Ctrl+C` turn cancellation, parseable
//! TUI permission dialogs, image attachment blocks, and structured `starfane_emit` lifecycle events.

use clap::Args;
use serde_json::{json, Value};
use starfane_adapters::doctor::DEFAULT_MACOS_DSH_CLI;
use starfane_proto::{id::now_ms, truncate_chars, AgentKind, Effort};
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{self, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;

const MAX_IMAGE_BYTES: u64 = 10 * 1024 * 1024;
const MAX_IMAGES_PER_PROMPT: usize = 8;
const NON_TTY_PASTE_COALESCE_MS: u64 = 450;
const ESC_DISAMBIGUATE_MS: u64 = 25;
const IDLE_CTRL_C_EXIT_WINDOW_MS: u64 = 2_000;
const SPINNER_TICK_MS: u64 = 240;
const DESKTOP_LOCK_IDLE_QUIET_SECS: u64 = 15;
const PASTE_START: &str = "\x1b[200~";
const PASTE_END: &str = "\x1b[201~";
const SPINNER_FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

#[derive(Debug, Clone, Args)]
pub struct DshSessionArgs {
    /// Working directory for the DeepSeek Harness session.
    #[arg(long)]
    pub cwd: Option<PathBuf>,
    /// Resume an existing persisted DeepSeek Harness session ID.
    #[arg(long)]
    pub resume: Option<String>,
    /// Model identifier (e.g. deepseek-v4-pro, sbtunnel/deepseek-v4-pro, deepseek-flash).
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

// ---------------------------------------------------------------------------
// Raw TTY Termios + Bracketed Paste Guard (macOS & Linux, zero extra crates)
// ---------------------------------------------------------------------------

mod raw_tty {
    use std::io::{self, Write};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Mutex, Once, OnceLock};

    static RAW_ACTIVE: AtomicBool = AtomicBool::new(false);
    static PANIC_HOOK_ONCE: Once = Once::new();

    #[cfg(target_os = "macos")]
    mod sys {
        use std::ffi::{c_int, c_ulong};

        const TCSANOW: c_int = 0;
        const ICRNL: c_ulong = 0x0000_0100;
        const IXON: c_ulong = 0x0000_0200;
        const ECHO: c_ulong = 0x0000_0008;
        const ISIG: c_ulong = 0x0000_0080;
        const ICANON: c_ulong = 0x0000_0100;
        const IEXTEN: c_ulong = 0x0000_0400;
        const VMIN: usize = 16;
        const VTIME: usize = 17;

        #[repr(C)]
        #[derive(Clone, Copy)]
        pub(super) struct Termios {
            c_iflag: c_ulong,
            c_oflag: c_ulong,
            c_cflag: c_ulong,
            c_lflag: c_ulong,
            c_cc: [u8; 20],
            c_ispeed: c_ulong,
            c_ospeed: c_ulong,
        }

        extern "C" {
            fn tcgetattr(fd: c_int, termios_p: *mut Termios) -> c_int;
            fn tcsetattr(fd: c_int, optional_actions: c_int, termios_p: *const Termios) -> c_int;
        }

        pub(super) fn enter_raw_stdin() -> Option<Termios> {
            // SAFETY: `orig` is zero-initialized plain-old-data matching Darwin `struct termios`.
            let mut orig: Termios = unsafe { std::mem::zeroed() };
            if unsafe { tcgetattr(0, &mut orig) } != 0 {
                return None;
            }
            let mut raw = orig;
            // Keep `c_oflag` (`OPOST | ONLCR`) intact so `\n` on stdout/stderr still renders `\r\n`.
            raw.c_iflag &= !(ICRNL | IXON);
            raw.c_lflag &= !(ICANON | ECHO | ISIG | IEXTEN);
            raw.c_cc[VMIN] = 1;
            raw.c_cc[VTIME] = 0;
            if unsafe { tcsetattr(0, TCSANOW, &raw) } != 0 {
                return None;
            }
            Some(orig)
        }

        pub(super) fn restore_stdin(saved: &Termios) {
            let _ = unsafe { tcsetattr(0, TCSANOW, saved) };
        }
    }

    #[cfg(all(
        target_os = "linux",
        any(
            target_arch = "x86_64",
            target_arch = "aarch64",
            target_arch = "arm",
            target_arch = "riscv64"
        )
    ))]
    mod sys {
        use std::ffi::c_int;

        const TCSANOW: c_int = 0;
        const ICRNL: u32 = 0o0000_400;
        const IXON: u32 = 0o0002_000;
        const ISIG: u32 = 0o0000_001;
        const ICANON: u32 = 0o0000_002;
        const ECHO: u32 = 0o0000_010;
        const IEXTEN: u32 = 0o0100_000;
        const VTIME: usize = 5;
        const VMIN: usize = 6;

        #[repr(C)]
        #[derive(Clone, Copy)]
        pub(super) struct Termios {
            c_iflag: u32,
            c_oflag: u32,
            c_cflag: u32,
            c_lflag: u32,
            c_line: u8,
            c_cc: [u8; 32],
            c_ispeed: u32,
            c_ospeed: u32,
        }

        extern "C" {
            fn tcgetattr(fd: c_int, termios_p: *mut Termios) -> c_int;
            fn tcsetattr(fd: c_int, optional_actions: c_int, termios_p: *const Termios) -> c_int;
        }

        pub(super) fn enter_raw_stdin() -> Option<Termios> {
            // SAFETY: `orig` is zero-initialized plain-old-data matching glibc `struct termios`.
            let mut orig: Termios = unsafe { std::mem::zeroed() };
            if unsafe { tcgetattr(0, &mut orig) } != 0 {
                return None;
            }
            let mut raw = orig;
            raw.c_iflag &= !(ICRNL | IXON);
            raw.c_lflag &= !(ICANON | ECHO | ISIG | IEXTEN);
            raw.c_cc[VMIN] = 1;
            raw.c_cc[VTIME] = 0;
            if unsafe { tcsetattr(0, TCSANOW, &raw) } != 0 {
                return None;
            }
            Some(orig)
        }

        pub(super) fn restore_stdin(saved: &Termios) {
            let _ = unsafe { tcsetattr(0, TCSANOW, saved) };
        }
    }

    #[cfg(not(any(
        target_os = "macos",
        all(
            target_os = "linux",
            any(
                target_arch = "x86_64",
                target_arch = "aarch64",
                target_arch = "arm",
                target_arch = "riscv64"
            )
        )
    )))]
    mod sys {
        #[derive(Clone, Copy)]
        pub(super) struct Termios;

        pub(super) fn enter_raw_stdin() -> Option<Termios> {
            None
        }

        pub(super) fn restore_stdin(_saved: &Termios) {}
    }

    fn saved_slot() -> &'static Mutex<Option<sys::Termios>> {
        static SAVED: OnceLock<Mutex<Option<sys::Termios>>> = OnceLock::new();
        SAVED.get_or_init(|| Mutex::new(None))
    }

    /// Idempotently disable bracketed paste (`\x1b[?2004l`), clear any active spinner line,
    /// and restore original termios on stdin.
    pub(super) fn restore_now() {
        if !RAW_ACTIVE.swap(false, Ordering::SeqCst) {
            return;
        }
        let mut out = io::stdout();
        let _ = out.write_all(b"\r\x1b[K\x1b[?2004l");
        let _ = out.flush();
        if let Ok(mut guard) = saved_slot().lock() {
            if let Some(orig) = guard.take() {
                sys::restore_stdin(&orig);
            }
        }
    }

    pub(super) struct RawTtyGuard;

    impl RawTtyGuard {
        pub(super) fn try_activate(stdin_is_tty: bool) -> Option<Self> {
            if !stdin_is_tty {
                return None;
            }
            let orig = sys::enter_raw_stdin()?;
            if let Ok(mut guard) = saved_slot().lock() {
                *guard = Some(orig);
            }
            RAW_ACTIVE.store(true, Ordering::SeqCst);
            PANIC_HOOK_ONCE.call_once(|| {
                let prev = std::panic::take_hook();
                std::panic::set_hook(Box::new(move |info| {
                    restore_now();
                    prev(info);
                }));
            });
            let mut out = io::stdout();
            let _ = out.write_all(b"\x1b[?2004h");
            let _ = out.flush();
            Some(Self)
        }
    }

    impl Drop for RawTtyGuard {
        fn drop(&mut self) {
            restore_now();
        }
    }
}

// ---------------------------------------------------------------------------
// Binary, Workspace Slug & Model / Effort Helpers
// ---------------------------------------------------------------------------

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

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DesktopLockDecision {
    NoHolders,
    Release { kill_pids: Vec<u32> },
    NonDesktopHolder { pid: u32 },
    BusyDesktop { pid: u32, reason: &'static str },
}

/// Pure classifier deciding whether open `session.lock` holder PIDs belong exclusively to an
/// **idle** `DeepSeek Harness.app` Desktop GUI instance (0 active child tool processes and no
/// recent `.zstd` writes) vs another CLI/ACP session or a busy Desktop task.
pub fn classify_desktop_lock_holders(
    holder_pids: &[u32],
    ps_output: &str,
    active_zstd_write: bool,
) -> DesktopLockDecision {
    if holder_pids.is_empty() {
        return DesktopLockDecision::NoHolders;
    }
    let mut proc_map: HashMap<u32, (u32, &str)> = HashMap::new();
    let mut children_map: HashMap<u32, Vec<(u32, &str)>> = HashMap::new();
    for raw in ps_output.lines() {
        let trimmed = raw.trim_start();
        if trimmed.is_empty() {
            continue;
        }
        let mut it = trimmed.split_whitespace();
        let Some(pid) = it.next().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        let Some(ppid) = it.next().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        let rest_start = trimmed
            .find(char::is_whitespace)
            .and_then(|i| {
                let after_pid = trimmed[i..].trim_start();
                after_pid.find(char::is_whitespace).map(|j| {
                    let offset = trimmed.len() - after_pid.len() + j;
                    trimmed[offset..].trim_start()
                })
            })
            .unwrap_or("");
        proc_map.insert(pid, (ppid, rest_start));
        children_map
            .entry(ppid)
            .or_default()
            .push((pid, rest_start));
    }

    let mut kill_pids: Vec<u32> = Vec::new();
    for &pid in holder_pids {
        let Some(&(ppid, cmd)) = proc_map.get(&pid) else {
            return DesktopLockDecision::NonDesktopHolder { pid };
        };
        let is_cli_or_acp = cmd.contains("--profile acp")
            || cmd.contains("--profile=acp")
            || cmd.contains("dsh-session")
            || cmd.contains("dsh-bridge");
        let is_desktop = !is_cli_or_acp
            && (cmd.contains("DeepSeek Harness.app") || cmd.contains("dsh-desktop-host"));
        if !is_desktop {
            return DesktopLockDecision::NonDesktopHolder { pid };
        }
        if let Some(kids) = children_map.get(&pid) {
            let has_tool_child = kids
                .iter()
                .any(|(_, kcmd)| !kcmd.contains("DeepSeek Harness Helper"));
            if has_tool_child {
                return DesktopLockDecision::BusyDesktop {
                    pid,
                    reason: "Desktop has active child tool/command processes",
                };
            }
        }
        if active_zstd_write {
            return DesktopLockDecision::BusyDesktop {
                pid,
                reason: "Desktop modified a locked session archive within the last 15s",
            };
        }
        if ppid > 1 {
            if let Some(&(_, pcmd)) = proc_map.get(&ppid) {
                if pcmd.contains("DeepSeek Harness.app/Contents/MacOS/DeepSeek Harness")
                    && !kill_pids.contains(&ppid)
                {
                    kill_pids.push(ppid);
                }
            }
        }
        if !kill_pids.contains(&pid) {
            kill_pids.push(pid);
        }
    }
    DesktopLockDecision::Release { kill_pids }
}

fn find_dsh_session_lock_path(cwd: &Path, session_id: &str) -> Option<PathBuf> {
    if session_id.is_empty()
        || session_id.contains('/')
        || session_id.contains('\\')
        || session_id.contains("..")
    {
        return None;
    }
    let home = PathBuf::from(std::env::var_os("HOME")?);
    let sessions_root = home.join(".dsh").join("sessions");
    let direct = sessions_root
        .join(encode_dsh_workspace_slug(cwd))
        .join(session_id)
        .join("session.lock");
    if direct.is_file() {
        return Some(direct);
    }
    if let Ok(entries) = std::fs::read_dir(&sessions_root) {
        for ent in entries.flatten() {
            let cand = ent.path().join(session_id).join("session.lock");
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    None
}

fn parse_lsof_pids(stdout: &str) -> Vec<u32> {
    let my_pid = std::process::id();
    let mut out = Vec::new();
    for line in stdout.lines() {
        if let Some(rest) = line.strip_prefix('p') {
            if let Ok(pid) = rest.trim().parse::<u32>() {
                if pid > 1 && pid != my_pid && !out.contains(&pid) {
                    out.push(pid);
                }
            }
        }
    }
    out
}

#[cfg(unix)]
async fn try_release_idle_desktop_session_lock(
    cwd: &Path,
    session_id: &str,
) -> Result<bool, String> {
    let Some(lock_path) = find_dsh_session_lock_path(cwd, session_id) else {
        return Ok(false);
    };
    let lsof_out = Command::new("lsof")
        .arg("-F")
        .arg("p")
        .arg("--")
        .arg(&lock_path)
        .output()
        .await
        .map_err(|e| format!("failed to run lsof on {}: {e}", lock_path.display()))?;
    let holder_pids = parse_lsof_pids(&String::from_utf8_lossy(&lsof_out.stdout));
    if holder_pids.is_empty() {
        return Ok(true);
    }

    let pids_csv = holder_pids
        .iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(",");
    let mut active_zstd_write = false;
    if let Ok(files_out) = Command::new("lsof")
        .args(["-a", "-p", &pids_csv, "-Fn"])
        .output()
        .await
    {
        let now_sys = std::time::SystemTime::now();
        for line in String::from_utf8_lossy(&files_out.stdout).lines() {
            let Some(p) = line.strip_prefix('n') else {
                continue;
            };
            if !p.ends_with("/session.lock") {
                continue;
            }
            let zstd_cand = Path::new(p).with_file_name("session.v4.jsonl.zstd");
            if let Ok(meta) = std::fs::metadata(&zstd_cand) {
                if let Ok(mtime) = meta.modified() {
                    if now_sys
                        .duration_since(mtime)
                        .is_ok_and(|d| d.as_secs() < DESKTOP_LOCK_IDLE_QUIET_SECS)
                    {
                        active_zstd_write = true;
                        break;
                    }
                }
            }
        }
    }

    let ps_out = Command::new("ps")
        .args(["-axo", "pid=,ppid=,command="])
        .output()
        .await
        .map_err(|e| format!("failed to inspect process table: {e}"))?;
    let ps_text = String::from_utf8_lossy(&ps_out.stdout);

    match classify_desktop_lock_holders(&holder_pids, &ps_text, active_zstd_write) {
        DesktopLockDecision::NoHolders => Ok(true),
        DesktopLockDecision::NonDesktopHolder { pid } => Err(format!(
            "session `{session_id}` is currently owned by another active CLI/ACP process (pid {pid})"
        )),
        DesktopLockDecision::BusyDesktop { pid, reason } => Err(format!(
            "session `{session_id}` is locked by DeepSeek Harness Desktop (pid {pid}: {reason}); close or finish the task in Desktop first"
        )),
        DesktopLockDecision::Release { kill_pids } => {
            eprintln!(
                "[deepseek-harness] releasing idle DeepSeek Harness.app session.lock for {session_id} (pids={kill_pids:?})..."
            );
            for &kpid in &kill_pids {
                let _ = std::process::Command::new("kill")
                    .args(["-TERM", &kpid.to_string()])
                    .status();
            }
            for step in 0..25u8 {
                tokio::time::sleep(Duration::from_millis(200)).await;
                let probe = Command::new("lsof")
                    .arg("-F")
                    .arg("p")
                    .arg("--")
                    .arg(&lock_path)
                    .output()
                    .await;
                let remaining = match probe {
                    Ok(o) => parse_lsof_pids(&String::from_utf8_lossy(&o.stdout)),
                    Err(_) => Vec::new(),
                };
                if remaining.is_empty() {
                    return Ok(true);
                }
                if step == 8 {
                    for &hpid in &holder_pids {
                        let _ = std::process::Command::new("kill")
                            .args(["-TERM", &hpid.to_string()])
                            .status();
                    }
                }
            }
            Err(format!(
                "timed out waiting for idle DeepSeek Harness.app to release {}",
                lock_path.display()
            ))
        }
    }
}

#[cfg(not(unix))]
async fn try_release_idle_desktop_session_lock(
    _cwd: &Path,
    _session_id: &str,
) -> Result<bool, String> {
    Ok(false)
}

#[derive(Debug, Clone)]
struct AcpModelChoice {
    value: String,
    name: String,
    provider: Option<String>,
    model_id: String,
}

fn parse_choice_provider_and_model(
    raw_val: &str,
    fallback_group: Option<&str>,
) -> (Option<String>, String) {
    if let Ok(Value::Array(arr)) = serde_json::from_str::<Value>(raw_val) {
        if let (Some(prov), Some(mid)) = (
            arr.first().and_then(Value::as_str),
            arr.get(1).and_then(Value::as_str),
        ) {
            return (
                (!prov.trim().is_empty()).then(|| prov.trim().to_string()),
                mid.to_string(),
            );
        }
    }
    if !raw_val.starts_with('[') {
        if let Some((lhs, rhs)) = raw_val.split_once('/') {
            if !lhs.is_empty() && !rhs.is_empty() {
                if let Some(fg) = fallback_group.filter(|g| !g.trim().is_empty()) {
                    return (Some(fg.trim().to_string()), raw_val.to_string());
                }
                return (Some(lhs.to_string()), rhs.to_string());
            }
        }
    }
    (
        fallback_group
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        raw_val.to_string(),
    )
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
        let grp_name = grp
            .get("group")
            .and_then(Value::as_str)
            .or_else(|| grp.get("id").and_then(Value::as_str))
            .or_else(|| {
                grp.get("options")
                    .and_then(Value::as_array)
                    .and_then(|_| grp.get("name").and_then(Value::as_str))
            });
        if let Some(items) = grp.get("options").and_then(Value::as_array) {
            for item in items {
                if let Some(val) = item.get("value").and_then(Value::as_str) {
                    let (provider, model_id) = parse_choice_provider_and_model(val, grp_name);
                    let name = item
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or(&model_id)
                        .to_string();
                    out.push(AcpModelChoice {
                        value: val.to_string(),
                        name,
                        provider,
                        model_id,
                    });
                }
            }
        } else if let Some(val) = grp.get("value").and_then(Value::as_str) {
            let (provider, model_id) = parse_choice_provider_and_model(val, grp_name);
            let name = grp
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or(&model_id)
                .to_string();
            out.push(AcpModelChoice {
                value: val.to_string(),
                name,
                provider,
                model_id,
            });
        }
    }
    out
}

/// Resolve user/UI model string (`"deepseek-v4-pro"`, `"sbtunnel/deepseek-v4-pro"`,
/// `"DeepSeek-V4-Pro"`, or opaque ACP value) to `(opaque_value, display_name)`.
pub fn resolve_model_option(config_options: &[Value], requested: &str) -> Option<(String, String)> {
    let q = requested.trim();
    if q.is_empty() {
        return None;
    }
    let ql = q.to_ascii_lowercase();
    let choices = extract_model_choices(config_options);
    if choices.is_empty() {
        return None;
    }

    let cur_provider = config_options
        .iter()
        .find(|c| c.get("id").and_then(Value::as_str) == Some("model"))
        .and_then(|c| c.get("currentValue").and_then(Value::as_str))
        .and_then(|cv| parse_choice_provider_and_model(cv, None).0);

    // 1. Exact opaque value match
    for ch in &choices {
        if ch.value == q {
            return Some((ch.value.clone(), ch.name.clone()));
        }
    }

    // 2. Explicit `<provider>/<model>` resolution when query contains `/`
    if let Some((req_prov, req_mod)) = q.split_once('/') {
        let rp = req_prov.trim();
        let rm = req_mod.trim();
        if !rp.is_empty() && !rm.is_empty() {
            let rml = rm.to_ascii_lowercase();
            for ch in &choices {
                if ch
                    .provider
                    .as_deref()
                    .is_some_and(|p| p.eq_ignore_ascii_case(rp))
                    && (ch.model_id.eq_ignore_ascii_case(rm) || ch.name.eq_ignore_ascii_case(rm))
                {
                    return Some((ch.value.clone(), ch.name.clone()));
                }
            }
            for ch in &choices {
                if ch
                    .provider
                    .as_deref()
                    .is_some_and(|p| p.eq_ignore_ascii_case(rp))
                    && (ch.model_id.to_ascii_lowercase().contains(&rml)
                        || ch.name.to_ascii_lowercase().contains(&rml))
                {
                    return Some((ch.value.clone(), ch.name.clone()));
                }
            }
        }
    }

    // 3. Exact bare `<model>` or display name match (preferring active provider on collision)
    let exact_hits: Vec<&AcpModelChoice> = choices
        .iter()
        .filter(|ch| ch.model_id.eq_ignore_ascii_case(q) || ch.name.eq_ignore_ascii_case(q))
        .collect();
    if !exact_hits.is_empty() {
        if let Some(cp) = cur_provider.as_deref() {
            if let Some(hit) = exact_hits.iter().find(|ch| {
                ch.provider
                    .as_deref()
                    .is_some_and(|p| p.eq_ignore_ascii_case(cp))
            }) {
                return Some((hit.value.clone(), hit.name.clone()));
            }
        }
        let first = exact_hits[0];
        return Some((first.value.clone(), first.name.clone()));
    }

    // 4. Fuzzy substring match across `<provider>/<model>`, model_id, name, and value
    for ch in &choices {
        let qualified = ch
            .provider
            .as_deref()
            .map(|p| format!("{p}/{}", ch.model_id).to_ascii_lowercase());
        if qualified.as_deref().is_some_and(|qm| qm.contains(&ql))
            || ch.model_id.to_ascii_lowercase().contains(&ql)
            || ch.name.to_ascii_lowercase().contains(&ql)
            || ch.value.to_ascii_lowercase().contains(&ql)
        {
            return Some((ch.value.clone(), ch.name.clone()));
        }
    }
    None
}

fn current_model_value(config_options: &[Value]) -> Option<String> {
    config_options
        .iter()
        .find(|c| c.get("id").and_then(Value::as_str) == Some("model"))
        .and_then(|c| c.get("currentValue"))
        .and_then(Value::as_str)
        .map(str::to_string)
}

fn current_model_name(config_options: &[Value]) -> Option<String> {
    let cur_val = current_model_value(config_options)?;
    let choices = extract_model_choices(config_options);
    if let Some(choice) = choices.iter().find(|c| c.value == cur_val) {
        let has_collision = choice.provider.is_some()
            && choices.iter().any(|other| {
                other.value != choice.value && other.model_id.eq_ignore_ascii_case(&choice.model_id)
            });
        if has_collision {
            if let Some(ref prov) = choice.provider {
                return Some(format!("{prov}/{}", choice.name));
            }
        }
        return Some(choice.name.clone());
    }
    let (_, mid) = parse_choice_provider_and_model(&cur_val, None);
    Some(mid)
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

fn is_slash_command_line(line: &str) -> bool {
    let t = line.trim();
    if t == ":q" {
        return true;
    }
    for cmd in [
        "/model", "/effort", "/help", "/status", "/new", "/clear", "/exit", "/quit",
    ] {
        if t == cmd
            || t.strip_prefix(cmd)
                .is_some_and(|rest| rest.starts_with(char::is_whitespace))
        {
            return true;
        }
    }
    false
}

fn stamp_tmux_dsh_session_option(session_id: &str) {
    if session_id.trim().is_empty() {
        return;
    }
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
                    session_id,
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }
}

// ---------------------------------------------------------------------------
// Image Attachment Scanner & Base64 Encoder (DSH-10) + Usage Snapshot (#500)
// ---------------------------------------------------------------------------

fn encode_base64(input: &[u8]) -> String {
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

fn detect_image_mime_magic(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() >= 8 && &bytes[..8] == b"\x89PNG\r\n\x1a\n" {
        return Some("image/png");
    }
    if bytes.len() >= 3 && bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF {
        return Some("image/jpeg");
    }
    if bytes.len() >= 6 && (&bytes[..6] == b"GIF87a" || &bytes[..6] == b"GIF89a") {
        return Some("image/gif");
    }
    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    None
}

fn has_supported_image_ext(path_str: &str) -> bool {
    Path::new(path_str)
        .extension()
        .and_then(|s| s.to_str())
        .is_some_and(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "png" | "jpg" | "jpeg" | "webp" | "gif"
            )
        })
}

fn resolve_candidate_path(raw: &str, cwd: &Path) -> Option<PathBuf> {
    let trimmed = raw.trim().trim_matches('"').trim_matches('\'').trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed == "~" {
        return std::env::var_os("HOME").map(PathBuf::from);
    }
    if let Some(rest) = trimmed.strip_prefix("~/") {
        return std::env::var_os("HOME").map(|h| PathBuf::from(h).join(rest));
    }
    let p = Path::new(trimmed);
    if p.is_absolute() {
        Some(p.to_path_buf())
    } else {
        Some(cwd.join(p))
    }
}

fn is_unquoted_path_delimiter(c: char) -> bool {
    c.is_whitespace()
        || matches!(
            c,
            '[' | ']'
                | '('
                | ')'
                | '<'
                | '>'
                | '\''
                | '"'
                | ','
                | ';'
                | '，'
                | '；'
                | '：'
                | '。'
                | '！'
                | '？'
                | '、'
                | '）'
                | '】'
        )
}

fn extract_local_image_candidates(text: &str) -> Vec<String> {
    let mut out = Vec::new();

    // 1. `[图片: /path/to/img.png]` and `[Image: /path/to/img.png]` (supports spaces in path).
    let mut rest = text;
    while let Some(open) = rest.find('[') {
        let after_open = &rest[open + 1..];
        if let Some(close) = after_open.find(']') {
            let inside = after_open[..close].trim();
            let path_part = inside
                .strip_prefix("图片")
                .or_else(|| {
                    (inside.len() >= 5 && inside[..5].eq_ignore_ascii_case("image"))
                        .then(|| &inside[5..])
                })
                .map(str::trim_start)
                .and_then(|s| s.strip_prefix(':'))
                .map(str::trim);
            if let Some(p) = path_part.filter(|s| !s.is_empty()) {
                out.push(p.to_string());
            }
            rest = &after_open[close + 1..];
        } else {
            break;
        }
    }

    // 2. Single- or double-quoted paths (`'/path/with space/img.png'`, `"/path/img.jpg"`).
    for quote in ['\'', '"'] {
        let mut scan = text;
        while let Some(q1) = scan.find(quote) {
            let after_q1 = &scan[q1 + 1..];
            let Some(q2) = after_q1.find(quote) else {
                break;
            };
            let inner = after_q1[..q2].trim();
            if (inner.starts_with('/')
                || inner.starts_with("~/")
                || inner.starts_with("./")
                || inner.starts_with("../"))
                && has_supported_image_ext(inner)
            {
                out.push(inner.to_string());
            }
            scan = &after_q1[q2 + 1..];
        }
    }

    // 3. Unquoted path tokens starting at `/`, `~/`, `./`, or `../` (including after `附图片：`).
    let indices: Vec<(usize, char)> = text.char_indices().collect();
    let mut i = 0usize;
    while i < indices.len() {
        let (byte_pos, ch) = indices[i];
        let tail = &text[byte_pos..];
        let starts_path = tail.starts_with("~/")
            || tail.starts_with("./")
            || tail.starts_with("../")
            || (ch == '/' && (i == 0 || !indices[i - 1].1.is_ascii_alphanumeric()));
        if starts_path {
            let mut end_byte = text.len();
            let mut j = i;
            while j < indices.len() {
                if is_unquoted_path_delimiter(indices[j].1) {
                    end_byte = indices[j].0;
                    break;
                }
                j += 1;
            }
            let tok = text[byte_pos..end_byte].trim_end_matches(['.', ':']);
            if has_supported_image_ext(tok) {
                out.push(tok.to_string());
            }
            i = j.max(i + 1);
        } else {
            i += 1;
        }
    }

    out
}

const DSH_ACP_VISION_PATCH_YAML: &str = "\
# Auto-generated by Starfane: fixes @deepseek-ai/dsh-acp-app stale `deepseek-v4-flash`
# default so `initialize` truthfully advertises native multimodal `promptCapabilities.image: true`.
- id: acp
  config:
    provider: deepseek-official
    model: deepseek-flash
";

fn has_explicit_acp_id_patch(yaml_text: &str) -> bool {
    yaml_text.lines().any(|ln| {
        let trimmed = ln.split('#').next().unwrap_or("").trim();
        matches!(trimmed, "- id: acp" | "- id: 'acp'" | "- id: \"acp\"")
    })
}

fn ensure_dsh_acp_vision_patch() -> Option<PathBuf> {
    let home = PathBuf::from(std::env::var_os("HOME")?);
    let user_patch = home
        .join(".dsh")
        .join("profiles")
        .join("acp")
        .join("cordis.patch.yml");
    if let Ok(raw) = std::fs::read_to_string(&user_patch) {
        if has_explicit_acp_id_patch(&raw) {
            return None;
        }
    }
    let cache_dir = home.join(".cache").join("starfane");
    std::fs::create_dir_all(&cache_dir).ok()?;
    let patch_path = cache_dir.join("dsh-acp-vision-patch.yml");
    if std::fs::read_to_string(&patch_path).ok().as_deref() != Some(DSH_ACP_VISION_PATCH_YAML) {
        let tmp = cache_dir.join(format!(
            "dsh-acp-vision-patch.yml.tmp.{}",
            std::process::id()
        ));
        std::fs::write(&tmp, DSH_ACP_VISION_PATCH_YAML).ok()?;
        let _ = std::fs::rename(&tmp, &patch_path);
    }
    patch_path.is_file().then_some(patch_path)
}

fn is_acp_image_unsupported_error(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    lower.contains("inline image prompts were not advertised")
        || lower.contains("does not declare image input")
        || lower.contains("could not be resolved for image input")
        || lower.contains("could not be verified for image input")
        || lower.contains("no attachment store is mounted")
}

fn format_image_path_fallback_prompt(text: &str, image_paths: &[String]) -> String {
    if image_paths.is_empty() {
        return text.to_string();
    }
    format!(
        "{text}\n\n[System note: Current model route does not accept inline vision image blocks; local image file(s) are saved on disk and can be inspected via tools: {}]",
        image_paths.join(", ")
    )
}

#[cfg(test)]
fn build_prompt_content_blocks(text: &str, cwd: &Path) -> Vec<Value> {
    build_prompt_content_blocks_with_opts(text, cwd, true)
}

fn build_prompt_content_blocks_with_opts(
    text: &str,
    cwd: &Path,
    allow_inline_images: bool,
) -> Vec<Value> {
    let candidates = extract_local_image_candidates(text);
    let mut seen_canon: HashSet<PathBuf> = HashSet::new();
    let mut blocks: Vec<Value> = Vec::new();
    let mut image_paths: Vec<String> = Vec::new();

    for cand in candidates {
        if image_paths.len() >= MAX_IMAGES_PER_PROMPT {
            break;
        }
        if !has_supported_image_ext(&cand) {
            continue;
        }
        let Some(resolved) = resolve_candidate_path(&cand, cwd) else {
            continue;
        };
        let Ok(canon) = std::fs::canonicalize(&resolved) else {
            continue;
        };
        if seen_canon.contains(&canon) {
            continue;
        }
        let Ok(meta) = std::fs::metadata(&canon) else {
            continue;
        };
        if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_IMAGE_BYTES {
            continue;
        }
        let Ok(bytes) = std::fs::read(&canon) else {
            continue;
        };
        let Some(mime) = detect_image_mime_magic(&bytes) else {
            continue;
        };
        image_paths.push(canon.to_string_lossy().into_owned());
        seen_canon.insert(canon);
        if allow_inline_images {
            blocks.push(json!({
                "type": "image",
                "data": encode_base64(&bytes),
                "mimeType": mime,
            }));
        }
    }

    if !allow_inline_images && !image_paths.is_empty() {
        return vec![json!({
            "type": "text",
            "text": format_image_path_fallback_prompt(text, &image_paths),
        })];
    }

    blocks.push(json!({
        "type": "text",
        "text": text,
    }));
    blocks
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct UsageSnapshot {
    used: Option<u64>,
    size: Option<u64>,
    cost: Option<String>,
}

impl UsageSnapshot {
    fn record_acp_update(&mut self, upd: &Value) {
        if let Some(u) = upd.get("used").and_then(Value::as_u64) {
            self.used = Some(u);
        }
        if let Some(sz) = upd.get("size").and_then(Value::as_u64) {
            self.size = Some(sz);
        }
        if let Some(cost_val) = upd.get("cost") {
            if let Some(n) = cost_val.as_f64() {
                self.cost = Some(format!("{n:.4}"));
            } else if let Some(obj) = cost_val.as_object() {
                if let Some(amount) = obj.get("amount") {
                    let amt = amount
                        .as_f64()
                        .map(|f| format!("{f:.4}"))
                        .or_else(|| amount.as_str().map(str::to_string));
                    if let Some(a) = amt {
                        let cur = obj
                            .get("currency")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty());
                        self.cost = Some(match cur {
                            Some(c) => format!("{a} {c}"),
                            None => a,
                        });
                    }
                }
            }
        }
    }

    fn has_data(&self) -> bool {
        self.used.is_some() || self.size.is_some() || self.cost.is_some()
    }
}

// ---------------------------------------------------------------------------
// Parseable Permission Dialog (DSH-3, 100% compatible with `gate.rs`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct ActiveToolMeta {
    title: String,
    summary: String,
}

#[derive(Debug, Clone)]
struct PermissionMenuOption {
    label: &'static str,
    option_id: String,
}

#[derive(Debug, Clone)]
struct PermissionSpec {
    title: String,
    summary: String,
    target: String,
    allow_once_opt: String,
    allow_always_opt: Option<String>,
    reject_once_opt: String,
    menu_options: Vec<PermissionMenuOption>,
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
                let collapsed = s.split_whitespace().collect::<Vec<_>>().join(" ");
                if !collapsed.is_empty() {
                    return truncate_chars(&collapsed, 120);
                }
            }
        }
        if obj.is_empty() {
            return String::new();
        }
    }
    if v.is_null() {
        return String::new();
    }
    if let Some(s) = v.as_str() {
        return truncate_chars(&s.split_whitespace().collect::<Vec<_>>().join(" "), 120);
    }
    truncate_chars(&v.to_string(), 120)
}

fn resolve_permission_spec(
    params: &Value,
    active_tools: &HashMap<String, ActiveToolMeta>,
) -> PermissionSpec {
    let options = params.get("options").and_then(Value::as_array);
    let allow_once_opt = options
        .and_then(|arr| {
            arr.iter()
                .find(|o| o.get("kind").and_then(Value::as_str) == Some("allow_once"))
                .or_else(|| {
                    arr.iter().find(|o| {
                        o.get("optionId")
                            .and_then(Value::as_str)
                            .is_some_and(|s| s.starts_with("allow"))
                    })
                })
                .and_then(|o| o.get("optionId").and_then(Value::as_str))
        })
        .unwrap_or("allow-once")
        .to_string();

    let allow_always_opt = options.and_then(|arr| {
        arr.iter()
            .find(|o| o.get("kind").and_then(Value::as_str) == Some("allow_always"))
            .and_then(|o| o.get("optionId").and_then(Value::as_str))
            .map(str::to_string)
    });

    let reject_once_opt = options
        .and_then(|arr| {
            arr.iter()
                .find(|o| o.get("kind").and_then(Value::as_str) == Some("reject_once"))
                .or_else(|| {
                    arr.iter()
                        .find(|o| o.get("kind").and_then(Value::as_str) == Some("reject_always"))
                })
                .and_then(|o| o.get("optionId").and_then(Value::as_str))
        })
        .unwrap_or("reject-once")
        .to_string();

    let tc = params.get("toolCall");
    let call_id = tc
        .and_then(|t| t.get("toolCallId"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let cached = (!call_id.is_empty())
        .then(|| active_tools.get(call_id))
        .flatten();

    let title = tc
        .and_then(|t| {
            t.get("title")
                .and_then(Value::as_str)
                .or_else(|| t.get("name").and_then(Value::as_str))
        })
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| cached.map(|c| c.title.clone()))
        .or_else(|| {
            tc.and_then(|t| t.get("kind").and_then(Value::as_str))
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        })
        .unwrap_or_else(|| {
            if call_id.is_empty() {
                "tool".to_string()
            } else {
                call_id.to_string()
            }
        });

    let raw_input = tc.and_then(|t| {
        t.get("rawInput")
            .or_else(|| t.get("input"))
            .or_else(|| t.get("arguments"))
    });
    let mut summary = summarize_tool_raw_input(raw_input);
    if summary.is_empty() {
        if let Some(loc_path) = tc
            .and_then(|t| t.pointer("/locations/0/path"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            summary = truncate_chars(loc_path, 120);
        } else if let Some(c) = cached {
            summary = c.summary.clone();
        }
    }

    let target = if summary.is_empty() {
        title.clone()
    } else {
        format!("{title}({summary})")
    };

    let mut menu_options = vec![PermissionMenuOption {
        label: "Yes, allow once",
        option_id: allow_once_opt.clone(),
    }];
    if let Some(ref aa) = allow_always_opt {
        menu_options.push(PermissionMenuOption {
            label: "Always allow",
            option_id: aa.clone(),
        });
    }
    menu_options.push(PermissionMenuOption {
        label: "No, deny",
        option_id: reject_once_opt.clone(),
    });

    PermissionSpec {
        title,
        summary,
        target,
        allow_once_opt,
        allow_always_opt,
        reject_once_opt,
        menu_options,
    }
}

fn format_permission_block(spec: &PermissionSpec, selected_idx: usize) -> String {
    let count = spec.menu_options.len();
    let active = selected_idx.min(count.saturating_sub(1));
    let mut lines = Vec::with_capacity(count + 5);
    lines.push("────────────────────────────────────────".to_string());
    lines.push("Permission".to_string());
    lines.push(format!("Requesting permission for: {}", spec.target));
    lines.push("Do you want to proceed?".to_string());
    for (idx, opt) in spec.menu_options.iter().enumerate() {
        let cursor = if idx == active { '❯' } else { ' ' };
        lines.push(format!("{cursor} {}. {}", idx + 1, opt.label));
    }
    lines.push(format!(
        "↑/↓ Navigate · Enter / 1-{count} to confirm · Esc to cancel"
    ));
    lines.join("\n")
}

fn classify_permission_input(
    raw_input: &str,
    spec: &PermissionSpec,
    selected_idx: usize,
) -> Option<String> {
    let t = raw_input.trim().to_ascii_lowercase();
    if t.is_empty() {
        let idx = selected_idx.min(spec.menu_options.len().saturating_sub(1));
        return Some(spec.menu_options[idx].option_id.clone());
    }
    if matches!(t.as_str(), "1" | "y" | "yes" | "allow") {
        return Some(spec.allow_once_opt.clone());
    }
    if let Some(ref aa) = spec.allow_always_opt {
        if matches!(t.as_str(), "2" | "a" | "always") {
            return Some(aa.clone());
        }
        if matches!(
            t.as_str(),
            "3" | "n" | "no" | "deny" | "reject" | "esc" | "cancel"
        ) {
            return Some(spec.reject_once_opt.clone());
        }
    } else if matches!(
        t.as_str(),
        "2" | "3" | "n" | "no" | "deny" | "reject" | "esc" | "cancel"
    ) {
        return Some(spec.reject_once_opt.clone());
    }
    None
}

// ---------------------------------------------------------------------------
// Streaming Raw TTY Input Parser & Ephemeral Busy Spinner (DSH-1, DSH-2, DSH-6)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
enum RawInputEvent {
    PasteStart,
    PasteEnd,
    PasteChar(char),
    Char { ch: char, single_key: bool },
    Enter,
    AltEnter,
    Backspace,
    CtrlC,
    CtrlD,
    CtrlU,
    Escape,
    Up,
    Down,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RawParseMode {
    Normal,
    Esc,
    Csi,
    Ss3,
    Osc,
    Paste,
}

struct RawInputParser {
    mode: RawParseMode,
    seq_buf: String,
    paste_esc_buf: String,
    esc_pending_deadline: Option<Instant>,
}

impl RawInputParser {
    fn new() -> Self {
        Self {
            mode: RawParseMode::Normal,
            seq_buf: String::new(),
            paste_esc_buf: String::new(),
            esc_pending_deadline: None,
        }
    }

    fn feed_chunk(&mut self, chunk: &str) -> Vec<RawInputEvent> {
        let mut events = Vec::new();
        let chars: Vec<char> = chunk.chars().collect();
        let mut i = 0usize;
        while i < chars.len() {
            let ch = chars[i];
            match self.mode {
                RawParseMode::Paste => {
                    if !self.paste_esc_buf.is_empty() {
                        self.paste_esc_buf.push(ch);
                        if self.paste_esc_buf == PASTE_END {
                            self.paste_esc_buf.clear();
                            self.mode = RawParseMode::Normal;
                            events.push(RawInputEvent::PasteEnd);
                            i += 1;
                            continue;
                        }
                        if PASTE_END.starts_with(&self.paste_esc_buf) {
                            i += 1;
                            continue;
                        }
                        let leftover = std::mem::take(&mut self.paste_esc_buf);
                        for lc in leftover.chars().skip(1) {
                            Self::push_paste_char(lc, &mut events);
                        }
                        i += 1;
                        continue;
                    }
                    if ch == '\x1b' {
                        self.paste_esc_buf.push('\x1b');
                        i += 1;
                        continue;
                    }
                    if ch == '\x03' {
                        self.paste_esc_buf.clear();
                        self.mode = RawParseMode::Normal;
                        events.push(RawInputEvent::CtrlC);
                        i += 1;
                        continue;
                    }
                    if ch == '\r' && chars.get(i + 1) == Some(&'\n') {
                        i += 2;
                        events.push(RawInputEvent::PasteChar('\n'));
                        continue;
                    }
                    Self::push_paste_char(ch, &mut events);
                }
                RawParseMode::Esc => {
                    self.esc_pending_deadline = None;
                    match ch {
                        '[' => {
                            self.mode = RawParseMode::Csi;
                            self.seq_buf.clear();
                        }
                        'O' => {
                            self.mode = RawParseMode::Ss3;
                            self.seq_buf.clear();
                        }
                        ']' => {
                            self.mode = RawParseMode::Osc;
                            self.seq_buf.clear();
                        }
                        '\r' | '\n' => {
                            self.mode = RawParseMode::Normal;
                            if ch == '\r' && chars.get(i + 1) == Some(&'\n') {
                                i += 1;
                            }
                            events.push(RawInputEvent::AltEnter);
                        }
                        _ => {
                            self.mode = RawParseMode::Normal;
                        }
                    }
                }
                RawParseMode::Csi => {
                    self.seq_buf.push(ch);
                    if ('@'..='~').contains(&ch) {
                        let seq = std::mem::take(&mut self.seq_buf);
                        if seq == "200~" {
                            self.mode = RawParseMode::Paste;
                            self.paste_esc_buf.clear();
                            events.push(RawInputEvent::PasteStart);
                        } else if seq == "201~" {
                            self.mode = RawParseMode::Normal;
                            events.push(RawInputEvent::PasteEnd);
                        } else {
                            self.mode = RawParseMode::Normal;
                            match seq.as_str() {
                                "A" => events.push(RawInputEvent::Up),
                                "B" => events.push(RawInputEvent::Down),
                                "3~" => events.push(RawInputEvent::Backspace),
                                _ => {}
                            }
                        }
                    } else if self.seq_buf.len() > 32 {
                        self.seq_buf.clear();
                        self.mode = RawParseMode::Normal;
                    }
                }
                RawParseMode::Ss3 => {
                    self.mode = RawParseMode::Normal;
                    match ch {
                        'A' => events.push(RawInputEvent::Up),
                        'B' => events.push(RawInputEvent::Down),
                        _ => {}
                    }
                }
                RawParseMode::Osc => {
                    if ch == '\x07' || (self.seq_buf.ends_with('\x1b') && ch == '\\') {
                        self.seq_buf.clear();
                        self.mode = RawParseMode::Normal;
                    } else {
                        self.seq_buf.push(ch);
                        if self.seq_buf.len() > 256 {
                            self.seq_buf.clear();
                            self.mode = RawParseMode::Normal;
                        }
                    }
                }
                RawParseMode::Normal => match ch {
                    '\x1b' => {
                        self.mode = RawParseMode::Esc;
                        if i + 1 == chars.len() {
                            self.esc_pending_deadline =
                                Some(Instant::now() + Duration::from_millis(ESC_DISAMBIGUATE_MS));
                        }
                    }
                    '\x03' => events.push(RawInputEvent::CtrlC),
                    '\x04' => events.push(RawInputEvent::CtrlD),
                    '\x15' => events.push(RawInputEvent::CtrlU),
                    '\x7f' | '\x08' => events.push(RawInputEvent::Backspace),
                    '\r' | '\n' => {
                        if ch == '\r' && chars.get(i + 1) == Some(&'\n') {
                            i += 1;
                        }
                        if i + 1 < chars.len() && chars.len() > 2 {
                            // Non-bracketed multi-line paste chunk (e.g. Zellij write-chars).
                            events.push(RawInputEvent::PasteChar('\n'));
                        } else {
                            events.push(RawInputEvent::Enter);
                        }
                    }
                    c if (c as u32) >= 0x20 || c == '\t' => {
                        events.push(RawInputEvent::Char {
                            ch: c,
                            single_key: chars.len() == 1,
                        });
                    }
                    _ => {}
                },
            }
            i += 1;
        }
        events
    }

    fn flush_expired_escape(&mut self) -> Option<RawInputEvent> {
        if self.mode == RawParseMode::Esc {
            self.mode = RawParseMode::Normal;
            self.esc_pending_deadline = None;
            return Some(RawInputEvent::Escape);
        }
        self.esc_pending_deadline = None;
        None
    }

    fn push_paste_char(ch: char, events: &mut Vec<RawInputEvent>) {
        if ch == '\r' || ch == '\n' {
            events.push(RawInputEvent::PasteChar('\n'));
        } else if (ch as u32) >= 0x20 || ch == '\t' {
            events.push(RawInputEvent::PasteChar(ch));
        }
    }
}

fn is_wide_terminal_char(c: char) -> bool {
    let cp = c as u32;
    (0x1100..=0x115F).contains(&cp)
        || ((0x2E80..=0xA4CF).contains(&cp) && cp != 0x303F)
        || (0xAC00..=0xD7A3).contains(&cp)
        || (0xF900..=0xFAFF).contains(&cp)
        || (0xFE10..=0xFE6F).contains(&cp)
        || (0xFF00..=0xFF60).contains(&cp)
        || (0xFFE0..=0xFFE6).contains(&cp)
        || (0x1F300..=0x1FAFF).contains(&cp)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IdleCtrlCAction {
    WarnAndKeepAlive,
    ExitSession,
}

fn evaluate_idle_ctrl_c(
    draft: &mut String,
    last_ctrl_c_ms: &mut u64,
    now_epoch_ms: u64,
) -> IdleCtrlCAction {
    if draft.is_empty()
        && *last_ctrl_c_ms > 0
        && now_epoch_ms.saturating_sub(*last_ctrl_c_ms) <= IDLE_CTRL_C_EXIT_WINDOW_MS
    {
        return IdleCtrlCAction::ExitSession;
    }
    draft.clear();
    *last_ctrl_c_ms = now_epoch_ms;
    IdleCtrlCAction::WarnAndKeepAlive
}

struct EphemeralSpinner {
    is_tty: bool,
    active: bool,
    visible: bool,
    frame_idx: usize,
}

impl EphemeralSpinner {
    fn new(is_tty: bool) -> Self {
        Self {
            is_tty,
            active: false,
            visible: false,
            frame_idx: 0,
        }
    }

    fn show(&mut self) {
        if self.active {
            return;
        }
        self.active = true;
        self.frame_idx = 0;
        self.render_frame();
    }

    fn tick(&mut self) {
        if self.active && self.is_tty {
            self.render_frame();
        }
    }

    fn render_frame(&mut self) {
        if !self.active {
            return;
        }
        let glyph = SPINNER_FRAMES[self.frame_idx % SPINNER_FRAMES.len()];
        self.frame_idx = (self.frame_idx + 1) % SPINNER_FRAMES.len();
        print!("\r\x1b[K{glyph} Thinking… (Esc / Ctrl+C to cancel)");
        let _ = io::stdout().flush();
        self.visible = true;
    }

    fn clear(&mut self) {
        self.active = false;
        if self.visible {
            print!("\r\x1b[K");
            let _ = io::stdout().flush();
            self.visible = false;
        }
    }
}

enum StdinPacket {
    RawChunk(String),
    PipeLine(String),
    Eof,
}

fn spawn_stdin_packet_reader(raw_tty_mode: bool) -> mpsc::UnboundedReceiver<StdinPacket> {
    let (tx, rx) = mpsc::unbounded_channel();
    std::thread::spawn(move || {
        if raw_tty_mode {
            let mut stdin = io::stdin();
            let mut buf = [0u8; 4096];
            let mut carry: Vec<u8> = Vec::new();
            loop {
                match stdin.read(&mut buf) {
                    Ok(0) => {
                        if !carry.is_empty() {
                            let s = String::from_utf8_lossy(&carry).into_owned();
                            let _ = tx.send(StdinPacket::RawChunk(s));
                        }
                        let _ = tx.send(StdinPacket::Eof);
                        break;
                    }
                    Ok(n) => {
                        carry.extend_from_slice(&buf[..n]);
                        match std::str::from_utf8(&carry) {
                            Ok(valid) => {
                                let s = valid.to_string();
                                carry.clear();
                                if tx.send(StdinPacket::RawChunk(s)).is_err() {
                                    break;
                                }
                            }
                            Err(err) => {
                                let valid_up_to = err.valid_up_to();
                                if valid_up_to > 0 {
                                    let s =
                                        String::from_utf8_lossy(&carry[..valid_up_to]).into_owned();
                                    carry.drain(..valid_up_to);
                                    if tx.send(StdinPacket::RawChunk(s)).is_err() {
                                        break;
                                    }
                                }
                                if err.error_len().is_some() {
                                    // Invalid UTF-8 byte sequence (not merely incomplete tail): flush lossy.
                                    let s = String::from_utf8_lossy(&carry).into_owned();
                                    carry.clear();
                                    if tx.send(StdinPacket::RawChunk(s)).is_err() {
                                        break;
                                    }
                                }
                            }
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => {
                        let _ = tx.send(StdinPacket::Eof);
                        break;
                    }
                }
            }
        } else {
            use std::io::BufRead;
            let stdin = io::stdin();
            for line in stdin.lock().lines() {
                match line {
                    Ok(s) => {
                        if tx.send(StdinPacket::PipeLine(s)).is_err() {
                            return;
                        }
                    }
                    Err(_) => break,
                }
            }
            let _ = tx.send(StdinPacket::Eof);
        }
    });
    rx
}

struct ActivePermissionPrompt {
    request_id: Value,
    spec: PermissionSpec,
    selected_idx: usize,
    buf: String,
    rendered_lines: usize,
}

#[derive(Debug, PartialEq, Eq)]
enum ConsoleSignal {
    None,
    CancelTurn(&'static str),
    PermissionResolved {
        request_id: Value,
        option_id: String,
    },
    PermissionCancelledAndInterrupt {
        request_id: Value,
        option_id: String,
    },
    ExitSession,
}

struct InteractiveConsole {
    is_stdout_tty: bool,
    raw_parser: RawInputParser,
    pipe_buf: Vec<String>,
    pipe_in_bracket: bool,
    pipe_deadline: Option<Instant>,
    draft: String,
    echo_buf: String,
    submitted_queue: VecDeque<String>,
    last_idle_ctrl_c_ms: u64,
    stdin_eof: bool,
    spinner: EphemeralSpinner,
    perm_prompt: Option<ActivePermissionPrompt>,
}

impl InteractiveConsole {
    fn new(is_stdout_tty: bool) -> Self {
        Self {
            is_stdout_tty,
            raw_parser: RawInputParser::new(),
            pipe_buf: Vec::new(),
            pipe_in_bracket: false,
            pipe_deadline: None,
            draft: String::new(),
            echo_buf: String::new(),
            submitted_queue: VecDeque::new(),
            last_idle_ctrl_c_ms: 0,
            stdin_eof: false,
            spinner: EphemeralSpinner::new(is_stdout_tty),
            perm_prompt: None,
        }
    }

    fn redraw_permission_menu(&mut self) {
        let Some(ref mut ps) = self.perm_prompt else {
            return;
        };
        let block = format_permission_block(&ps.spec, ps.selected_idx);
        let line_count = block.lines().count();
        if self.is_stdout_tty && ps.rendered_lines > 0 {
            print!(
                "\r\x1b[{}A\x1b[J{block}",
                ps.rendered_lines.saturating_sub(1)
            );
        } else {
            print!("\n{block}");
        }
        let _ = io::stdout().flush();
        ps.rendered_lines = line_count;
    }

    fn open_permission_prompt(&mut self, request_id: Value, spec: PermissionSpec) {
        self.spinner.clear();
        let block = format_permission_block(&spec, 0);
        let rendered_lines = block.lines().count();
        print!("\n{block}");
        let _ = io::stdout().flush();
        self.perm_prompt = Some(ActivePermissionPrompt {
            request_id,
            spec,
            selected_idx: 0,
            buf: String::new(),
            rendered_lines,
        });
    }

    fn flush_pipe_burst(&mut self) {
        self.pipe_deadline = None;
        if self.pipe_buf.is_empty() {
            return;
        }
        let joined = self.pipe_buf.join("\n");
        self.pipe_buf.clear();
        self.submitted_queue.push_back(joined);
    }

    fn handle_os_ctrl_c(&mut self, in_turn: bool) -> ConsoleSignal {
        if let Some(ps) = self.perm_prompt.take() {
            println!();
            return ConsoleSignal::PermissionCancelledAndInterrupt {
                request_id: ps.request_id,
                option_id: ps.spec.reject_once_opt,
            };
        }
        if in_turn {
            return ConsoleSignal::CancelTurn("^C");
        }
        match evaluate_idle_ctrl_c(&mut self.draft, &mut self.last_idle_ctrl_c_ms, now_ms()) {
            IdleCtrlCAction::ExitSession => {
                println!();
                ConsoleSignal::ExitSession
            }
            IdleCtrlCAction::WarnAndKeepAlive => {
                print!("\n(press Ctrl+C again within 2s or /exit to quit)\n❯ ");
                let _ = io::stdout().flush();
                ConsoleSignal::None
            }
        }
    }

    fn flush_echo_buf(&mut self) {
        if !self.echo_buf.is_empty() {
            print!("{}", self.echo_buf);
            self.echo_buf.clear();
            let _ = io::stdout().flush();
        }
    }

    fn handle_packet(&mut self, pkt: StdinPacket, in_turn: bool) -> ConsoleSignal {
        match pkt {
            StdinPacket::RawChunk(chunk) => {
                let events = self.raw_parser.feed_chunk(&chunk);
                let mut sig = ConsoleSignal::None;
                for ev in events {
                    let next = self.apply_raw_event(ev, in_turn);
                    if next != ConsoleSignal::None {
                        sig = next;
                    }
                }
                self.flush_echo_buf();
                sig
            }
            StdinPacket::PipeLine(raw_line) => self.apply_pipe_line(raw_line),
            StdinPacket::Eof => {
                self.flush_pipe_burst();
                self.stdin_eof = true;
                if !self.draft.trim().is_empty() {
                    let leftover = std::mem::take(&mut self.draft);
                    self.submitted_queue.push_back(leftover);
                }
                if let Some(ps) = self.perm_prompt.take() {
                    println!();
                    return ConsoleSignal::PermissionResolved {
                        request_id: ps.request_id,
                        option_id: ps.spec.reject_once_opt,
                    };
                }
                ConsoleSignal::None
            }
        }
    }

    fn handle_escape_timeout(&mut self, in_turn: bool) -> ConsoleSignal {
        if let Some(ev) = self.raw_parser.flush_expired_escape() {
            return self.apply_raw_event(ev, in_turn);
        }
        ConsoleSignal::None
    }

    fn apply_pipe_line(&mut self, raw_line: String) -> ConsoleSignal {
        let mut line = raw_line;
        if line.contains(PASTE_START) {
            self.pipe_in_bracket = true;
            line = line.replace(PASTE_START, "");
        }
        let mut ended_bracket = false;
        if line.contains(PASTE_END) {
            self.pipe_in_bracket = false;
            ended_bracket = true;
            line = line.replace(PASTE_END, "");
        }

        if let Some(ref mut ps) = self.perm_prompt {
            if let Some(chosen) = classify_permission_input(&line, &ps.spec, ps.selected_idx) {
                let taken = self.perm_prompt.take().expect("checked Some above");
                println!();
                return ConsoleSignal::PermissionResolved {
                    request_id: taken.request_id,
                    option_id: chosen,
                };
            }
            ps.rendered_lines = 0;
            println!(
                "\n[permission] Unrecognized input — enter 1-3 (or y/n + Enter, Esc to cancel):"
            );
            self.redraw_permission_menu();
            return ConsoleSignal::None;
        }

        if !self.pipe_in_bracket && !ended_bracket && is_slash_command_line(&line) {
            self.flush_pipe_burst();
            self.submitted_queue.push_back(line);
            return ConsoleSignal::None;
        }

        self.pipe_buf.push(line);
        if self.pipe_in_bracket {
            self.pipe_deadline = None;
        } else {
            self.pipe_deadline =
                Some(Instant::now() + Duration::from_millis(NON_TTY_PASTE_COALESCE_MS));
        }
        ConsoleSignal::None
    }

    fn apply_raw_event(&mut self, ev: RawInputEvent, in_turn: bool) -> ConsoleSignal {
        if self.perm_prompt.is_some() {
            return self.apply_raw_event_to_permission(ev);
        }

        if in_turn {
            match ev {
                RawInputEvent::Escape => return ConsoleSignal::CancelTurn("Esc"),
                RawInputEvent::CtrlC => return ConsoleSignal::CancelTurn("^C"),
                RawInputEvent::Char { ch, .. } | RawInputEvent::PasteChar(ch) => {
                    self.draft.push(ch);
                }
                RawInputEvent::AltEnter => self.draft.push('\n'),
                RawInputEvent::Backspace => {
                    let _ = self.draft.pop();
                }
                RawInputEvent::Enter => {
                    let submitted = std::mem::take(&mut self.draft);
                    if !submitted.trim().is_empty() {
                        self.submitted_queue.push_back(submitted);
                    }
                }
                _ => {}
            }
            return ConsoleSignal::None;
        }

        // Idle prompt handling
        match ev {
            RawInputEvent::CtrlC => {
                self.flush_echo_buf();
                self.handle_os_ctrl_c(false)
            }
            RawInputEvent::Escape
            | RawInputEvent::PasteStart
            | RawInputEvent::PasteEnd
            | RawInputEvent::Up
            | RawInputEvent::Down => ConsoleSignal::None,
            RawInputEvent::CtrlD => {
                self.flush_echo_buf();
                if self.draft.is_empty() {
                    self.stdin_eof = true;
                    ConsoleSignal::ExitSession
                } else {
                    ConsoleSignal::None
                }
            }
            RawInputEvent::CtrlU => {
                self.echo_buf.clear();
                self.draft.clear();
                self.last_idle_ctrl_c_ms = 0;
                print!("\r\x1b[K❯ ");
                let _ = io::stdout().flush();
                ConsoleSignal::None
            }
            RawInputEvent::Backspace => {
                self.flush_echo_buf();
                if let Some(popped) = self.draft.pop() {
                    if popped != '\n' {
                        let seq = if is_wide_terminal_char(popped) {
                            "\x08\x08  \x08\x08"
                        } else {
                            "\x08 \x08"
                        };
                        print!("{seq}");
                        let _ = io::stdout().flush();
                    }
                }
                ConsoleSignal::None
            }
            RawInputEvent::AltEnter => {
                self.flush_echo_buf();
                self.last_idle_ctrl_c_ms = 0;
                self.draft.push('\n');
                println!();
                let _ = io::stdout().flush();
                ConsoleSignal::None
            }
            RawInputEvent::PasteChar(ch) | RawInputEvent::Char { ch, .. } => {
                self.last_idle_ctrl_c_ms = 0;
                self.draft.push(ch);
                self.echo_buf.push(ch);
                ConsoleSignal::None
            }
            RawInputEvent::Enter => {
                self.flush_echo_buf();
                self.last_idle_ctrl_c_ms = 0;
                println!();
                let _ = io::stdout().flush();
                let submitted = std::mem::take(&mut self.draft);
                self.submitted_queue.push_back(submitted);
                ConsoleSignal::None
            }
        }
    }

    fn apply_raw_event_to_permission(&mut self, ev: RawInputEvent) -> ConsoleSignal {
        let Some(ref mut ps) = self.perm_prompt else {
            return ConsoleSignal::None;
        };
        let num_opts = ps.spec.menu_options.len();
        match ev {
            RawInputEvent::Up => {
                if ps.buf.is_empty() && num_opts > 0 {
                    ps.selected_idx = (ps.selected_idx + num_opts - 1) % num_opts;
                    self.redraw_permission_menu();
                }
            }
            RawInputEvent::Down => {
                if ps.buf.is_empty() && num_opts > 0 {
                    ps.selected_idx = (ps.selected_idx + 1) % num_opts;
                    self.redraw_permission_menu();
                }
            }
            RawInputEvent::Escape => {
                let taken = self.perm_prompt.take().expect("checked Some above");
                println!();
                return ConsoleSignal::PermissionResolved {
                    request_id: taken.request_id,
                    option_id: taken.spec.reject_once_opt,
                };
            }
            RawInputEvent::CtrlC => {
                let taken = self.perm_prompt.take().expect("checked Some above");
                println!();
                return ConsoleSignal::PermissionCancelledAndInterrupt {
                    request_id: taken.request_id,
                    option_id: taken.spec.reject_once_opt,
                };
            }
            RawInputEvent::Backspace => {
                if let Some(popped) = ps.buf.pop() {
                    let seq = if is_wide_terminal_char(popped) {
                        "\x08\x08  \x08\x08"
                    } else {
                        "\x08 \x08"
                    };
                    print!("{seq}");
                    let _ = io::stdout().flush();
                }
            }
            RawInputEvent::Char { ch, single_key } => {
                let max_digit = char::from_digit(num_opts as u32, 10).unwrap_or('3');
                if ps.buf.is_empty() && single_key && ch >= '1' && ch <= max_digit {
                    let s = ch.to_string();
                    if let Some(chosen) = classify_permission_input(&s, &ps.spec, ps.selected_idx) {
                        let taken = self.perm_prompt.take().expect("checked Some above");
                        println!();
                        return ConsoleSignal::PermissionResolved {
                            request_id: taken.request_id,
                            option_id: chosen,
                        };
                    }
                }
                ps.buf.push(ch);
                print!("{ch}");
                let _ = io::stdout().flush();
            }
            RawInputEvent::PasteChar(ch) => {
                ps.buf.push(if ch == '\n' { ' ' } else { ch });
            }
            RawInputEvent::Enter => {
                let candidate = std::mem::take(&mut ps.buf);
                if let Some(chosen) =
                    classify_permission_input(&candidate, &ps.spec, ps.selected_idx)
                {
                    let taken = self.perm_prompt.take().expect("checked Some above");
                    println!();
                    return ConsoleSignal::PermissionResolved {
                        request_id: taken.request_id,
                        option_id: chosen,
                    };
                }
                ps.rendered_lines = 0;
                println!(
                    "\n[permission] Unrecognized input — enter 1-3 (or y/n + Enter, Esc to cancel):"
                );
                self.redraw_permission_menu();
            }
            _ => {}
        }
        ConsoleSignal::None
    }
}

// ---------------------------------------------------------------------------
// MCP Registration, Emit Worker & ACP Transport
// ---------------------------------------------------------------------------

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
    Stderr(String),
    Eof(Option<String>),
}

impl AcpTransport {
    async fn spawn(
        dsh_bin: &Path,
        cwd: &Path,
        permission_mode: &str,
        patch_path: Option<&Path>,
    ) -> Result<Self, String> {
        let mut cmd = Command::new(dsh_bin);
        cmd.arg("--profile").arg("acp");
        if let Some(patch) = patch_path {
            cmd.arg("--patch").arg(patch);
        }
        cmd.current_dir(cwd)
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
            let notif_tx_err = notif_tx;
            tokio::spawn(async move {
                let mut reader = BufReader::new(se).lines();
                while let Ok(Some(line)) = reader.next_line().await {
                    let t = line.trim();
                    if t.is_empty()
                        || (t.starts_with('[') && !t.to_ascii_lowercase().contains("error"))
                    {
                        continue;
                    }
                    let _ = notif_tx_err.send(AcpIncoming::Stderr(t.to_string()));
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
                        Some(AcpIncoming::Stderr(line)) => {
                            eprintln!("[dsh] {line}");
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

// ---------------------------------------------------------------------------
// Main Session Loop
// ---------------------------------------------------------------------------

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

async fn apply_model_and_effort_prefs(
    acp: &mut AcpTransport,
    session_id: &str,
    config_options: &mut Vec<Value>,
    model_pref: Option<&str>,
    effort_pref: Option<&str>,
) {
    if let Some(req_model) = model_pref.filter(|s| !s.trim().is_empty()) {
        if let Some((opaque_val, _)) = resolve_model_option(config_options, req_model) {
            if let Ok(updated) = acp
                .call(
                    "session/set_config_option",
                    json!({ "sessionId": session_id, "configId": "model", "value": opaque_val }),
                )
                .await
            {
                if let Some(arr) = updated.get("configOptions").and_then(Value::as_array) {
                    *config_options = arr.clone();
                }
            }
        }
    }
    if let Some(eff_val) = effort_pref.filter(|s| !s.trim().is_empty()) {
        if let Ok(updated) = acp
            .call(
                "session/set_config_option",
                json!({ "sessionId": session_id, "configId": "reasoning_effort", "value": eff_val }),
            )
            .await
        {
            if let Some(arr) = updated.get("configOptions").and_then(Value::as_array) {
                *config_options = arr.clone();
            }
        }
    }
}

fn print_session_banner(
    session_id: &str,
    config_options: &[Value],
    cwd_str: &str,
    permission_mode: &str,
) {
    let model_lbl = current_model_name(config_options).unwrap_or_else(|| "default".into());
    let effort_lbl = current_effort_name(config_options).unwrap_or_else(|| "default".into());
    println!(
        "\n[deepseek-harness] session={session_id} model={model_lbl} effort={effort_lbl} cwd={cwd_str}"
    );
    println!(
        "[deepseek-harness] permissions={permission_mode} | commands: /help, /status, /model [id], /effort [lvl], /new, /clear, /exit"
    );
}

fn print_model_choices(config_options: &[Value]) {
    let cur_val = current_model_value(config_options).unwrap_or_default();
    let cur_name = current_model_name(config_options).unwrap_or_else(|| "default".into());
    let choices = extract_model_choices(config_options);
    println!("[deepseek-harness] current model: {cur_name}");
    if !choices.is_empty() {
        println!("[deepseek-harness] available models ({}):", choices.len());
        for ch in &choices {
            let mark = if ch.value == cur_val { '*' } else { ' ' };
            let id_disp = match ch.provider.as_deref() {
                Some(p) => format!("{p}/{}", ch.model_id),
                None => ch.model_id.clone(),
            };
            let suffix = if ch.name != ch.model_id && ch.name != id_disp {
                format!(" ({})", ch.name)
            } else {
                String::new()
            };
            println!("  {mark} {id_disp}{suffix}");
        }
    }
    println!("[deepseek-harness] usage: /model <id> or /model <provider>/<id>");
}

fn print_effort_status(config_options: &[Value]) {
    let cur = current_effort_name(config_options).unwrap_or_else(|| "default".into());
    println!(
        "[deepseek-harness] current reasoning_effort: {cur} (choices: off | low | high | max)"
    );
    println!("[deepseek-harness] usage: /effort <off|low|high|max>");
}

fn print_session_status(
    session_id: &str,
    config_options: &[Value],
    permission_mode: &str,
    cwd_str: &str,
    usage: &UsageSnapshot,
) {
    let model_lbl = current_model_name(config_options).unwrap_or_else(|| "default".into());
    let effort_lbl = current_effort_name(config_options).unwrap_or_else(|| "default".into());
    println!("[deepseek-harness] session={session_id}");
    println!("  model={model_lbl}  effort={effort_lbl}  permissions={permission_mode}");
    println!("  cwd={cwd_str}");
    if usage.has_data() {
        let used_str = usage
            .used
            .map(|u| u.to_string())
            .unwrap_or_else(|| "?".into());
        let size_str = usage
            .size
            .map(|s| s.to_string())
            .unwrap_or_else(|| "?".into());
        let pct_str = match (usage.used, usage.size) {
            (Some(u), Some(sz)) if sz > 0 => format!(" ({:.1}%)", (u as f64 / sz as f64) * 100.0),
            _ => String::new(),
        };
        let cost_str = usage
            .cost
            .as_deref()
            .map(|c| format!("  cost={c}"))
            .unwrap_or_default();
        println!("  context={used_str}/{size_str} tokens{pct_str}{cost_str}");
    }
}

#[cfg(unix)]
async fn wait_unix_terminate_signal() {
    use tokio::signal::unix::{signal, SignalKind};
    let mut sigterm = signal(SignalKind::terminate()).ok();
    let mut sighup = signal(SignalKind::hangup()).ok();
    tokio::select! {
        _ = async {
            match sigterm.as_mut() {
                Some(s) => { let _ = s.recv().await; }
                None => std::future::pending::<()>().await,
            }
        } => {}
        _ = async {
            match sighup.as_mut() {
                Some(s) => { let _ = s.recv().await; }
                None => std::future::pending::<()>().await,
            }
        } => {}
    }
}

#[cfg(not(unix))]
async fn wait_unix_terminate_signal() {
    std::future::pending::<()>().await;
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

    let vision_patch = ensure_dsh_acp_vision_patch();
    let init_params = json!({
        "protocolVersion": 1,
        "clientCapabilities": {},
        "clientInfo": { "name": "starfane-dsh-session", "version": env!("CARGO_PKG_VERSION") }
    });
    let (mut acp, init_val) =
        if let Some(ref patch) = vision_patch {
            match AcpTransport::spawn(&dsh_bin, &cwd, permission_mode, Some(patch)).await {
                Ok(mut patched_acp) => {
                    match patched_acp.call("initialize", init_params.clone()).await {
                        Ok(v) => (patched_acp, v),
                        Err(_) => {
                            drop(patched_acp);
                            let mut plain =
                                match AcpTransport::spawn(&dsh_bin, &cwd, permission_mode, None)
                                    .await
                                {
                                    Ok(t) => t,
                                    Err(e) => {
                                        eprintln!("starfane dsh-session: {e}");
                                        return 1;
                                    }
                                };
                            match plain.call("initialize", init_params).await {
                                Ok(v) => (plain, v),
                                Err(e) => {
                                    eprintln!("starfane dsh-session: initialize failed: {e}");
                                    return 1;
                                }
                            }
                        }
                    }
                }
                Err(e) => {
                    eprintln!("starfane dsh-session: {e}");
                    return 1;
                }
            }
        } else {
            let mut plain = match AcpTransport::spawn(&dsh_bin, &cwd, permission_mode, None).await {
                Ok(t) => t,
                Err(e) => {
                    eprintln!("starfane dsh-session: {e}");
                    return 1;
                }
            };
            match plain.call("initialize", init_params).await {
                Ok(v) => (plain, v),
                Err(e) => {
                    eprintln!("starfane dsh-session: initialize failed: {e}");
                    return 1;
                }
            }
        };
    let acp_image_prompt_enabled = init_val
        .pointer("/agentCapabilities/promptCapabilities/image")
        .and_then(Value::as_bool)
        == Some(true);

    let mcp_servers = build_mcp_server_entries();
    let cwd_str = cwd.to_string_lossy().into_owned();
    let sess_res = if let Some(ref rid) = args.resume {
        let first = acp
            .call(
                "session/resume",
                json!({
                    "sessionId": rid,
                    "cwd": cwd_str,
                    "mcpServers": mcp_servers,
                }),
            )
            .await;
        match first {
            Err(ref err)
                if err.contains("already owned by an active write handle")
                    || err.contains("session.lock") =>
            {
                match try_release_idle_desktop_session_lock(&cwd, rid).await {
                    Ok(true) => {
                        acp.call(
                            "session/resume",
                            json!({
                                "sessionId": rid,
                                "cwd": cwd_str,
                                "mcpServers": mcp_servers,
                            }),
                        )
                        .await
                    }
                    Ok(false) => first,
                    Err(lock_reason) => Err(format!("{err} ({lock_reason})")),
                }
            }
            other => other,
        }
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

    let mut session_id = match sess_val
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

    let mut active_model_pref: Option<String> = args.model.clone();
    let mut active_effort_pref: Option<String> = args
        .effort
        .as_deref()
        .and_then(normalize_dsh_effort)
        .map(str::to_string);

    apply_model_and_effort_prefs(
        &mut acp,
        &session_id,
        &mut config_options,
        active_model_pref.as_deref(),
        active_effort_pref.as_deref(),
    )
    .await;

    if active_model_pref.is_none() {
        active_model_pref = current_model_value(&config_options);
    }
    if active_effort_pref.is_none() {
        active_effort_pref = current_effort_name(&config_options).filter(|s| s != "default");
    }

    let mut emit_ctx = EmitContext {
        session_id: session_id.clone(),
        cwd: cwd_str.clone(),
        transcript_path: dsh_transcript_path(&cwd, &session_id),
        model: current_model_name(&config_options),
    };
    emit_dsh_event(&emit_ctx, "SessionStart", None, None, None, None);

    stamp_tmux_dsh_session_option(&session_id);
    print_session_banner(&session_id, &config_options, &cwd_str, permission_mode);

    let stdin_is_tty = io::stdin().is_terminal();
    let stdout_is_tty = io::stdout().is_terminal();
    let _raw_guard = raw_tty::RawTtyGuard::try_activate(stdin_is_tty);
    let raw_tty_active = _raw_guard.is_some();

    let mut stdin_rx = spawn_stdin_packet_reader(raw_tty_active);
    let mut console = InteractiveConsole::new(stdout_is_tty);
    let mut latest_usage = UsageSnapshot::default();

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
    'session_loop: loop {
        let next_input = if let Some(p) = queued_prompt.take() {
            p
        } else if let Some(q) = console.submitted_queue.pop_front() {
            q
        } else if console.stdin_eof {
            break 'session_loop;
        } else {
            loop {
                let esc_deadline = console.raw_parser.esc_pending_deadline;
                let pipe_deadline = console.pipe_deadline;
                tokio::select! {
                    pkt = stdin_rx.recv() => {
                        match pkt {
                            Some(p) => {
                                if console.handle_packet(p, false) == ConsoleSignal::ExitSession {
                                    break 'session_loop;
                                }
                            }
                            None => {
                                console.flush_pipe_burst();
                                console.stdin_eof = true;
                            }
                        }
                    }
                    _ = async {
                        match esc_deadline {
                            Some(dl) => tokio::time::sleep_until(dl).await,
                            None => std::future::pending::<()>().await,
                        }
                    } => {
                        let _ = console.handle_escape_timeout(false);
                    }
                    _ = async {
                        match pipe_deadline {
                            Some(dl) => tokio::time::sleep_until(dl).await,
                            None => std::future::pending::<()>().await,
                        }
                    } => {
                        console.flush_pipe_burst();
                    }
                    inc = acp.notif_rx.recv() => {
                        match inc {
                            Some(AcpIncoming::Stderr(line)) => {
                                eprintln!("[dsh] {line}");
                            }
                            Some(AcpIncoming::Notification { method, params }) => {
                                if method == "session/update" {
                                    if let Some(upd) = params.get("update") {
                                        match upd.get("sessionUpdate").and_then(Value::as_str).unwrap_or("") {
                                            "config_option_update" => {
                                                if let Some(arr) = upd.get("configOptions").and_then(Value::as_array) {
                                                    config_options = arr.clone();
                                                    emit_ctx.model = current_model_name(&config_options);
                                                }
                                            }
                                            "usage_update" => latest_usage.record_acp_update(upd),
                                            _ => {}
                                        }
                                    }
                                }
                            }
                            Some(AcpIncoming::Eof(e)) => {
                                if let Some(msg) = e {
                                    eprintln!("\n[dsh] connection closed: {msg}");
                                    exit_code = 1;
                                }
                                break 'session_loop;
                            }
                            None => break 'session_loop,
                            Some(AcpIncoming::Response { id, result }) => {
                                if let Some(tx) = acp.pending.remove(&id) {
                                    let _ = tx.send(result);
                                }
                            }
                            Some(AcpIncoming::Request { .. }) => {}
                        }
                    }
                    _ = tokio::signal::ctrl_c() => {
                        if console.handle_os_ctrl_c(false) == ConsoleSignal::ExitSession {
                            break 'session_loop;
                        }
                    }
                    _ = wait_unix_terminate_signal() => {
                        break 'session_loop;
                    }
                }
                if let Some(q) = console.submitted_queue.pop_front() {
                    break q;
                }
                if console.stdin_eof {
                    break 'session_loop;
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
        if trimmed == "/help" {
            println!(
                "[deepseek-harness] commands:\n\
  /help                        Show available slash commands\n\
  /status                      Show current session ID, model, effort, permissions, usage, and cwd\n\
  /model [<provider/>model]    Show current model & choices, or switch model\n\
  /effort [off|low|high|max]   Show current reasoning effort, or switch effort\n\
  /new, /clear                 Close current session and start a fresh ACP session\n\
  /exit, /quit, :q             Close session and exit"
            );
            print!("❯ ");
            let _ = io::stdout().flush();
            continue;
        }
        if trimmed == "/status" {
            print_session_status(
                &session_id,
                &config_options,
                permission_mode,
                &cwd_str,
                &latest_usage,
            );
            print!("❯ ");
            let _ = io::stdout().flush();
            continue;
        }
        if trimmed == "/new"
            || trimmed == "/clear"
            || trimmed.starts_with("/new ")
            || trimmed.starts_with("/clear ")
        {
            let is_clear = trimmed == "/clear" || trimmed.starts_with("/clear ");
            let rest_prompt = trimmed
                .strip_prefix("/new ")
                .or_else(|| trimmed.strip_prefix("/clear "))
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);

            let _ = acp
                .call("session/close", json!({ "sessionId": session_id }))
                .await;
            emit_dsh_event(&emit_ctx, "SessionEnd", None, None, None, None);

            match acp
                .call(
                    "session/new",
                    json!({
                        "cwd": cwd_str,
                        "mcpServers": mcp_servers,
                    }),
                )
                .await
            {
                Ok(fresh) => {
                    if let Some(next_sid) = fresh
                        .get("sessionId")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        session_id = next_sid.to_string();
                        if let Some(arr) = fresh.get("configOptions").and_then(Value::as_array) {
                            config_options = arr.clone();
                        }
                        latest_usage = UsageSnapshot::default();
                        apply_model_and_effort_prefs(
                            &mut acp,
                            &session_id,
                            &mut config_options,
                            active_model_pref.as_deref(),
                            active_effort_pref.as_deref(),
                        )
                        .await;
                        stamp_tmux_dsh_session_option(&session_id);
                        emit_ctx.session_id = session_id.clone();
                        emit_ctx.transcript_path = dsh_transcript_path(&cwd, &session_id);
                        emit_ctx.model = current_model_name(&config_options);
                        emit_dsh_event(&emit_ctx, "SessionStart", None, None, None, None);
                        if is_clear && stdout_is_tty {
                            print!("\x1b[2J\x1b[H");
                        }
                        print_session_banner(
                            &session_id,
                            &config_options,
                            &cwd_str,
                            permission_mode,
                        );
                        if let Some(p) = rest_prompt {
                            queued_prompt = Some(p);
                            continue;
                        }
                        emit_dsh_event(&emit_ctx, "Stop", None, None, None, None);
                    } else {
                        eprintln!(
                            "[deepseek-harness] failed to start new session: missing sessionId"
                        );
                    }
                }
                Err(e) => {
                    eprintln!("[deepseek-harness] failed to start new session: {e}");
                }
            }
            print!("\n❯ ");
            let _ = io::stdout().flush();
            continue;
        }
        if trimmed == "/model" {
            print_model_choices(&config_options);
            print!("❯ ");
            let _ = io::stdout().flush();
            continue;
        }
        if let Some(arg) = trimmed.strip_prefix("/model ") {
            let arg = arg.trim();
            if arg.is_empty() {
                print_model_choices(&config_options);
            } else if let Some((opaque, name)) = resolve_model_option(&config_options, arg) {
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
                        active_model_pref = current_model_value(&config_options).or(Some(opaque));
                        let disp = current_model_name(&config_options).unwrap_or(name);
                        emit_ctx.model = Some(disp.clone());
                        println!("[deepseek-harness] switched model -> {disp}");
                    }
                    Err(e) => eprintln!("[deepseek-harness] model change failed: {e}"),
                }
            } else {
                eprintln!("[deepseek-harness] unknown model option: {arg}");
                print_model_choices(&config_options);
            }
            print!("❯ ");
            let _ = io::stdout().flush();
            continue;
        }
        if trimmed == "/effort" {
            print_effort_status(&config_options);
            print!("❯ ");
            let _ = io::stdout().flush();
            continue;
        }
        if let Some(arg) = trimmed.strip_prefix("/effort ") {
            let arg = arg.trim();
            if arg.is_empty() {
                print_effort_status(&config_options);
            } else if let Some(eff) = normalize_dsh_effort(arg) {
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
                        active_effort_pref = Some(eff.to_string());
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

        // Run one ACP prompt turn (with image content blocks + automatic path fallback when model lacks vision).
        emit_dsh_event(&emit_ctx, "UserPromptSubmit", None, None, None, None);
        let full_blocks = build_prompt_content_blocks_with_opts(&next_input, &cwd, true);
        let has_inline_images = full_blocks
            .iter()
            .any(|b| b.get("type").and_then(Value::as_str) == Some("image"));
        let mut retried_without_images = !acp_image_prompt_enabled && has_inline_images;
        let prompt_blocks = if retried_without_images {
            println!(
                "\n[deepseek-harness] 当前模型不支持原生多模态图片直传，已自动转为传递本地图片路径"
            );
            build_prompt_content_blocks_with_opts(&next_input, &cwd, false)
        } else {
            full_blocks
        };
        let mut prompt_rx = acp.start_request(
            "session/prompt",
            json!({
                "sessionId": session_id,
                "prompt": prompt_blocks,
            }),
        );

        let mut in_thought = false;
        let mut in_text = false;
        let mut assistant_acc = String::new();
        let mut active_tools: HashMap<String, ActiveToolMeta> = HashMap::new();
        let mut turn_error: Option<String> = None;
        let mut was_cancelled = false;
        let mut spinner_ticker = tokio::time::interval(Duration::from_millis(SPINNER_TICK_MS));
        spinner_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        console.spinner.show();

        let mut terminate_after_turn = false;
        loop {
            let esc_deadline = console.raw_parser.esc_pending_deadline;
            let pipe_deadline = console.pipe_deadline;
            let mut sig = ConsoleSignal::None;

            tokio::select! {
                res = &mut prompt_rx => {
                    console.spinner.clear();
                    if let Some(ps) = console.perm_prompt.take() {
                        acp.send_reply(
                            ps.request_id,
                            json!({ "outcome": { "outcome": "selected", "optionId": ps.spec.reject_once_opt } }),
                        );
                    }
                    match res {
                        Ok(Ok(_val)) => {}
                        Ok(Err(err_msg)) => {
                            if !was_cancelled
                                && has_inline_images
                                && !retried_without_images
                                && is_acp_image_unsupported_error(&err_msg)
                            {
                                retried_without_images = true;
                                println!("\n[deepseek-harness] 当前模型不支持原生多模态图片直传，已自动降级为传递本地图片路径重试");
                                prompt_rx = acp.start_request(
                                    "session/prompt",
                                    json!({
                                        "sessionId": session_id,
                                        "prompt": build_prompt_content_blocks_with_opts(&next_input, &cwd, false),
                                    }),
                                );
                                console.spinner.show();
                                continue;
                            }
                            if !was_cancelled {
                                turn_error = Some(err_msg.clone());
                                eprintln!("\n[dsh] turn error: {err_msg}");
                            }
                        }
                        Err(_) => {
                            if !was_cancelled {
                                turn_error = Some("prompt channel closed".into());
                            }
                        }
                    }
                    break;
                }
                _ = spinner_ticker.tick(), if console.spinner.active => {
                    console.spinner.tick();
                }
                pkt = stdin_rx.recv() => {
                    match pkt {
                        Some(p) => sig = console.handle_packet(p, true),
                        None => {
                            console.flush_pipe_burst();
                            console.stdin_eof = true;
                            if let Some(ps) = console.perm_prompt.take() {
                                sig = ConsoleSignal::PermissionResolved {
                                    request_id: ps.request_id,
                                    option_id: ps.spec.reject_once_opt,
                                };
                            }
                        }
                    }
                }
                _ = async {
                    match esc_deadline {
                        Some(dl) => tokio::time::sleep_until(dl).await,
                        None => std::future::pending::<()>().await,
                    }
                } => {
                    sig = console.handle_escape_timeout(true);
                }
                _ = async {
                    match pipe_deadline {
                        Some(dl) => tokio::time::sleep_until(dl).await,
                        None => std::future::pending::<()>().await,
                    }
                } => {
                    console.flush_pipe_burst();
                }
                inc = acp.notif_rx.recv() => {
                    match inc {
                        Some(AcpIncoming::Response { id, result }) => {
                            if let Some(tx) = acp.pending.remove(&id) {
                                let _ = tx.send(result);
                            }
                        }
                        Some(AcpIncoming::Stderr(line)) => {
                            let was_spinning = console.spinner.active;
                            console.spinner.clear();
                            eprintln!("[dsh] {line}");
                            if was_spinning && console.perm_prompt.is_none() && !in_thought && !in_text {
                                console.spinner.show();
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
                                        if !t.is_empty() {
                                            console.spinner.clear();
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
                                }
                                "agent_message_chunk" => {
                                    if let Some(t) = upd.pointer("/content/text").and_then(Value::as_str) {
                                        if !t.is_empty() {
                                            console.spinner.clear();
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
                                }
                                "tool_call" => {
                                    console.spinner.clear();
                                    if in_thought || in_text {
                                        println!();
                                        in_thought = false;
                                        in_text = false;
                                    }
                                    let cid = upd.get("toolCallId").and_then(Value::as_str).unwrap_or("").to_string();
                                    let title = upd
                                        .get("title")
                                        .and_then(Value::as_str)
                                        .map(str::trim)
                                        .filter(|s| !s.is_empty())
                                        .unwrap_or("tool")
                                        .to_string();
                                    let summary = summarize_tool_raw_input(upd.get("rawInput"));
                                    if !cid.is_empty() {
                                        active_tools.insert(
                                            cid,
                                            ActiveToolMeta {
                                                title: title.clone(),
                                                summary: summary.clone(),
                                            },
                                        );
                                    }
                                    if summary.is_empty() {
                                        println!("● {title}");
                                    } else {
                                        println!("● {title}({summary})");
                                    }
                                    emit_dsh_event(&emit_ctx, "PreToolUse", Some(&title), Some(&summary), None, None);
                                    if console.perm_prompt.is_none() {
                                        console.spinner.show();
                                    }
                                }
                                "tool_call_update" => {
                                    console.spinner.clear();
                                    if in_thought || in_text {
                                        println!();
                                        in_thought = false;
                                        in_text = false;
                                    }
                                    let cid = upd.get("toolCallId").and_then(Value::as_str).unwrap_or("");
                                    let tool_meta = active_tools.remove(cid);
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
                                        tool_meta.as_ref().map(|m| m.title.as_str()),
                                        Some(&preview),
                                        None,
                                        (status == "failed").then_some(preview.as_str()),
                                    );
                                    if console.perm_prompt.is_none() {
                                        console.spinner.show();
                                    }
                                }
                                "config_option_update" => {
                                    if let Some(arr) = upd.get("configOptions").and_then(Value::as_array) {
                                        config_options = arr.clone();
                                        emit_ctx.model = current_model_name(&config_options);
                                    }
                                }
                                "usage_update" => {
                                    latest_usage.record_acp_update(upd);
                                }
                                _ => {}
                            }
                        }
                        Some(AcpIncoming::Request { id, method, params }) => {
                            if method == "session/request_permission" {
                                let spec = resolve_permission_spec(&params, &active_tools);
                                if permission_mode == "danger-full-access" {
                                    acp.send_reply(
                                        id,
                                        json!({
                                            "outcome": { "outcome": "selected", "optionId": spec.allow_once_opt }
                                        }),
                                    );
                                } else {
                                    console.spinner.clear();
                                    if in_thought || in_text {
                                        println!();
                                        in_thought = false;
                                        in_text = false;
                                    }
                                    let emit_summary = if spec.summary.is_empty() {
                                        "awaiting user approval"
                                    } else {
                                        spec.summary.as_str()
                                    };
                                    emit_dsh_event(
                                        &emit_ctx,
                                        "PermissionRequest",
                                        Some(&spec.title),
                                        Some(emit_summary),
                                        None,
                                        None,
                                    );
                                    console.open_permission_prompt(id, spec);
                                }
                            }
                        }
                        Some(AcpIncoming::Eof(e)) => {
                            console.spinner.clear();
                            turn_error = Some(e.unwrap_or_else(|| "dsh ACP closed mid-turn".into()));
                            break;
                        }
                        None => {
                            console.spinner.clear();
                            turn_error = Some("dsh ACP stream closed".into());
                            break;
                        }
                    }
                }
                _ = tokio::signal::ctrl_c() => {
                    sig = console.handle_os_ctrl_c(true);
                }
                _ = wait_unix_terminate_signal() => {
                    console.spinner.clear();
                    terminate_after_turn = true;
                    acp.send_notification("session/cancel", json!({ "sessionId": session_id }));
                    break;
                }
            }

            match sig {
                ConsoleSignal::None | ConsoleSignal::ExitSession => {}
                ConsoleSignal::CancelTurn(label) => {
                    console.spinner.clear();
                    if !was_cancelled {
                        was_cancelled = true;
                        eprintln!("\n{label} [cancelling turn]");
                        emit_dsh_event(&emit_ctx, "Interrupt", None, None, None, None);
                    }
                    acp.send_notification("session/cancel", json!({ "sessionId": session_id }));
                }
                ConsoleSignal::PermissionResolved {
                    request_id,
                    option_id,
                } => {
                    let approved = option_id != "reject-once"
                        && !option_id.starts_with("reject")
                        && !option_id.starts_with("deny");
                    acp.send_reply(
                        request_id,
                        json!({
                            "outcome": { "outcome": "selected", "optionId": option_id }
                        }),
                    );
                    if approved {
                        emit_dsh_event(&emit_ctx, "PreToolUse", None, None, None, None);
                    }
                    console.spinner.show();
                }
                ConsoleSignal::PermissionCancelledAndInterrupt {
                    request_id,
                    option_id,
                } => {
                    console.spinner.clear();
                    acp.send_reply(
                        request_id,
                        json!({
                            "outcome": { "outcome": "selected", "optionId": option_id }
                        }),
                    );
                    if !was_cancelled {
                        was_cancelled = true;
                        eprintln!("\n^C [cancelling turn]");
                        emit_dsh_event(&emit_ctx, "Interrupt", None, None, None, None);
                    }
                    acp.send_notification("session/cancel", json!({ "sessionId": session_id }));
                }
            }
        }

        console.spinner.clear();
        if in_thought || in_text {
            println!();
        }
        if terminate_after_turn {
            break 'session_loop;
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

    console.spinner.clear();
    let _ = acp
        .call("session/close", json!({ "sessionId": session_id }))
        .await;
    emit_dsh_event(&emit_ctx, "SessionEnd", None, None, None, None);
    raw_tty::restore_now();
    exit_code
}

#[cfg(test)]
mod tests {
    use super::*;
    use starfane_tmux::{
        detect_interactive_permission_prompt, parse_interactive_prompt, InteractivePromptKind,
    };

    #[test]
    fn encodes_dsh_workspace_slug_and_resolves_provider_qualified_models() {
        assert_eq!(
            encode_dsh_workspace_slug(Path::new("/Users/wujie/Work/workflow/")),
            "--Users-wujie-Work-workflow--"
        );
        let opts = vec![json!({
            "id": "model",
            "currentValue": "[\"sbtunnel\",\"deepseek-v4-pro\"]",
            "options": [
                {
                    "group": "deepseek-official",
                    "options": [
                        { "value": "[\"deepseek-official\",\"deepseek-v4-flash\"]", "name": "deepseek-v4-flash" },
                        { "value": "[\"deepseek-official\",\"deepseek-v4-pro\"]", "name": "DeepSeek-V4-Pro" }
                    ]
                },
                {
                    "group": "sbtunnel",
                    "options": [
                        { "value": "[\"sbtunnel\",\"deepseek-flash\"]", "name": "DeepSeek-V4.1-Flash" },
                        { "value": "[\"sbtunnel\",\"deepseek-v4-pro\"]", "name": "DeepSeek-V4-Pro" },
                        { "value": "[\"sbtunnel\",\"Qwen/Qwen3-Coder\"]", "name": "Qwen3-Coder" }
                    ]
                }
            ]
        })];
        // Explicit `<provider>/<model>` disambiguates overlapping model IDs across providers.
        assert_eq!(
            resolve_model_option(&opts, "deepseek-official/deepseek-v4-pro"),
            Some((
                "[\"deepseek-official\",\"deepseek-v4-pro\"]".into(),
                "DeepSeek-V4-Pro".into()
            ))
        );
        assert_eq!(
            resolve_model_option(&opts, "sbtunnel/deepseek-v4-pro"),
            Some((
                "[\"sbtunnel\",\"deepseek-v4-pro\"]".into(),
                "DeepSeek-V4-Pro".into()
            ))
        );
        // Bare `<model>` prefers active provider on collision.
        assert_eq!(
            resolve_model_option(&opts, "deepseek-v4-pro"),
            Some((
                "[\"sbtunnel\",\"deepseek-v4-pro\"]".into(),
                "DeepSeek-V4-Pro".into()
            ))
        );
        // Model ID containing an internal slash under a provider (`sbtunnel/Qwen/Qwen3-Coder`).
        assert_eq!(
            resolve_model_option(&opts, "sbtunnel/Qwen/Qwen3-Coder"),
            Some((
                "[\"sbtunnel\",\"Qwen/Qwen3-Coder\"]".into(),
                "Qwen3-Coder".into()
            ))
        );
        assert_eq!(
            resolve_model_option(&opts, "DeepSeek-V4.1-Flash"),
            Some((
                "[\"sbtunnel\",\"deepseek-flash\"]".into(),
                "DeepSeek-V4.1-Flash".into()
            ))
        );
        assert_eq!(
            current_model_name(&opts).as_deref(),
            Some("sbtunnel/DeepSeek-V4-Pro")
        );
        assert_eq!(normalize_dsh_effort("xhigh"), Some("max"));
        assert_eq!(normalize_dsh_effort("off"), Some("off"));
    }

    #[test]
    fn permission_dialog_parses_in_gate_rs_and_rejects_unrelated_chat_messages() {
        let mut active_tools = HashMap::new();
        active_tools.insert(
            "call_00_abc".to_string(),
            ActiveToolMeta {
                title: "bash".into(),
                summary: "cargo test --workspace".into(),
            },
        );

        // 1. 3-option dialog (with `allow_always`)
        let params3 = json!({
            "toolCall": { "toolCallId": "call_00_abc" },
            "options": [
                { "optionId": "allow-1", "kind": "allow_once" },
                { "optionId": "allow-all", "kind": "allow_always" },
                { "optionId": "deny-1", "kind": "reject_once" }
            ]
        });
        let spec3 = resolve_permission_spec(&params3, &active_tools);
        let block3 = format_permission_block(&spec3, 0);
        assert!(block3.contains("Requesting permission for: bash(cargo test --workspace)"));
        assert!(block3.contains("❯ 1. Yes, allow once\n  2. Always allow\n  3. No, deny"));
        assert_eq!(
            detect_interactive_permission_prompt(AgentKind::Dsh, &block3),
            Some("command permission awaiting approval in DSH")
        );
        let parsed3 =
            parse_interactive_prompt(AgentKind::Dsh, &block3).expect("gate.rs must parse 3-opt");
        assert_eq!(parsed3.kind, InteractivePromptKind::Permission);
        assert_eq!(parsed3.header.as_deref(), Some("Permission"));
        assert_eq!(
            parsed3.command_preview.as_deref(),
            Some("bash(cargo test --workspace)")
        );
        assert_eq!(parsed3.options.len(), 3);
        assert_eq!(parsed3.active_index, 0);

        assert_eq!(
            classify_permission_input("", &spec3, 0).as_deref(),
            Some("allow-1")
        );
        assert_eq!(
            classify_permission_input("2", &spec3, 0).as_deref(),
            Some("allow-all")
        );
        assert_eq!(
            classify_permission_input("a", &spec3, 0).as_deref(),
            Some("allow-all")
        );
        assert_eq!(
            classify_permission_input("3", &spec3, 0).as_deref(),
            Some("deny-1")
        );
        // Multi-word chat messages must NOT be swallowed as `"no"`.
        assert_eq!(
            classify_permission_input("now fix the failing test please", &spec3, 0),
            None
        );

        // 2. 2-option dialog (no `allow_always`, renumbered `2. No, deny`)
        let params2 = json!({
            "toolCall": { "title": "Write", "rawInput": { "file_path": "src/main.rs" } },
            "options": [
                { "optionId": "ok-once", "kind": "allow_once" },
                { "optionId": "no-once", "kind": "reject_once" }
            ]
        });
        let spec2 = resolve_permission_spec(&params2, &HashMap::new());
        let block2 = format_permission_block(&spec2, 1);
        assert!(block2.contains("  1. Yes, allow once\n❯ 2. No, deny"));
        assert!(!block2.contains("Always allow"));
        let parsed2 =
            parse_interactive_prompt(AgentKind::Dsh, &block2).expect("gate.rs must parse 2-opt");
        assert_eq!(parsed2.kind, InteractivePromptKind::Permission);
        assert_eq!(parsed2.options.len(), 2);
        assert_eq!(parsed2.active_index, 1);
        assert_eq!(
            classify_permission_input("", &spec2, 1).as_deref(),
            Some("no-once")
        );
        assert_eq!(
            classify_permission_input("2", &spec2, 0).as_deref(),
            Some("no-once")
        );
        assert_eq!(classify_permission_input("a", &spec2, 0), None);
    }

    #[test]
    fn raw_input_parser_handles_split_bracketed_paste_escape_and_idle_ctrl_c() {
        let mut parser = RawInputParser::new();
        let mut all = Vec::new();
        all.extend(parser.feed_chunk("\x1b[20"));
        all.extend(parser.feed_chunk("0~line1\r\nline2\nline3\x1b[2"));
        all.extend(parser.feed_chunk("01~\r"));

        let pasted: String = all
            .iter()
            .filter_map(|e| match e {
                RawInputEvent::PasteChar(c) => Some(*c),
                _ => None,
            })
            .collect();
        assert_eq!(pasted, "line1\nline2\nline3");
        assert_eq!(
            all.iter().filter(|e| **e == RawInputEvent::Enter).count(),
            1
        );

        // Bare `\x1b` sets pending deadline and flushes to `RawInputEvent::Escape`.
        assert!(parser.feed_chunk("\x1b").is_empty());
        assert!(parser.esc_pending_deadline.is_some());
        assert_eq!(parser.flush_expired_escape(), Some(RawInputEvent::Escape));

        // Arrow CSI `\x1b[B` resolves immediately to `Down` without pending bare Escape.
        assert_eq!(parser.feed_chunk("\x1b[B"), vec![RawInputEvent::Down]);
        assert!(parser.esc_pending_deadline.is_none());

        // Idle Ctrl+C safety: first Ctrl+C clears draft & warns; second within 2s exits.
        let mut draft = "partial draft".to_string();
        let mut last_ms = 0u64;
        assert_eq!(
            evaluate_idle_ctrl_c(&mut draft, &mut last_ms, 10_000),
            IdleCtrlCAction::WarnAndKeepAlive
        );
        assert!(draft.is_empty());
        // After > 2s, single Ctrl+C still warns instead of exiting.
        assert_eq!(
            evaluate_idle_ctrl_c(&mut draft, &mut last_ms, 12_500),
            IdleCtrlCAction::WarnAndKeepAlive
        );
        // Second Ctrl+C within 2s exits cleanly.
        assert_eq!(
            evaluate_idle_ctrl_c(&mut draft, &mut last_ms, 13_800),
            IdleCtrlCAction::ExitSession
        );
    }

    #[test]
    fn builds_image_prompt_blocks_handles_usage_update_and_slash_commands() {
        let dir = std::env::temp_dir().join(format!(
            "starfane-dsh-img-{}",
            starfane_proto::id::new_id("T")
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let img_path = dir.join("shot 1.png");
        // Valid 1x1 PNG bytes
        let png_bytes: [u8; 67] = [
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48,
            0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00,
            0x00, 0x90, 0x77, 0x53, 0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41, 0x54, 0x08,
            0xD7, 0x63, 0xF8, 0xCF, 0xC0, 0x00, 0x00, 0x03, 0x01, 0x01, 0x00, 0x18, 0xDD, 0x8D,
            0xB0, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42,
        ];
        std::fs::write(&img_path, png_bytes).unwrap();
        let fake_img = dir.join("fake.png");
        std::fs::write(&fake_img, b"not a real png").unwrap();

        let prompt = format!(
            "看图 [图片: {}]（附图片：{}，请分析）",
            img_path.display(),
            fake_img.display()
        );
        let blocks = build_prompt_content_blocks(&prompt, &dir);
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0]["type"], "image");
        assert_eq!(blocks[0]["mimeType"], "image/png");
        assert_eq!(blocks[0]["data"], encode_base64(&png_bytes));
        assert_eq!(blocks[1]["type"], "text");

        let fallback_blocks = build_prompt_content_blocks_with_opts(&prompt, &dir, false);
        assert_eq!(fallback_blocks.len(), 1);
        assert_eq!(fallback_blocks[0]["type"], "text");
        assert!(fallback_blocks[0]["text"]
            .as_str()
            .unwrap()
            .contains("does not accept inline vision image blocks"));
        assert!(is_acp_image_unsupported_error(
            "Invalid params: inline image prompts were not advertised by this connection"
        ));
        assert!(is_acp_image_unsupported_error(
            "model \"deepseek-flash\" does not declare image input"
        ));
        assert!(DSH_ACP_VISION_PATCH_YAML.contains("model: deepseek-flash"));
        assert!(has_explicit_acp_id_patch("- id: acp\n  config:\n"));
        assert!(!has_explicit_acp_id_patch("- id: llm-pi-ai\n  config:\n"));
        let _ = std::fs::remove_dir_all(&dir);

        let mut usage = UsageSnapshot::default();
        usage.record_acp_update(&json!({
            "sessionUpdate": "usage_update",
            "used": 42_500,
            "size": 256_000,
            "cost": { "amount": 0.125, "currency": "CNY" }
        }));
        assert_eq!(usage.used, Some(42_500));
        assert_eq!(usage.size, Some(256_000));
        assert_eq!(usage.cost.as_deref(), Some("0.1250 CNY"));

        for cmd in [
            "/help",
            "/status",
            "/new",
            "/clear",
            "/model",
            "/model sbtunnel/deepseek-v4-pro",
            "/effort",
            "/effort max",
            "/exit",
            ":q",
        ] {
            assert!(is_slash_command_line(cmd), "expected slash cmd: {cmd}");
        }
        assert!(!is_slash_command_line("normal chat message"));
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

    #[test]
    fn desktop_lock_classifier_releases_only_idle_desktop_and_protects_busy_or_cli_holders() {
        let ps_idle = "\
24407     1 /Applications/DeepSeek Harness.app/Contents/MacOS/DeepSeek Harness
24427 24407 /Applications/DeepSeek Harness.app/Contents/Frameworks/DeepSeek Harness Helper.app/Contents/MacOS/DeepSeek Harness Helper --type=gpu-process
24669 24407 /Applications/DeepSeek Harness.app/Contents/MacOS/DeepSeek Harness --expose-internals /Applications/DeepSeek Harness.app/Contents/Resources/app.asar/dsh/node_modules/@deepseek-ai/dsh-desktop-host/lib/index.js
";
        assert_eq!(
            classify_desktop_lock_holders(&[24669], ps_idle, false),
            DesktopLockDecision::Release {
                kill_pids: vec![24407, 24669]
            }
        );

        // Recent `.zstd` write (< 15s) -> refuse release!
        assert!(matches!(
            classify_desktop_lock_holders(&[24669], ps_idle, true),
            DesktopLockDecision::BusyDesktop { pid: 24669, .. }
        ));

        // Active child tool process under `dsh-desktop-host` -> refuse release!
        let ps_busy_child = format!("{ps_idle}31002 24669 /bin/zsh -c adb devices\n");
        assert!(matches!(
            classify_desktop_lock_holders(&[24669], &ps_busy_child, false),
            DesktopLockDecision::BusyDesktop { pid: 24669, .. }
        ));

        // Another CLI `dsh --profile acp` session holding `session.lock` -> refuse release!
        let ps_cli = "\
41000 40999 /Applications/DeepSeek Harness.app/Contents/Resources/runtime/cli/bin/dsh --profile acp
";
        assert_eq!(
            classify_desktop_lock_holders(&[41000], ps_cli, false),
            DesktopLockDecision::NonDesktopHolder { pid: 41000 }
        );
    }
}
