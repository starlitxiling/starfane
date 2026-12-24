//! Live tmux agent pane discovery & terminal tail capture.
//!
//! Discovers already-running `claude` (including versioned binaries like `2.1.299`),
//! `codex`, and `agy` sessions across all tmux panes by inspecting `tmux list-panes -a`
//! alongside a single `ps -eo pid=,ppid=,args=` snapshot.

use crate::error::TmuxError;
use crate::model::PaneInfo;
use crate::{valid_pane, Tmux};
use serde::{Deserialize, Serialize};
use starfane_proto::{AgentKind, PaneId};
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};

/// Hard cap on captured preview text for standard tail requests (256 KiB).
pub const MAX_CAPTURE_BYTES: usize = 256 * 1024;
/// Hard cap on captured preview text for full/paginated history requests (4 MiB).
pub const MAX_FULL_CAPTURE_BYTES: usize = 4 * 1024 * 1024;
const MIN_CAPTURE_LINES: usize = 1;
/// Default cap on lines for standard tail requests.
pub const MAX_CAPTURE_LINES: usize = 2000;
/// Hard cap on lines for full/paginated history requests.
pub const MAX_FULL_CAPTURE_LINES: usize = 50_000;

/// Options controlling live tmux pane discovery.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DiscoverOptions {
    /// Also include non-agent panes (plain shells, training processes, monitors) as `AgentKind::Shell`.
    pub include_shell_panes: bool,
}

/// Request parameters for pane scrollback capture (tail, full `-S -`, or cursor-paginated).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CaptureRequest {
    /// Number of lines to return.
    pub lines: usize,
    /// When `true`, fetch full scrollback (`-S -`, up to [`MAX_FULL_CAPTURE_LINES`] / [`MAX_FULL_CAPTURE_BYTES`]).
    pub all: bool,
    /// Optional 0-based line cursor (`0` = oldest scrollback line): return up to `lines` ending strictly before this line.
    pub before_line: Option<usize>,
}

impl CaptureRequest {
    pub fn tail(lines: usize) -> Self {
        Self {
            lines,
            all: false,
            before_line: None,
        }
    }

    pub fn full() -> Self {
        Self {
            lines: MAX_FULL_CAPTURE_LINES,
            all: true,
            before_line: None,
        }
    }

    pub fn page_before(before_line: usize, lines: usize) -> Self {
        Self {
            lines,
            all: false,
            before_line: Some(before_line),
        }
    }
}

/// Declarative process-matching rule for a custom external CLI adapter (`[[custom_agents]]`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CustomProcessMatcher {
    pub id: String,
    pub process_names: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_flag: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort_flag: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_flag: Option<String>,
}

/// Metadata for an active coding-agent pane discovered in tmux.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DiscoveredPane {
    pub pane_id: PaneId,
    /// tmux target string formatted as `session:window_index.pane_index`.
    pub tmux_target: String,
    /// Human-friendly label `<session_name>-<window_name>`.
    pub tmux_label: String,
    pub agent: AgentKind,
    /// Set when matched against a configured [`CustomProcessMatcher`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_agent: Option<String>,
    pub cwd: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_root: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Explicit reasoning/thinking effort parsed from process flags, if present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    /// PID of the detected agent CLI process inside the pane, if matched via `ps`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_pid: Option<u32>,
    /// All PIDs in the pane's process subtree (BFS up to depth 4) for exact session-file lookup.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub subtree_pids: Vec<u32>,
    /// Explicit CLI resume session UUID parsed from `codex resume`, `--resume`, or a suspended waiter, if present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_resume_id: Option<String>,
    /// True when this pane is running Starfane's own suspended-session waiter script (`[starfane] ... 会话已休眠`).
    #[serde(default)]
    pub suspended_waiter: bool,
    pub pane_in_mode: bool,
    pub pane_dead: bool,
    pub pane_current_command: String,
    #[serde(default)]
    pub history_size: u32,
    #[serde(default)]
    pub cursor_x: u32,
    #[serde(default)]
    pub cursor_y: u32,
}

/// Captured slice of a pane returned by preview endpoints (tail, paginated, or full history).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PanePreview {
    pub pane_id: PaneId,
    pub lines: usize,
    pub text: String,
    pub in_mode: bool,
    pub dead: bool,
    /// Total lines currently held by the multiplexer (scrollback + visible screen).
    #[serde(default)]
    pub total_lines: usize,
    /// 0-based index of the first returned line (`0` = oldest scrollback line).
    #[serde(default)]
    pub start_line: usize,
    /// True when older lines exist before `start_line`.
    #[serde(default)]
    pub has_more: bool,
    /// Cursor to pass as `before_line` to load earlier lines without overlap or gaps.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_before_line: Option<usize>,
    /// True when the response hit the line or byte safety fuse.
    #[serde(default)]
    pub truncated: bool,
    /// Current terminal width in columns (`#{pane_width}`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pane_width: Option<u16>,
    /// Current terminal height in rows (`#{pane_height}`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pane_height: Option<u16>,
    /// True when no interactive client is attached and this is a single-pane window (`session_attached == 0 && window_panes == 1`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub can_resize: Option<bool>,
}

/// Standalone helper: discover all running agent panes on `socket` (`None` = default tmux server).
pub fn discover_agent_panes(socket: Option<&str>) -> Result<Vec<DiscoveredPane>, TmuxError> {
    let tmux = Tmux::new(PathBuf::from("tmux"), socket.map(str::to_string));
    tmux.discover_agent_panes()
}

/// Standalone helper: capture the last `lines` of `pane_id` (capped at [`MAX_CAPTURE_BYTES`], trailing blank lines stripped).
pub fn capture_pane_tail(
    socket: Option<&str>,
    pane_id: &PaneId,
    lines: usize,
) -> Result<String, TmuxError> {
    let tmux = Tmux::new(PathBuf::from("tmux"), socket.map(str::to_string));
    tmux.capture_pane_tail(pane_id, lines)
}

impl Tmux {
    /// Discover all running `claude`, `codex`, and `agy` panes on this tmux server.
    pub fn discover_agent_panes(&self) -> Result<Vec<DiscoveredPane>, TmuxError> {
        let panes = self.list_panes()?;
        Ok(self.discover_agent_panes_from(&panes))
    }

    /// Discover running panes from an already-fetched pane list under `opts`.
    pub fn discover_panes_from(
        &self,
        panes: &[PaneInfo],
        opts: DiscoverOptions,
    ) -> Vec<DiscoveredPane> {
        if panes.is_empty() {
            return Vec::new();
        }
        let ps_out = self
            .transport
            .run(
                Path::new("ps"),
                &["-eo".to_string(), "pid=,ppid=,args=".to_string()],
                None,
            )
            .map(|o| if o.success { o.stdout } else { String::new() })
            .unwrap_or_default();

        classify_panes_with_custom(
            panes,
            &ps_out,
            opts,
            self.transport.is_local(),
            &self.custom_agents,
        )
    }

    /// Discover running `claude`, `codex`, and `agy` panes from an already-fetched pane list.
    pub fn discover_agent_panes_from(&self, panes: &[PaneInfo]) -> Vec<DiscoveredPane> {
        self.discover_panes_from(panes, DiscoverOptions::default())
    }

    /// Capture the last `lines` lines of `pane_id`, trimming trailing empty lines and capping at [`MAX_CAPTURE_BYTES`].
    pub fn capture_pane_tail(&self, pane_id: &PaneId, lines: usize) -> Result<String, TmuxError> {
        valid_pane(pane_id)?;
        let clamped = lines.clamp(MIN_CAPTURE_LINES, MAX_CAPTURE_LINES);
        let start = format!("-{clamped}");
        let raw = self.run(
            &[
                "capture-pane",
                "-p",
                "-J",
                "-t",
                pane_id.as_str(),
                "-S",
                &start,
            ],
            None,
        )?;
        Ok(trim_and_cap_tail(&raw, clamped, MAX_CAPTURE_BYTES))
    }

    /// Capture multiple panes' tails in a single batched `tmux` invocation using `;` separators.
    /// Falls back to per-pane capture only if the batched command fails (e.g. a pane exited mid-call).
    pub fn capture_panes_tail_batch(
        &self,
        targets: &[(&PaneId, usize)],
    ) -> HashMap<PaneId, String> {
        let mut out = HashMap::new();
        if targets.is_empty() {
            return out;
        }
        if targets.len() == 1 {
            let (pid, lines) = targets[0];
            if let Ok(text) = self.capture_pane_tail(pid, lines) {
                out.insert(pid.clone(), text);
            }
            return out;
        }

        // Nonce marker contains no `%` or `#` so tmux `display-message -p` prints it verbatim.
        let marker = format!("__SF_CAP_END_{}__", std::process::id());
        let mut args: Vec<String> = Vec::with_capacity(targets.len() * 10);
        let mut valid_targets: Vec<(&PaneId, usize)> = Vec::with_capacity(targets.len());
        for &(pid, lines) in targets {
            if valid_pane(pid).is_err() {
                continue;
            }
            let clamped = lines.clamp(MIN_CAPTURE_LINES, MAX_CAPTURE_LINES);
            if !args.is_empty() {
                args.push(";".into());
            }
            args.extend([
                "capture-pane".into(),
                "-p".into(),
                "-J".into(),
                "-t".into(),
                pid.as_str().to_string(),
                "-S".into(),
                format!("-{clamped}"),
                ";".into(),
                "display-message".into(),
                "-p".into(),
                marker.clone(),
            ]);
            valid_targets.push((pid, clamped));
        }
        if valid_targets.is_empty() {
            return out;
        }

        if let Ok(raw) = self.run_owned(&args, None) {
            let segments = split_batch_capture(&raw, &marker);
            if segments.len() == valid_targets.len() {
                for ((pid, clamped), seg) in valid_targets.into_iter().zip(segments) {
                    out.insert(
                        pid.clone(),
                        trim_and_cap_tail(&seg, clamped, MAX_CAPTURE_BYTES),
                    );
                }
                return out;
            }
        }

        // Resilient fallback if a pane died during the batched call.
        for &(pid, lines) in targets {
            if let Ok(text) = self.capture_pane_tail(pid, lines) {
                out.insert(pid.clone(), text);
            }
        }
        out
    }

    /// Fetch pane preview (tail, paginated scrollback, or full `-S -`) together with pane flags and cursor metadata.
    pub fn capture_pane(
        &self,
        pane_id: &PaneId,
        req: &CaptureRequest,
    ) -> Result<PanePreview, TmuxError> {
        valid_pane(pane_id)?;
        let meta_raw = self.run(
            &[
                "display-message",
                "-p",
                "-t",
                pane_id.as_str(),
                "#{history_size}\t#{pane_height}\t#{pane_in_mode}\t#{pane_dead}\t#{pane_width}\t#{window_panes}\t#{session_attached}",
            ],
            None,
        )?;
        let meta_line = meta_raw.trim_end_matches(['\r', '\n']);
        let parts = crate::model::split_tmux_fields(meta_line);
        if parts.len() != 4 && parts.len() < 7 {
            return Err(TmuxError::Parse(format!(
                "unexpected capture meta for {pane_id}: {meta_line:?}"
            )));
        }
        let history_size = parts[0].trim().parse::<usize>().unwrap_or(0);
        let pane_height = parts[1].trim().parse::<usize>().unwrap_or(0);
        let in_mode = parts[2].trim() == "1";
        let dead = parts[3].trim() == "1";
        let pane_width_opt = parts
            .get(4)
            .and_then(|s| s.trim().parse::<u16>().ok())
            .filter(|&w| w > 0);
        let window_panes = parts.get(5).and_then(|s| s.trim().parse::<u32>().ok());
        let session_attached = parts.get(6).and_then(|s| s.trim().parse::<u32>().ok());
        let pane_height_opt =
            (pane_height > 0).then_some(pane_height.min(u16::MAX as usize) as u16);
        let can_resize = match (session_attached, window_panes) {
            (Some(att), Some(wp)) => Some(att == 0 && wp == 1),
            _ => None,
        };
        let total_lines = history_size.saturating_add(pane_height);

        if let Some(before) = req.before_line {
            let limit = req.lines.clamp(MIN_CAPTURE_LINES, MAX_FULL_CAPTURE_LINES);
            let end_excl = before.min(total_lines);
            if end_excl == 0 {
                return Ok(PanePreview {
                    pane_id: pane_id.clone(),
                    lines: limit,
                    text: String::new(),
                    in_mode,
                    dead,
                    total_lines,
                    start_line: 0,
                    has_more: false,
                    next_before_line: None,
                    truncated: false,
                    pane_width: pane_width_opt,
                    pane_height: pane_height_opt,
                    can_resize,
                });
            }
            let start_idx = end_excl.saturating_sub(limit);
            let tmux_start = (start_idx as isize) - (history_size as isize);
            let tmux_end = ((end_excl - 1) as isize) - (history_size as isize);
            let s_arg = tmux_start.to_string();
            let e_arg = tmux_end.to_string();
            let raw = self.run(
                &[
                    "capture-pane",
                    "-p",
                    "-t",
                    pane_id.as_str(),
                    "-S",
                    &s_arg,
                    "-E",
                    &e_arg,
                ],
                None,
            )?;
            let (text, dropped_top, byte_truncated) =
                cap_page_bytes(&raw, limit, MAX_FULL_CAPTURE_BYTES, false);
            let eff_start = start_idx.saturating_add(dropped_top).min(end_excl);
            let has_more = eff_start > 0;
            return Ok(PanePreview {
                pane_id: pane_id.clone(),
                lines: limit,
                text,
                in_mode,
                dead,
                total_lines,
                start_line: eff_start,
                has_more,
                next_before_line: has_more.then_some(eff_start),
                truncated: byte_truncated,
                pane_width: pane_width_opt,
                pane_height: pane_height_opt,
                can_resize,
            });
        }

        let (limit, max_bytes) = if req.all {
            let lim = if req.lines == 0 {
                MAX_FULL_CAPTURE_LINES
            } else {
                req.lines.clamp(MIN_CAPTURE_LINES, MAX_FULL_CAPTURE_LINES)
            };
            (lim, MAX_FULL_CAPTURE_BYTES)
        } else {
            let lim = req.lines.clamp(MIN_CAPTURE_LINES, MAX_FULL_CAPTURE_LINES);
            let bytes = if lim > MAX_CAPTURE_LINES {
                MAX_FULL_CAPTURE_BYTES
            } else {
                MAX_CAPTURE_BYTES
            };
            (lim, bytes)
        };

        let (start_idx, start_arg) = if total_lines <= limit {
            (0usize, "-".to_string())
        } else {
            let s_idx = total_lines.saturating_sub(limit);
            let tmux_start = (s_idx as isize) - (history_size as isize);
            (s_idx, tmux_start.to_string())
        };

        let raw = self.run(
            &[
                "capture-pane",
                "-p",
                "-t",
                pane_id.as_str(),
                "-S",
                &start_arg,
            ],
            None,
        )?;
        let (text, dropped_top, byte_truncated) = cap_page_bytes(&raw, limit, max_bytes, true);
        let eff_start = start_idx.saturating_add(dropped_top).min(total_lines);
        let has_more = eff_start > 0;
        let truncated = byte_truncated || (req.all && has_more);
        Ok(PanePreview {
            pane_id: pane_id.clone(),
            lines: limit,
            text,
            in_mode,
            dead,
            total_lines,
            start_line: eff_start,
            has_more,
            next_before_line: has_more.then_some(eff_start),
            truncated,
            pane_width: pane_width_opt,
            pane_height: pane_height_opt,
            can_resize,
        })
    }

    /// Fetch pane preview together with `in_mode` and `dead` flags.
    pub fn preview_pane(&self, pane_id: &PaneId, lines: usize) -> Result<PanePreview, TmuxError> {
        self.capture_pane(pane_id, &CaptureRequest::tail(lines))
    }
}

/// Pure classifier combining `list-panes` rows with `ps -eo pid=,ppid=,args=` output.
pub fn classify_panes(panes: &[PaneInfo], ps_output: &str) -> Vec<DiscoveredPane> {
    classify_panes_with(panes, ps_output, DiscoverOptions::default())
}

/// Pure classifier combining `list-panes` rows with `ps -eo pid=,ppid=,args=` output under `opts`.
pub fn classify_panes_with(
    panes: &[PaneInfo],
    ps_output: &str,
    opts: DiscoverOptions,
) -> Vec<DiscoveredPane> {
    classify_panes_with_git_lookup(panes, ps_output, opts, true)
}

/// Pure classifier combining `list-panes` rows with `ps` output, optionally skipping local `.git` traversal
/// (e.g. for remote SSH panes where paths belong to a remote filesystem).
pub fn classify_panes_with_git_lookup(
    panes: &[PaneInfo],
    ps_output: &str,
    opts: DiscoverOptions,
    resolve_local_git: bool,
) -> Vec<DiscoveredPane> {
    classify_panes_with_custom(panes, ps_output, opts, resolve_local_git, &[])
}

/// Process-tree ownership & hook ancestry snapshot inside one tmux pane.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HookPaneProcessContext {
    pub owner_agent: Option<AgentKind>,
    pub owner_custom_agent: Option<String>,
    pub owner_pid: Option<u32>,
    pub hook_is_descendant_of_pane: bool,
    pub hook_agent_pid: Option<u32>,
    pub hook_is_non_interactive_subcli: bool,
}

fn is_non_interactive_subcli(args: &str) -> bool {
    let words = unquote_shell_words(args);
    let Some(agent) = classify_cmdline(args) else {
        return false;
    };
    let first_base = words
        .first()
        .and_then(|s| s.rsplit('/').next())
        .unwrap_or("");
    let skip_first = if first_base.eq_ignore_ascii_case("node") {
        2
    } else {
        1
    };
    let rest = words.get(skip_first..).unwrap_or(&[]);
    match agent {
        AgentKind::Codex => {
            let mut expect_val = false;
            for tok in rest {
                if tok == "--" {
                    break;
                }
                if expect_val {
                    expect_val = false;
                    continue;
                }
                if matches!(
                    tok.as_str(),
                    "-m" | "--model"
                        | "-c"
                        | "--config"
                        | "-C"
                        | "--cd"
                        | "-p"
                        | "--profile"
                        | "-s"
                        | "--sandbox"
                        | "-a"
                        | "--ask-for-approval"
                        | "--add-dir"
                        | "--image"
                ) {
                    expect_val = true;
                    continue;
                }
                if tok.starts_with('-') {
                    continue;
                }
                return tok == "exec";
            }
            false
        }
        AgentKind::Claude => {
            for tok in rest {
                if tok == "--" {
                    break;
                }
                if tok == "-p" || tok == "--print" {
                    return true;
                }
            }
            false
        }
        _ => false,
    }
}

/// Pure `ps` inspector correlating a pane's shallow owner CLI with `hook_ppid` ancestry.
pub fn inspect_hook_pane_process_from_ps(
    pane: &PaneInfo,
    hook_ppid: u32,
    ps_output: &str,
    custom_agents: &[CustomProcessMatcher],
) -> HookPaneProcessContext {
    let mut by_pid: HashMap<u32, String> = HashMap::new();
    let mut ppid_of: HashMap<u32, u32> = HashMap::new();
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();

    for line in ps_output.lines() {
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
        let rest = after_two_tokens(trimmed);
        by_pid.insert(pid, rest.to_string());
        ppid_of.insert(pid, ppid);
        children.entry(ppid).or_default().push(pid);
    }

    let mut ctx = HookPaneProcessContext::default();
    if let Some(det) = detect_pane_agent(pane, &by_pid, &children, custom_agents) {
        if !det.suspended_waiter && det.pid.is_some() {
            ctx.owner_agent = Some(det.agent);
            ctx.owner_custom_agent = det.custom_agent;
            ctx.owner_pid = det.pid;
        }
    }

    let mut cur = hook_ppid;
    let mut visited = Vec::with_capacity(24);
    for _ in 0..24 {
        if cur <= 1 || visited.contains(&cur) {
            break;
        }
        visited.push(cur);
        if pane.pane_pid > 0 && cur == pane.pane_pid {
            ctx.hook_is_descendant_of_pane = true;
        }
        if ctx.hook_agent_pid.is_none() {
            if let Some(args) = by_pid.get(&cur) {
                if !is_starfane_waiter_cmdline(args) {
                    let is_builtin = classify_cmdline(args).is_some();
                    let is_custom = !is_builtin
                        && !custom_agents.is_empty()
                        && classify_custom_words(&unquote_shell_words(args), custom_agents)
                            .is_some();
                    if is_builtin || is_custom {
                        ctx.hook_agent_pid = Some(cur);
                        ctx.hook_is_non_interactive_subcli = is_non_interactive_subcli(args);
                    }
                }
            }
        }
        let Some(&next) = ppid_of.get(&cur) else {
            break;
        };
        cur = next;
    }

    ctx
}

/// Inspect local OS process ownership and hook ancestry for one live tmux pane.
pub fn inspect_hook_pane_process(
    pane: &PaneInfo,
    hook_ppid: u32,
    custom_agents: &[CustomProcessMatcher],
) -> HookPaneProcessContext {
    let Ok(out) = std::process::Command::new("ps")
        .args(["-eo", "pid=,ppid=,args="])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
    else {
        return HookPaneProcessContext::default();
    };
    if !out.status.success() {
        return HookPaneProcessContext::default();
    }
    let ps_output = String::from_utf8_lossy(&out.stdout);
    inspect_hook_pane_process_from_ps(pane, hook_ppid, &ps_output, custom_agents)
}

/// Pure classifier combining `list-panes` rows with `ps` output and declarative custom CLI matchers.
pub fn classify_panes_with_custom(
    panes: &[PaneInfo],
    ps_output: &str,
    opts: DiscoverOptions,
    resolve_local_git: bool,
    custom_agents: &[CustomProcessMatcher],
) -> Vec<DiscoveredPane> {
    let mut by_pid: HashMap<u32, String> = HashMap::new();
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();

    for line in ps_output.lines() {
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
        // Reconstruct remaining args slice preserving original spacing after the 2nd token.
        let rest = after_two_tokens(trimmed);
        by_pid.insert(pid, rest.to_string());
        children.entry(ppid).or_default().push(pid);
    }

    let mut out = Vec::new();
    for pane in panes {
        let tmux_target = format!(
            "{}:{}.{}",
            pane.session_name, pane.window_index, pane.pane_index
        );
        if let Some(det) = detect_pane_agent(pane, &by_pid, &children, custom_agents) {
            let git_root = if resolve_local_git && !pane.current_path.is_empty() {
                find_git_root(Path::new(&pane.current_path))
            } else {
                None
            };
            let subtree_pids = if pane.pane_pid > 0 {
                collect_subtree_pids(pane.pane_pid, &children, 4)
            } else {
                Vec::new()
            };
            out.push(DiscoveredPane {
                pane_id: pane.pane_id.clone(),
                tmux_target,
                tmux_label: pane.tmux_label(),
                agent: det.agent,
                custom_agent: det.custom_agent,
                cwd: pane.current_path.clone(),
                git_root,
                model: det.model,
                effort: det.effort,
                agent_pid: det.pid,
                subtree_pids,
                codex_resume_id: det.codex_resume_id,
                suspended_waiter: det.suspended_waiter,
                pane_in_mode: pane.in_mode,
                pane_dead: pane.dead,
                pane_current_command: pane.current_command.clone(),
                history_size: pane.history_size,
                cursor_x: pane.cursor_x,
                cursor_y: pane.cursor_y,
            });
        } else if opts.include_shell_panes
            && !pane.dead
            && !subtree_has_starfane_waiter(pane.pane_pid, &by_pid, &children)
        {
            let cmd = pane.current_command.trim();
            let model = (!cmd.is_empty()).then(|| cmd.to_string());
            let git_root = if resolve_local_git && !pane.current_path.is_empty() {
                find_git_root(Path::new(&pane.current_path))
            } else {
                None
            };
            let subtree_pids = if pane.pane_pid > 0 {
                collect_subtree_pids(pane.pane_pid, &children, 4)
            } else {
                Vec::new()
            };
            out.push(DiscoveredPane {
                pane_id: pane.pane_id.clone(),
                tmux_target,
                tmux_label: pane.tmux_label(),
                agent: AgentKind::Shell,
                custom_agent: None,
                cwd: pane.current_path.clone(),
                git_root,
                model,
                effort: None,
                agent_pid: (pane.pane_pid > 0).then_some(pane.pane_pid),
                subtree_pids,
                codex_resume_id: None,
                suspended_waiter: false,
                pane_in_mode: pane.in_mode,
                pane_dead: pane.dead,
                pane_current_command: pane.current_command.clone(),
                history_size: pane.history_size,
                cursor_x: pane.cursor_x,
                cursor_y: pane.cursor_y,
            });
        }
    }
    out
}

fn collect_subtree_pids(
    root: u32,
    children: &HashMap<u32, Vec<u32>>,
    max_depth: usize,
) -> Vec<u32> {
    let mut out = Vec::new();
    let mut q = VecDeque::new();
    q.push_back((root, 0));
    while let Some((pid, depth)) = q.pop_front() {
        out.push(pid);
        if depth < max_depth {
            if let Some(kids) = children.get(&pid) {
                for &k in kids {
                    q.push_back((k, depth + 1));
                }
            }
        }
    }
    out
}

fn after_two_tokens(s: &str) -> &str {
    let mut idx = 0;
    let bytes = s.as_bytes();
    for _ in 0..2 {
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

struct DetectedAgent {
    agent: AgentKind,
    custom_agent: Option<String>,
    model: Option<String>,
    effort: Option<String>,
    pid: Option<u32>,
    codex_resume_id: Option<String>,
    suspended_waiter: bool,
}

fn is_starfane_waiter_cmdline(args: &str) -> bool {
    args.contains("[starfane]") && args.contains("_sf_key")
}

fn subtree_has_starfane_waiter(
    root: u32,
    by_pid: &HashMap<u32, String>,
    children: &HashMap<u32, Vec<u32>>,
) -> bool {
    if root == 0 {
        return false;
    }
    for pid in collect_subtree_pids(root, children, 2) {
        if by_pid
            .get(&pid)
            .is_some_and(|a| is_starfane_waiter_cmdline(a))
        {
            return true;
        }
    }
    false
}

fn unquote_shell_words(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_word = false;
    let mut chars = s.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\'' => {
                in_word = true;
                for c in chars.by_ref() {
                    if c == '\'' {
                        break;
                    }
                    cur.push(c);
                }
            }
            '"' => {
                in_word = true;
                while let Some(c) = chars.next() {
                    if c == '"' {
                        break;
                    }
                    if c == '\\' {
                        if let Some(esc) = chars.next() {
                            cur.push(esc);
                        }
                    } else {
                        cur.push(c);
                    }
                }
            }
            '\\' => {
                in_word = true;
                if let Some(esc) = chars.next() {
                    cur.push(esc);
                }
            }
            c if c.is_ascii_whitespace() => {
                if in_word {
                    out.push(std::mem::take(&mut cur));
                    in_word = false;
                }
            }
            c => {
                in_word = true;
                cur.push(c);
            }
        }
    }
    if in_word {
        out.push(cur);
    }
    out
}

fn parse_suspend_waiter_cmdline(
    args: &str,
    pid: u32,
    custom_agents: &[CustomProcessMatcher],
) -> Option<DetectedAgent> {
    if !is_starfane_waiter_cmdline(args) {
        return None;
    }
    let (_, after_exec) = args.split_once("*) exec ")?;
    let (exec_body, _) = after_exec.split_once(";;")?;
    let words = unquote_shell_words(exec_body.trim());
    if words.is_empty() {
        return None;
    }
    let normalized = words.join(" ");
    if let Some(agent) = classify_cmdline(&normalized) {
        let model = extract_model_flag(&normalized);
        let effort = extract_effort_flag(agent, &normalized);
        let codex_resume_id = extract_cli_resume_id(agent, &normalized);
        return Some(DetectedAgent {
            agent,
            custom_agent: None,
            model,
            effort,
            pid: Some(pid),
            codex_resume_id,
            suspended_waiter: true,
        });
    }
    let matcher = classify_custom_words(&words, custom_agents)?;
    Some(build_custom_detected(matcher, &words, Some(pid), true))
}

fn detect_pane_agent(
    pane: &PaneInfo,
    by_pid: &HashMap<u32, String>,
    children: &HashMap<u32, Vec<u32>>,
    custom_agents: &[CustomProcessMatcher],
) -> Option<DetectedAgent> {
    // BFS over pane_pid and descendants up to depth 3 so shells wrapping agent CLIs are detected,
    // while avoiding deep grandchildren such as `starfane mcp --agent agy`.
    let mut queue: VecDeque<(u32, usize)> = VecDeque::new();
    queue.push_back((pane.pane_pid, 0));

    while let Some((pid, depth)) = queue.pop_front() {
        if let Some(args) = by_pid.get(&pid) {
            if let Some(waiter_det) = parse_suspend_waiter_cmdline(args, pid, custom_agents) {
                return Some(waiter_det);
            }
            if let Some(agent) = classify_cmdline(args) {
                let model = extract_model_flag(args);
                let effort = extract_effort_flag(agent, args);
                let codex_resume_id = extract_cli_resume_id(agent, args);
                return Some(DetectedAgent {
                    agent,
                    custom_agent: None,
                    model,
                    effort,
                    pid: Some(pid),
                    codex_resume_id,
                    suspended_waiter: false,
                });
            }
            if !custom_agents.is_empty() {
                let words = unquote_shell_words(args);
                if let Some(matcher) = classify_custom_words(&words, custom_agents) {
                    return Some(build_custom_detected(matcher, &words, Some(pid), false));
                }
            }
        }
        if depth < 3 {
            if let Some(kids) = children.get(&pid) {
                for &k in kids {
                    queue.push_back((k, depth + 1));
                }
            }
        }
    }

    // Fallback: inspect `pane_current_command` directly (covers versioned Claude binaries like `2.1.299`
    // and Zellij panes whose `current_command` carries the full command line).
    let cmd = pane.current_command.trim();
    if let Some(agent) = classify_cmdline(cmd) {
        let model = extract_model_flag(cmd);
        let effort = extract_effort_flag(agent, cmd);
        let codex_resume_id = extract_cli_resume_id(agent, cmd);
        return Some(DetectedAgent {
            agent,
            custom_agent: None,
            model,
            effort,
            pid: None,
            codex_resume_id,
            suspended_waiter: false,
        });
    }
    if let Some(agent) = classify_command_name(cmd) {
        return Some(DetectedAgent {
            agent,
            custom_agent: None,
            model: None,
            effort: None,
            pid: None,
            codex_resume_id: None,
            suspended_waiter: false,
        });
    }
    if looks_like_claude_version(cmd) {
        return Some(DetectedAgent {
            agent: AgentKind::Claude,
            custom_agent: None,
            model: None,
            effort: None,
            pid: None,
            codex_resume_id: None,
            suspended_waiter: false,
        });
    }
    if !custom_agents.is_empty() {
        let words = unquote_shell_words(cmd);
        if let Some(matcher) = classify_custom_words(&words, custom_agents) {
            return Some(build_custom_detected(matcher, &words, None, false));
        }
    }
    None
}

fn classify_custom_words<'a>(
    words: &[String],
    custom_agents: &'a [CustomProcessMatcher],
) -> Option<&'a CustomProcessMatcher> {
    let first = words.first()?.as_str();
    let base = first
        .rsplit('/')
        .next()
        .unwrap_or(first)
        .to_ascii_lowercase();
    if base == "starfane" || base == "baton" {
        return None;
    }
    for m in custom_agents {
        if m.process_names
            .iter()
            .any(|p| p.trim().eq_ignore_ascii_case(&base))
        {
            return Some(m);
        }
    }
    // Python / Node wrapper scripts (e.g. `/usr/bin/python3 /opt/homebrew/bin/aider --model ...`)
    if matches!(
        base.as_str(),
        "node" | "python" | "python3" | "bun" | "deno"
    ) {
        for arg in words.iter().skip(1) {
            if arg.starts_with('-') {
                continue;
            }
            let sbase = arg
                .rsplit('/')
                .next()
                .unwrap_or(arg.as_str())
                .trim_end_matches(".js")
                .trim_end_matches(".mjs")
                .trim_end_matches(".py")
                .to_ascii_lowercase();
            for m in custom_agents {
                if m.process_names
                    .iter()
                    .any(|p| p.trim().eq_ignore_ascii_case(&sbase))
                {
                    return Some(m);
                }
            }
            break;
        }
    }
    None
}

fn extract_custom_flag_from_words(words: &[String], flag: &str) -> Option<String> {
    let f = flag.trim().trim_end_matches('=');
    if f.is_empty() {
        return None;
    }
    let eq_prefix = format!("{f}=");
    let mut i = 1;
    while i < words.len() {
        let tok = words[i].as_str();
        if let Some(val) = tok.strip_prefix(&eq_prefix) {
            let v = val.trim();
            if !v.is_empty() && !v.starts_with('-') && !v.chars().any(char::is_control) {
                return Some(v.to_string());
            }
        } else if tok == f {
            if let Some(next) = words.get(i + 1) {
                let v = next.trim();
                if !v.is_empty() && !v.starts_with('-') && !v.chars().any(char::is_control) {
                    return Some(v.to_string());
                }
            }
        }
        i += 1;
    }
    None
}

fn build_custom_detected(
    matcher: &CustomProcessMatcher,
    words: &[String],
    pid: Option<u32>,
    suspended_waiter: bool,
) -> DetectedAgent {
    let joined = words.join(" ");
    let model = matcher
        .model_flag
        .as_deref()
        .and_then(|f| extract_custom_flag_from_words(words, f))
        .or_else(|| extract_model_flag(&joined));
    let effort = matcher
        .effort_flag
        .as_deref()
        .and_then(|f| extract_custom_flag_from_words(words, f))
        .map(|s| s.to_ascii_lowercase());
    let codex_resume_id = matcher
        .resume_flag
        .as_deref()
        .and_then(|f| extract_custom_flag_from_words(words, f))
        .filter(|v| v.chars().count() <= 128 && !v.chars().any(char::is_whitespace));
    DetectedAgent {
        agent: AgentKind::Claude,
        custom_agent: Some(matcher.id.clone()),
        model,
        effort,
        pid,
        codex_resume_id,
        suspended_waiter,
    }
}

fn is_valid_cli_resume_id(cand: &str) -> bool {
    cand.len() >= 16
        && !cand.starts_with('-')
        && cand
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn extract_cli_resume_id(agent: AgentKind, args: &str) -> Option<String> {
    if agent.is_shell() {
        return None;
    }
    let tokens: Vec<&str> = args.split_whitespace().collect();
    for (idx, &raw_tok) in tokens.iter().enumerate() {
        let tok = raw_tok.trim_matches(['"', '\'']);
        if let Some(eq_val) = tok
            .strip_prefix("--resume=")
            .or_else(|| tok.strip_prefix("--session-id="))
        {
            let cand = eq_val.trim_matches(['"', '\'']);
            if is_valid_cli_resume_id(cand) {
                return Some(cand.to_string());
            }
        }
        if matches!(tok, "--resume" | "-r" | "--session-id") {
            if let Some(next) = tokens.get(idx + 1) {
                let cand = next.trim_matches(['"', '\'']);
                if is_valid_cli_resume_id(cand) {
                    return Some(cand.to_string());
                }
            }
        }
        if agent == AgentKind::Codex && tok == "resume" {
            let mut j = idx + 1;
            while j < tokens.len() {
                let t = tokens[j].trim_matches(['"', '\'']);
                if matches!(
                    t,
                    "-m" | "--model" | "-c" | "--config" | "-C" | "--cd" | "-p" | "--profile"
                ) {
                    j += 2;
                    continue;
                }
                if t.starts_with('-') {
                    j += 1;
                    continue;
                }
                if is_valid_cli_resume_id(t) {
                    return Some(t.to_string());
                }
                break;
            }
        }
    }
    None
}

fn classify_command_name(cmd: &str) -> Option<AgentKind> {
    let base = cmd.rsplit('/').next().unwrap_or(cmd).to_ascii_lowercase();
    match base.as_str() {
        "claude" => Some(AgentKind::Claude),
        "codex" => Some(AgentKind::Codex),
        "agy" => Some(AgentKind::Agy),
        "dsh" => Some(AgentKind::Dsh),
        _ => None,
    }
}

/// True for Claude Code native versioned binary names like `"2.1.299"`.
fn looks_like_claude_version(cmd: &str) -> bool {
    let parts: Vec<&str> = cmd.split('.').collect();
    parts.len() == 3
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
}

fn classify_cmdline(args: &str) -> Option<AgentKind> {
    let tokens: Vec<&str> = args.split_whitespace().collect();
    let first = *tokens.first()?;
    let base = first.rsplit('/').next().unwrap_or(first);

    if base.eq_ignore_ascii_case("starfane") && tokens.get(1).copied() == Some("dsh-session") {
        return Some(AgentKind::Dsh);
    }

    // Ignore starfane itself (and leftover baton MCP children during transition).
    if base.eq_ignore_ascii_case("starfane") || base.eq_ignore_ascii_case("baton") {
        return None;
    }

    if let Some(agent) = classify_command_name(base) {
        // Skip Codex background app-server / exec-server helpers if they ever appear.
        if agent == AgentKind::Codex
            && tokens
                .get(1)
                .is_some_and(|sub| matches!(*sub, "app-server" | "exec-server" | "mcp"))
        {
            return None;
        }
        return Some(agent);
    }

    if looks_like_claude_version(base) && first.contains("claude") {
        return Some(AgentKind::Claude);
    }

    // Node wrapper form: `node .../codex.js` or `node .../claude/cli.js`.
    if base.eq_ignore_ascii_case("node") {
        if let Some(script) = tokens.get(1) {
            let sbase = script
                .rsplit('/')
                .next()
                .unwrap_or(script)
                .to_ascii_lowercase();
            if sbase == "codex.js" || sbase == "codex" || script.contains("@openai/codex") {
                return Some(AgentKind::Codex);
            }
            if sbase == "claude.js" || script.contains("@anthropic-ai/claude-code") {
                return Some(AgentKind::Claude);
            }
            if sbase.starts_with("dsh-bridge") && sbase.ends_with(".mjs") {
                return Some(AgentKind::Dsh);
            }
        }
    }

    None
}

fn extract_model_flag(args: &str) -> Option<String> {
    let tokens: Vec<&str> = args.split_whitespace().collect();
    let mut i = 1;
    while i < tokens.len() {
        let tok = tokens[i];
        if let Some(val) = tok
            .strip_prefix("--model=")
            .or_else(|| tok.strip_prefix("-m="))
        {
            let v = val.trim_matches(['"', '\'']);
            if !v.is_empty() {
                return Some(v.to_string());
            }
        } else if matches!(tok, "--model" | "-m") {
            if let Some(next) = tokens.get(i + 1) {
                let v = next.trim_matches(['"', '\'']);
                if !v.is_empty() && !v.starts_with('-') {
                    return Some(v.to_string());
                }
            }
        }
        i += 1;
    }
    None
}

fn extract_effort_flag(agent: AgentKind, args: &str) -> Option<String> {
    let tokens: Vec<&str> = args.split_whitespace().collect();
    let mut i = 1;
    while i < tokens.len() {
        let tok = tokens[i];
        match agent {
            AgentKind::Claude | AgentKind::Agy | AgentKind::Dsh => {
                if let Some(val) = tok.strip_prefix("--effort=") {
                    let v = val.trim_matches(['"', '\'']).trim();
                    if !v.is_empty() {
                        return Some(v.to_ascii_lowercase());
                    }
                } else if tok == "--effort" {
                    if let Some(next) = tokens.get(i + 1) {
                        let v = next.trim_matches(['"', '\'']).trim();
                        if !v.is_empty() && !v.starts_with('-') {
                            return Some(v.to_ascii_lowercase());
                        }
                    }
                }
            }
            AgentKind::Codex => {
                if let Some(kv) = tok
                    .strip_prefix("-c=")
                    .or_else(|| tok.strip_prefix("--config="))
                {
                    if let Some(v) = kv.strip_prefix("model_reasoning_effort=") {
                        let clean = v.trim_matches(['"', '\'']).trim();
                        if !clean.is_empty() {
                            return Some(clean.to_ascii_lowercase());
                        }
                    }
                } else if matches!(tok, "-c" | "--config") {
                    if let Some(next) = tokens.get(i + 1) {
                        if let Some(v) = next.strip_prefix("model_reasoning_effort=") {
                            let clean = v.trim_matches(['"', '\'']).trim();
                            if !clean.is_empty() {
                                return Some(clean.to_ascii_lowercase());
                            }
                        }
                    }
                }
            }
            AgentKind::Shell => {}
        }
        i += 1;
    }
    None
}

/// Fast filesystem walk for `.git` (works for both normal repos and worktrees without spawning `git`).
fn find_git_root(dir: &Path) -> Option<String> {
    if !dir.is_absolute() || !dir.exists() {
        return None;
    }
    let mut cur = Some(dir);
    while let Some(p) = cur {
        if p.join(".git").exists() {
            return Some(p.to_string_lossy().into_owned());
        }
        cur = p.parent();
    }
    None
}

/// Split batched `capture-pane ... ; display-message -p <marker>` stdout into per-pane segments.
pub(crate) fn split_batch_capture(raw: &str, marker: &str) -> Vec<String> {
    let mut segments = Vec::new();
    let mut current: Vec<&str> = Vec::new();
    for line in raw.lines() {
        if line == marker {
            segments.push(current.join("\n"));
            current.clear();
        } else {
            current.push(line);
        }
    }
    segments
}

/// Cap captured output to at most `max_lines` newest lines and `max_bytes`, returning
/// `(text, dropped_leading_lines, truncated_by_bytes)`.
pub fn cap_page_bytes(
    raw: &str,
    max_lines: usize,
    max_bytes: usize,
    trim_trailing_blanks: bool,
) -> (String, usize, bool) {
    let mut lines: Vec<&str> = raw.lines().collect();
    if trim_trailing_blanks {
        while lines.last().is_some_and(|l| l.trim().is_empty()) {
            lines.pop();
        }
    }
    let mut dropped_top = 0usize;
    if lines.len() > max_lines {
        let drop_n = lines.len() - max_lines;
        lines.drain(0..drop_n);
        dropped_top += drop_n;
    }
    let joined = lines.join("\n");
    if joined.len() <= max_bytes {
        return (joined, dropped_top, false);
    }
    let mut start = joined.len() - max_bytes;
    while start < joined.len() && !joined.is_char_boundary(start) {
        start += 1;
    }
    // Prefer snapping to the next newline boundary when possible so pagination stays line-aligned.
    if let Some(nl) = joined[start..].find('\n') {
        if start + nl + 1 < joined.len() {
            let cut = start + nl + 1;
            let extra_dropped = joined[..cut].bytes().filter(|&b| b == b'\n').count();
            return (joined[cut..].to_string(), dropped_top + extra_dropped, true);
        }
    }
    let extra_dropped = joined[..start].bytes().filter(|&b| b == b'\n').count();
    (
        joined[start..].to_string(),
        dropped_top + extra_dropped,
        true,
    )
}

/// Strip trailing empty lines, keep at most `max_lines` newest lines, and cap UTF-8 byte length at `max_bytes`.
pub fn trim_and_cap_tail(raw: &str, max_lines: usize, max_bytes: usize) -> String {
    let mut lines: Vec<&str> = raw.lines().collect();
    while lines.last().is_some_and(|l| l.trim().is_empty()) {
        lines.pop();
    }
    if lines.len() > max_lines {
        let drop_n = lines.len() - max_lines;
        lines.drain(0..drop_n);
    }
    let joined = lines.join("\n");
    if joined.len() <= max_bytes {
        return joined;
    }
    let mut start = joined.len() - max_bytes;
    while start < joined.len() && !joined.is_char_boundary(start) {
        start += 1;
    }
    joined[start..].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_pane(
        id: &str,
        session: &str,
        win: u32,
        idx: u32,
        pid: u32,
        cmd: &str,
        path: &str,
    ) -> PaneInfo {
        PaneInfo {
            pane_id: PaneId::new(id),
            session_name: session.into(),
            window_id: format!("@{win}"),
            window_index: win,
            pane_index: idx,
            pane_pid: pid,
            current_command: cmd.into(),
            current_path: path.into(),
            pane_active: true,
            window_active: true,
            session_attached: 1,
            in_mode: false,
            dead: false,
            synchronized: false,
            alternate_on: false,
            cursor_x: 2,
            cursor_y: 10,
            window_name: format!("win{win}"),
            session_group: String::new(),
            history_size: 0,
            pane_height: 24,
        }
    }

    #[test]
    fn classifies_claude_version_codex_agy_and_skips_zsh_and_starfane() {
        let panes = vec![
            mk_pane("%9", "learning", 2, 1, 9797, "2.1.299", "/tmp"),
            mk_pane("%24", "teleop", 1, 0, 13391, "codex", "/tmp"),
            mk_pane("%41", "learning", 6, 0, 7922, "agy", "/tmp"),
            mk_pane("%6", "learning", 0, 0, 9403, "zsh", "/tmp"),
        ];
        let ps = "\
 9797  1 /bin/zsh
21677 9797 claude --model opus --allow-dangerously-skip-permissions
13391  1 /bin/zsh
24705 13391 /Users/demo/.nvm/bin/codex -m gpt-6.2-sol resume 01a1
 7922  1 -zsh
 8759 7922 agy --model=gemini-4-neon-high --dangerously-skip-permissions
98375 8759 /Users/demo/work/starfane/target/release/starfane mcp --agent agy
 9403  1 /bin/zsh
99000 9403 /Users/demo/work/starfane/target/release/starfane ls
";
        let found = classify_panes(&panes, ps);
        assert_eq!(found.len(), 3);

        assert_eq!(found[0].pane_id.as_str(), "%9");
        assert_eq!(found[0].tmux_target, "learning:2.1");
        assert_eq!(found[0].agent, AgentKind::Claude);
        assert_eq!(found[0].model.as_deref(), Some("opus"));

        assert_eq!(found[1].pane_id.as_str(), "%24");
        assert_eq!(found[1].tmux_target, "teleop:1.0");
        assert_eq!(found[1].agent, AgentKind::Codex);
        assert_eq!(found[1].model.as_deref(), Some("gpt-6.2-sol"));

        assert_eq!(found[2].pane_id.as_str(), "%41");
        assert_eq!(found[2].tmux_target, "learning:6.0");
        assert_eq!(found[2].agent, AgentKind::Agy);
        assert_eq!(found[2].model.as_deref(), Some("gemini-4-neon-high"));

        let with_shells = classify_panes_with(
            &panes,
            ps,
            DiscoverOptions {
                include_shell_panes: true,
            },
        );
        assert_eq!(with_shells.len(), 4);
        assert_eq!(with_shells[3].pane_id.as_str(), "%6");
        assert_eq!(with_shells[3].tmux_target, "learning:0.0");
        assert_eq!(with_shells[3].agent, AgentKind::Shell);
        assert_eq!(with_shells[3].model.as_deref(), Some("zsh"));
    }

    #[test]
    fn extracts_cli_resume_ids_across_codex_agy_and_claude() {
        assert_eq!(
            extract_cli_resume_id(
                AgentKind::Agy,
                "agy --resume c14115bb-a6cd-4f04-aa4d-88f06fc8259f --model gemini-4-carbon-high"
            )
            .as_deref(),
            Some("c14115bb-a6cd-4f04-aa4d-88f06fc8259f")
        );
        assert_eq!(
            extract_cli_resume_id(
                AgentKind::Claude,
                "claude --resume=caf24c63-6741-485f-93fd-9c64ea1e0e1a --dangerously-skip-permissions"
            )
            .as_deref(),
            Some("caf24c63-6741-485f-93fd-9c64ea1e0e1a")
        );
        assert_eq!(
            extract_cli_resume_id(
                AgentKind::Codex,
                "codex resume 01a1345f-9e02-7010-a51b-2e3dff9cdc24"
            )
            .as_deref(),
            Some("01a1345f-9e02-7010-a51b-2e3dff9cdc24")
        );
        assert_eq!(
            extract_cli_resume_id(
                AgentKind::Codex,
                "codex resume -m gpt-6.2-sol -c model_reasoning_effort=\"xhigh\" -C /tmp --dangerously-bypass-approvals-and-sandbox 01a18191-3525-7790-b3d3-36033faa913c"
            )
            .as_deref(),
            Some("01a18191-3525-7790-b3d3-36033faa913c")
        );
        assert!(extract_cli_resume_id(AgentKind::Codex, "codex resume 01a1").is_none());

        let waiter_cmd = "/bin/sh -lc printf '\\n[starfane] %s 会话已休眠 (ID: %s)\\n> ' 'AGY' '66fac8b3'; while IFS= read -r _sf_key; do case \"$_sf_key\" in s|S) exec \"${SHELL:-/bin/sh}\" -l ;; *) exec '/Users/wujie/.local/bin/agy' '--resume' '66fac8b3-93ac-4c7d-814c-b79bb0ec9c28' '--model' 'gemini-4-neon-high' '--effort' 'high' ;; esac; done";
        let waiter_det = parse_suspend_waiter_cmdline(waiter_cmd, 4242, &[]).unwrap();
        assert_eq!(waiter_det.agent, AgentKind::Agy);
        assert!(waiter_det.suspended_waiter);
        assert_eq!(
            waiter_det.codex_resume_id.as_deref(),
            Some("66fac8b3-93ac-4c7d-814c-b79bb0ec9c28")
        );
        assert_eq!(waiter_det.model.as_deref(), Some("gemini-4-neon-high"));
        assert_eq!(waiter_det.effort.as_deref(), Some("high"));
    }

    #[test]
    fn discovers_custom_cli_processes_wrappers_and_suspended_waiters() {
        let matchers = vec![
            CustomProcessMatcher {
                id: "opencode".into(),
                process_names: vec!["opencode".into()],
                model_flag: Some("--model".into()),
                effort_flag: None,
                resume_flag: Some("--session".into()),
            },
            CustomProcessMatcher {
                id: "aider".into(),
                process_names: vec!["aider".into()],
                model_flag: Some("--model".into()),
                effort_flag: Some("--reasoning-effort".into()),
                resume_flag: Some("--chat-history-file".into()),
            },
        ];

        let panes = vec![
            mk_pane("%51", "dev", 1, 0, 5001, "opencode", "/tmp"),
            mk_pane("%52", "dev", 2, 0, 5010, "python3", "/tmp"),
            mk_pane("%53", "dev", 3, 0, 5020, "sh", "/tmp"),
        ];
        let ps = "\
5001    1 /bin/zsh
5002 5001 /usr/local/bin/opencode --model=anthropic/claude-sonnet --session ses_live_88
5010    1 /bin/zsh
5011 5010 /opt/homebrew/bin/python3 /opt/homebrew/bin/aider --model deepseek/deepseek-chat --reasoning-effort high --chat-history-file .aider.session1.md
5020    1 /bin/sh -lc printf '\\n[starfane] %s 会话已休眠 (ID: %s)\\n> ' 'OpenCode' 'ses_wait_99'; while IFS= read -r _sf_key; do case \"$_sf_key\" in s|S) exec \"${SHELL:-/bin/sh}\" -l ;; *) exec 'opencode' '--session' 'ses_wait_99' '--model' 'gpt-5' ;; esac; done
";

        let found =
            classify_panes_with_custom(&panes, ps, DiscoverOptions::default(), false, &matchers);
        assert_eq!(found.len(), 3);

        assert_eq!(found[0].pane_id.as_str(), "%51");
        assert_eq!(found[0].custom_agent.as_deref(), Some("opencode"));
        assert_eq!(found[0].model.as_deref(), Some("anthropic/claude-sonnet"));
        assert_eq!(found[0].codex_resume_id.as_deref(), Some("ses_live_88"));
        assert!(!found[0].suspended_waiter);

        assert_eq!(found[1].pane_id.as_str(), "%52");
        assert_eq!(found[1].custom_agent.as_deref(), Some("aider"));
        assert_eq!(found[1].model.as_deref(), Some("deepseek/deepseek-chat"));
        assert_eq!(found[1].effort.as_deref(), Some("high"));
        assert_eq!(
            found[1].codex_resume_id.as_deref(),
            Some(".aider.session1.md")
        );

        assert_eq!(found[2].pane_id.as_str(), "%53");
        assert_eq!(found[2].custom_agent.as_deref(), Some("opencode"));
        assert!(found[2].suspended_waiter);
        assert_eq!(found[2].codex_resume_id.as_deref(), Some("ses_wait_99"));
        assert_eq!(found[2].model.as_deref(), Some("gpt-5"));
    }

    #[test]
    fn trims_trailing_blank_lines_and_caps_bytes() {
        assert_eq!(trim_and_cap_tail("a\nb\n\n  \n", 80, 100), "a\nb");
        assert_eq!(trim_and_cap_tail("1\n2\n3\n4\n5\n\n", 3, 100), "3\n4\n5");
        let big = "中".repeat(100_000); // 300,000 bytes > 256 KiB
        let capped = trim_and_cap_tail(&big, 80, MAX_CAPTURE_BYTES);
        assert!(capped.len() <= MAX_CAPTURE_BYTES);
        assert!(capped.len() > MAX_CAPTURE_BYTES - 16);
        assert!(capped.ends_with('中'));
    }

    #[test]
    fn inspects_hook_pane_process_ownership_nested_subcli_new_and_detached() {
        let pane_agy = mk_pane("%12", "learning", 6, 0, 1000, "agy", "/tmp/work");
        let pane_claude = mk_pane("%20", "work", 1, 0, 2000, "claude", "/tmp/work");
        let pane_waiter = mk_pane("%30", "work", 2, 0, 3000, "sh", "/tmp/work");
        let ps = "\
1000    1 /bin/zsh
1010 1000 /Users/wujie/.local/bin/agy --model gemini-4-neon-xhigh
1020 1010 /bin/zsh -lc codex exec --skip-git-repo-check -m gpt-6.2-sol 'review'
1021 1020 /Users/wujie/.nvm/bin/codex exec --skip-git-repo-check -m gpt-6.2-sol review
1022 1021 /Users/wujie/.local/bin/starfane emit --agent codex --event Stop
2000    1 /bin/zsh
2010 2000 claude --dangerously-skip-permissions
2020 2010 /bin/sh -c claude -p 'check bug'
2021 2020 claude -p check bug
2022 2021 /Users/wujie/.local/bin/starfane emit --agent claude --event Stop
2011 2010 /Users/wujie/.local/bin/starfane emit --agent claude --event SessionStart
3000    1 /bin/sh -lc printf '\\n[starfane] %s 会话已休眠 (ID: %s)\\n> ' 'AGY' 'abc12345'; while IFS= read -r _sf_key; do case \"$_sf_key\" in s|S) exec \"${SHELL:-/bin/sh}\" -l ;; *) exec 'agy' '--resume' 'abc12345' ;; esac; done
9000    1 /Users/wujie/.nvm/bin/codex app-server
9001 9000 /Users/wujie/.local/bin/starfane emit --agent codex --event SessionEnd
";

        // 1. Cross-agent `codex exec` under live `agy` owner on %12
        let cross = inspect_hook_pane_process_from_ps(&pane_agy, 1021, ps, &[]);
        assert_eq!(cross.owner_agent, Some(AgentKind::Agy));
        assert_eq!(cross.owner_pid, Some(1010));
        assert!(cross.hook_is_descendant_of_pane);
        assert_eq!(cross.hook_agent_pid, Some(1021));
        assert!(cross.hook_is_non_interactive_subcli);

        // 2. Same-agent nested `claude -p` under live `claude` owner on %20
        let nested = inspect_hook_pane_process_from_ps(&pane_claude, 2021, ps, &[]);
        assert_eq!(nested.owner_agent, Some(AgentKind::Claude));
        assert_eq!(nested.owner_pid, Some(2010));
        assert!(nested.hook_is_descendant_of_pane);
        assert_eq!(nested.hook_agent_pid, Some(2021));
        assert_ne!(nested.hook_agent_pid, nested.owner_pid);
        assert!(nested.hook_is_non_interactive_subcli);

        // 3. Same-process `/new` or SessionStart directly from live `claude` owner on %20
        let same_proc = inspect_hook_pane_process_from_ps(&pane_claude, 2010, ps, &[]);
        assert_eq!(same_proc.owner_agent, Some(AgentKind::Claude));
        assert_eq!(same_proc.owner_pid, Some(2010));
        assert!(same_proc.hook_is_descendant_of_pane);
        assert_eq!(same_proc.hook_agent_pid, Some(2010));
        assert!(!same_proc.hook_is_non_interactive_subcli);

        // 4. Detached `codex app-server` claiming stale $TMUX_PANE=%12
        let detached = inspect_hook_pane_process_from_ps(&pane_agy, 9000, ps, &[]);
        assert_eq!(detached.owner_agent, Some(AgentKind::Agy));
        assert!(!detached.hook_is_descendant_of_pane);
        assert!(detached.hook_agent_pid.is_none());

        // 5. Suspended waiter does NOT count as a live running owner
        let suspended = inspect_hook_pane_process_from_ps(&pane_waiter, 3000, ps, &[]);
        assert_eq!(suspended.owner_agent, None);
        assert_eq!(suspended.owner_pid, None);
        assert!(suspended.hook_is_descendant_of_pane);
    }
}
