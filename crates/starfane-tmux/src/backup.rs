//! Native tmux layout snapshot, rolling retention, non-destructive restore,
//! and optional `claude` / `codex` / `agy` session resume (active or suspended).

use crate::error::TmuxError;
use crate::model::{ClientInfo, PaneInfo, WindowInfo};
use crate::mux::TerminalMux;
use crate::{Tmux, ZellijMux};
use serde::{Deserialize, Serialize};
use starfane_proto::{AgentKind, Effort, PaneId};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::Duration;

pub const BACKUP_VERSION: u32 = 1;
const LATEST_FILE: &str = "latest.json";
const SNAPSHOT_PREFIX: &str = "snapshot-";
const SNAPSHOT_EXT: &str = ".json";
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Agent launch mode applied when restoring coding-agent panes from a backup snapshot.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RestoreMode {
    /// Preserve each saved pane's `suspended` flag (suspended -> waiter; active -> live CLI).
    #[default]
    Preserve,
    /// Restore all resumable coding-agent panes in suspended waiter mode (`respawn-pane -k`).
    Suspended,
    /// Restore all resumable coding-agent panes immediately as active interactive CLIs.
    Active,
}

impl RestoreMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            RestoreMode::Preserve => "preserve",
            RestoreMode::Suspended => "suspended",
            RestoreMode::Active => "active",
        }
    }
}

impl fmt::Display for RestoreMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for RestoreMode {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "preserve" => Ok(RestoreMode::Preserve),
            "suspended" => Ok(RestoreMode::Suspended),
            "active" => Ok(RestoreMode::Active),
            other => Err(format!(
                "invalid restore_mode {other:?}; expected preserve, suspended, or active"
            )),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TmuxBackupSnapshot {
    pub v: u32,
    pub created_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_session: Option<String>,
    #[serde(default)]
    pub sessions: Vec<SavedSession>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub zellij_sessions: Vec<SavedZellijSession>,
}

/// Optional per-pane metadata captured alongside a Zellij session layout snapshot.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedZellijPaneHint {
    pub pane_id: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<AgentKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(default)]
    pub suspended: bool,
}

/// Captured Zellij session layout (KDL) plus live pane/agent metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedZellijSession {
    pub name: String,
    pub layout_kdl: String,
    #[serde(default)]
    pub pane_count: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub panes: Vec<SavedZellijPaneHint>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedSession {
    pub name: String,
    #[serde(default)]
    pub active_window_index: u32,
    #[serde(default)]
    pub windows: Vec<SavedWindow>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedWindow {
    pub index: u32,
    pub name: String,
    #[serde(default)]
    pub layout: String,
    #[serde(default)]
    pub active: bool,
    #[serde(default)]
    pub panes: Vec<SavedPane>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedPane {
    pub index: u32,
    pub cwd: String,
    #[serde(default)]
    pub command: String,
    #[serde(default)]
    pub active: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<AgentKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(default)]
    pub suspended: bool,
}

/// Optional live coding-agent attribution attached to a pane when capturing a snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaneAgentHint {
    pub agent: AgentKind,
    pub resume_id: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub suspended: bool,
}

impl Default for PaneAgentHint {
    fn default() -> Self {
        PaneAgentHint {
            agent: AgentKind::Shell,
            resume_id: None,
            model: None,
            effort: None,
            suspended: false,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupSaveOutcome {
    pub saved: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skipped_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<PathBuf>,
    pub latest_path: PathBuf,
    pub session_count: usize,
    pub window_count: usize,
    pub pane_count: usize,
    pub resumable_agent_count: usize,
    #[serde(default)]
    pub suspended_agent_count: usize,
    #[serde(default)]
    pub active_agent_count: usize,
    #[serde(default)]
    pub non_resumable_agent_count: usize,
    #[serde(default)]
    pub zellij_session_count: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotSummary {
    pub file_name: String,
    pub path: PathBuf,
    pub created_ms: u64,
    pub session_count: usize,
    pub window_count: usize,
    pub pane_count: usize,
    pub resumable_agent_count: usize,
    #[serde(default)]
    pub suspended_agent_count: usize,
    #[serde(default)]
    pub active_agent_count: usize,
    #[serde(default)]
    pub non_resumable_agent_count: usize,
    #[serde(default)]
    pub zellij_session_count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreOptions {
    pub restore_agents: bool,
    pub restore_mode: RestoreMode,
    pub restore_bypass_permissions: bool,
    pub dry_run: bool,
    pub claude_bin: String,
    pub codex_bin: String,
    pub agy_bin: String,
    pub dsh_bin: String,
    pub starfane_bin: String,
}

impl Default for RestoreOptions {
    fn default() -> Self {
        RestoreOptions {
            restore_agents: true,
            restore_mode: RestoreMode::Preserve,
            restore_bypass_permissions: true,
            dry_run: false,
            claude_bin: "claude".into(),
            codex_bin: "codex".into(),
            agy_bin: "agy".into(),
            dsh_bin: "dsh".into(),
            starfane_bin: "starfane".into(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoreReport {
    pub dry_run: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot_path: Option<PathBuf>,
    #[serde(default)]
    pub restored_sessions: Vec<String>,
    #[serde(default)]
    pub skipped_sessions: Vec<String>,
    pub restored_windows: usize,
    pub restored_panes: usize,
    #[serde(default)]
    pub resumed_agents: Vec<ResumedAgentInfo>,
    #[serde(default)]
    pub warnings: Vec<String>,
    #[serde(default)]
    pub restored_zellij_sessions: Vec<String>,
    #[serde(default)]
    pub skipped_zellij_sessions: Vec<String>,
    #[serde(default)]
    pub zellij_warnings: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResumedAgentInfo {
    pub session_name: String,
    pub window_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pane_id: Option<String>,
    pub agent: AgentKind,
    pub resume_id: String,
    pub command: String,
    #[serde(default)]
    pub restored_suspended: bool,
}

impl Default for ResumedAgentInfo {
    fn default() -> Self {
        ResumedAgentInfo {
            session_name: String::new(),
            window_name: String::new(),
            pane_id: None,
            agent: AgentKind::Shell,
            resume_id: String::new(),
            command: String::new(),
            restored_suspended: false,
        }
    }
}

fn is_resumable_entry(agent: AgentKind, resume_id: Option<&str>) -> bool {
    agent.is_coding_agent() && resume_id.map(str::trim).is_some_and(validate_resume_id)
}

impl TmuxBackupSnapshot {
    /// True when layout, directories, active flags, Zellij layouts, and agent/resume metadata match `other`.
    pub fn same_topology(&self, other: &Self) -> bool {
        self.v == other.v
            && self.active_session == other.active_session
            && self.sessions == other.sessions
            && self.zellij_sessions == other.zellij_sessions
    }

    pub fn window_count(&self) -> usize {
        self.sessions.iter().map(|s| s.windows.len()).sum()
    }

    pub fn pane_count(&self) -> usize {
        self.sessions
            .iter()
            .flat_map(|s| s.windows.iter())
            .map(|w| w.panes.len())
            .sum()
    }

    fn coding_agent_entries(&self) -> impl Iterator<Item = (AgentKind, Option<&str>, bool)> {
        let tmux = self
            .sessions
            .iter()
            .flat_map(|s| s.windows.iter())
            .flat_map(|w| w.panes.iter())
            .filter_map(|p| {
                p.agent
                    .filter(|a| a.is_coding_agent())
                    .map(|a| (a, p.resume_id.as_deref(), p.suspended))
            });
        let zellij = self
            .zellij_sessions
            .iter()
            .flat_map(|s| s.panes.iter())
            .filter_map(|p| {
                p.agent
                    .filter(|a| a.is_coding_agent())
                    .map(|a| (a, p.resume_id.as_deref(), p.suspended))
            });
        tmux.chain(zellij)
    }

    /// Count of coding-agent panes (`Claude`, `Codex`, `Agy`) with a valid `resume_id`
    /// across both tmux and Zellij panes (`== active_agent_count() + suspended_agent_count()`).
    pub fn resumable_agent_count(&self) -> usize {
        self.coding_agent_entries()
            .filter(|&(a, rid, _)| is_resumable_entry(a, rid))
            .count()
    }

    /// Count of resumable coding-agent panes captured in a suspended state (`suspended == true`).
    pub fn suspended_agent_count(&self) -> usize {
        self.coding_agent_entries()
            .filter(|&(a, rid, susp)| is_resumable_entry(a, rid) && susp)
            .count()
    }

    /// Count of resumable coding-agent panes captured in an active state (`suspended == false`).
    pub fn active_agent_count(&self) -> usize {
        self.coding_agent_entries()
            .filter(|&(a, rid, susp)| is_resumable_entry(a, rid) && !susp)
            .count()
    }

    /// Count of coding-agent panes (`Claude`, `Codex`, `Agy`) without a valid `resume_id`.
    pub fn non_resumable_agent_count(&self) -> usize {
        self.coding_agent_entries()
            .filter(|&(a, rid, _)| !is_resumable_entry(a, rid))
            .count()
    }
}

/// Safe session/resume identifier check: non-empty ASCII `[A-Za-z0-9_-]`, max 128 bytes.
pub fn validate_resume_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// POSIX shell single-quote escaping (`'` -> `'\''`).
pub fn shell_single_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for ch in s.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

fn join_shell_quoted(argv: &[String]) -> String {
    argv.iter()
        .map(|arg| shell_single_quote(arg))
        .collect::<Vec<_>>()
        .join(" ")
}

fn is_fixed_effort_agy_model(model: &str) -> bool {
    let lower = model.trim().to_ascii_lowercase();
    lower.contains("orchestrator") || lower.ends_with("-fixed")
}

fn resolve_agy_model_id(model: &str, effort: Option<Effort>) -> String {
    let m = model.trim();
    if is_fixed_effort_agy_model(m) {
        return m.to_string();
    }
    let Some(e) = effort else {
        return m.to_string();
    };
    let lower = m.to_ascii_lowercase();
    let mut base = m;
    for suffix in ["-low", "-medium", "-high", "-xhigh", "-max"] {
        if lower.ends_with(suffix) && m.len() > suffix.len() {
            base = &m[..m.len() - suffix.len()];
            break;
        }
    }
    format!("{base}-{}", e.as_str())
}

/// Build an interactive CLI resume argv for `claude`, `codex`, or `agy`, validating `resume_id`.
pub fn build_resume_argv(
    agent: AgentKind,
    resume_id: &str,
    cwd: Option<&str>,
    model: Option<&str>,
    effort: Option<&str>,
    opts: &RestoreOptions,
) -> Option<Vec<String>> {
    if agent.is_shell() {
        return None;
    }
    let rid = resume_id.trim();
    if !validate_resume_id(rid) {
        return None;
    }
    let parsed_effort = effort
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(Effort::parse);

    let mut argv = Vec::new();
    match agent {
        AgentKind::Claude => {
            argv.push(non_empty_or(&opts.claude_bin, "claude"));
            argv.push("--resume".into());
            argv.push(rid.to_string());
            if let Some(m) = model.map(str::trim).filter(|s| !s.is_empty()) {
                argv.push("--model".into());
                argv.push(m.to_string());
            }
            if let Some(e) = parsed_effort {
                argv.push("--effort".into());
                argv.push(e.for_agent(AgentKind::Claude).to_string());
            }
            if opts.restore_bypass_permissions {
                argv.push("--dangerously-skip-permissions".into());
            }
        }
        AgentKind::Codex => {
            argv.push(non_empty_or(&opts.codex_bin, "codex"));
            argv.push("resume".into());
            if let Some(m) = model.map(str::trim).filter(|s| !s.is_empty()) {
                argv.push("-m".into());
                argv.push(m.to_string());
            }
            if let Some(e) = parsed_effort {
                let mapped = e.for_agent(AgentKind::Codex);
                argv.push("-c".into());
                argv.push(format!("model_reasoning_effort=\"{mapped}\""));
            }
            if let Some(dir) = cwd.map(str::trim).filter(|s| !s.is_empty()) {
                argv.push("-C".into());
                argv.push(dir.to_string());
            }
            if opts.restore_bypass_permissions {
                argv.push("--dangerously-bypass-approvals-and-sandbox".into());
            }
            argv.push(rid.to_string());
        }
        AgentKind::Agy => {
            argv.push(non_empty_or(&opts.agy_bin, "agy"));
            argv.push("--resume".into());
            argv.push(rid.to_string());
            let raw_model = model.map(str::trim).filter(|s| !s.is_empty());
            let fixed = raw_model.is_some_and(is_fixed_effort_agy_model);
            if let Some(m) = raw_model {
                argv.push("--model".into());
                argv.push(resolve_agy_model_id(m, parsed_effort));
            }
            if let Some(e) = parsed_effort {
                if !fixed {
                    argv.push("--effort".into());
                    argv.push(e.as_str().to_string());
                }
            }
            if opts.restore_bypass_permissions {
                argv.push("--dangerously-skip-permissions".into());
            }
        }
        AgentKind::Dsh => {
            argv.push(non_empty_or(&opts.starfane_bin, "starfane"));
            argv.push("dsh-session".into());
            argv.push("--resume".into());
            argv.push(rid.to_string());
            if let Some(dir) = cwd.map(str::trim).filter(|s| !s.is_empty()) {
                argv.push("--cwd".into());
                argv.push(dir.to_string());
            }
            if let Some(m) = model.map(str::trim).filter(|s| !s.is_empty()) {
                argv.push("--model".into());
                argv.push(m.to_string());
            }
            if let Some(e) = parsed_effort {
                argv.push("--effort".into());
                argv.push(e.for_agent(AgentKind::Dsh).to_string());
            }
            let dsh_b = opts.dsh_bin.trim();
            if !dsh_b.is_empty() && dsh_b != "dsh" {
                argv.push("--bin".into());
                argv.push(dsh_b.to_string());
            }
            if opts.restore_bypass_permissions {
                argv.push("--dangerously-skip-permissions".into());
            }
        }
        AgentKind::Shell => return None,
    }
    Some(argv)
}

/// Build a shell-quoted interactive CLI resume command for a saved pane, validating `resume_id`.
pub fn build_resume_command_for_pane(pane: &SavedPane, opts: &RestoreOptions) -> Option<String> {
    let agent = pane.agent?;
    let rid = pane.resume_id.as_deref()?;
    let cwd = (!pane.cwd.trim().is_empty()).then_some(pane.cwd.as_str());
    let argv = build_resume_argv(
        agent,
        rid,
        cwd,
        pane.model.as_deref(),
        pane.effort.as_deref(),
        opts,
    )?;
    Some(join_shell_quoted(&argv))
}

/// Build an interactive CLI resume command for `claude`, `codex`, or `agy`, validating `resume_id`.
pub fn build_resume_command(
    agent: AgentKind,
    resume_id: &str,
    opts: &RestoreOptions,
) -> Option<String> {
    let argv = build_resume_argv(agent, resume_id, None, None, None, opts)?;
    Some(join_shell_quoted(&argv))
}

/// Build a POSIX `/bin/sh -lc` waiter script used inside `tmux respawn-pane -k`.
/// Displays a compact suspended banner and blocks until `[Enter]` (wake original session via
/// `exec`) or `[s + Enter]` (drop to interactive login shell).
pub fn build_suspend_waiter_script(
    agent: AgentKind,
    resume_id: &str,
    resume_argv: &[String],
) -> String {
    let quoted_cmd = resume_argv
        .iter()
        .map(|arg| shell_single_quote(arg))
        .collect::<Vec<_>>()
        .join(" ");
    let short_id: String = resume_id.trim().chars().take(16).collect();
    let agent_label = match agent {
        AgentKind::Claude => "Claude",
        AgentKind::Codex => "Codex",
        AgentKind::Agy => "AGY",
        AgentKind::Dsh => "DSH",
        AgentKind::Shell => "Shell",
    };
    format!(
        "printf '\\n[starfane] %s 会话已休眠 (ID: %s) — 进程已释放\\n[Enter] 唤醒原会话 | [s + Enter] 进入 Shell\\n> ' {agent_q} {id_q}; \
while IFS= read -r _sf_key; do case \"$_sf_key\" in s|S) exec \"${{SHELL:-/bin/sh}}\" -l ;; *) exec {quoted_cmd} ;; esac; done",
        agent_q = shell_single_quote(agent_label),
        id_q = shell_single_quote(&short_id),
    )
}

fn non_empty_or(raw: &str, fallback: &str) -> String {
    let t = raw.trim();
    if t.is_empty() {
        fallback.to_string()
    } else {
        t.to_string()
    }
}

/// Construct a deterministic snapshot of live tmux sessions, windows, panes, and agent hints.
pub fn build_snapshot(
    windows: &[WindowInfo],
    panes: &[PaneInfo],
    clients: &[ClientInfo],
    agent_hints: &HashMap<PaneId, PaneAgentHint>,
    exclude_sessions: &[String],
    now_ms: u64,
) -> TmuxBackupSnapshot {
    let excluded: HashSet<&str> = exclude_sessions
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();

    let mut win_meta: HashMap<(&str, u32), &WindowInfo> = HashMap::new();
    for w in windows {
        if !excluded.contains(w.session_name.as_str()) {
            win_meta.insert((w.session_name.as_str(), w.window_index), w);
        }
    }

    let mut grouped: BTreeMap<String, BTreeMap<u32, Vec<&PaneInfo>>> = BTreeMap::new();
    for p in panes {
        if p.dead || excluded.contains(p.session_name.as_str()) {
            continue;
        }
        grouped
            .entry(p.session_name.clone())
            .or_default()
            .entry(p.window_index)
            .or_default()
            .push(p);
    }

    let mut sessions = Vec::with_capacity(grouped.len());
    for (sess_name, win_map) in grouped {
        let mut saved_windows = Vec::with_capacity(win_map.len());
        let mut active_window_index: Option<u32> = None;

        for (win_idx, mut pane_list) in win_map {
            pane_list.sort_by_key(|p| p.pane_index);
            let meta = win_meta.get(&(sess_name.as_str(), win_idx)).copied();
            let first = pane_list[0];
            let win_name = meta
                .map(|m| m.window_name.clone())
                .filter(|n| !n.is_empty())
                .unwrap_or_else(|| {
                    if first.window_name.is_empty() {
                        format!("win{win_idx}")
                    } else {
                        first.window_name.clone()
                    }
                });
            let win_layout = meta.map(|m| m.window_layout.clone()).unwrap_or_default();
            let win_active = meta
                .map(|m| m.window_active)
                .unwrap_or_else(|| pane_list.iter().any(|p| p.window_active));
            if win_active && active_window_index.is_none() {
                active_window_index = Some(win_idx);
            }

            let saved_panes = pane_list
                .into_iter()
                .map(|p| {
                    let hint = agent_hints.get(&p.pane_id);
                    let resume_id = hint
                        .and_then(|h| h.resume_id.as_deref())
                        .map(str::trim)
                        .filter(|id| validate_resume_id(id))
                        .map(str::to_string);
                    SavedPane {
                        index: p.pane_index,
                        cwd: p.current_path.clone(),
                        command: p.current_command.clone(),
                        active: p.pane_active,
                        agent: hint.map(|h| h.agent),
                        resume_id,
                        model: hint.and_then(|h| h.model.clone()),
                        effort: hint
                            .and_then(|h| h.effort.as_deref())
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string),
                        suspended: hint.is_some_and(|h| h.suspended),
                    }
                })
                .collect();

            saved_windows.push(SavedWindow {
                index: win_idx,
                name: win_name,
                layout: win_layout,
                active: win_active,
                panes: saved_panes,
            });
        }

        if saved_windows.is_empty() {
            continue;
        }
        let active_window_index = active_window_index.unwrap_or(saved_windows[0].index);
        sessions.push(SavedSession {
            name: sess_name,
            active_window_index,
            windows: saved_windows,
        });
    }

    let valid_names: HashSet<&str> = sessions.iter().map(|s| s.name.as_str()).collect();
    let active_session = clients
        .iter()
        .filter(|c| valid_names.contains(c.session_name.as_str()))
        .max_by_key(|c| c.activity_s)
        .map(|c| c.session_name.clone());

    TmuxBackupSnapshot {
        v: BACKUP_VERSION,
        created_ms: now_ms,
        active_session,
        sessions,
        zellij_sessions: Vec::new(),
    }
}

fn write_atomic_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension(format!(
        "tmp-{}-{}",
        std::process::id(),
        TMP_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    {
        #[cfg(unix)]
        let mut f = {
            use std::os::unix::fs::OpenOptionsExt;
            OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&tmp)?
        };
        #[cfg(not(unix))]
        let mut f = {
            let _ = &OpenOptions::new();
            fs::File::create(&tmp)?
        };
        f.write_all(bytes)?;
        f.sync_all()?;
    }
    fs::rename(&tmp, path)
}

fn unique_snapshot_path(dir: &Path, created_ms: u64) -> PathBuf {
    let primary = dir.join(format!("{SNAPSHOT_PREFIX}{created_ms}{SNAPSHOT_EXT}"));
    if !primary.exists() {
        return primary;
    }
    let mut seq = 1u32;
    loop {
        let cand = dir.join(format!("{SNAPSHOT_PREFIX}{created_ms}-{seq}{SNAPSHOT_EXT}"));
        if !cand.exists() {
            return cand;
        }
        seq += 1;
    }
}

fn summarize_snapshot(path: &Path, snap: &TmuxBackupSnapshot) -> SnapshotSummary {
    SnapshotSummary {
        file_name: path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default()
            .to_string(),
        path: path.to_path_buf(),
        created_ms: snap.created_ms,
        session_count: snap.sessions.len(),
        window_count: snap.window_count(),
        pane_count: snap.pane_count(),
        resumable_agent_count: snap.resumable_agent_count(),
        suspended_agent_count: snap.suspended_agent_count(),
        active_agent_count: snap.active_agent_count(),
        non_resumable_agent_count: snap.non_resumable_agent_count(),
        zellij_session_count: snap.zellij_sessions.len(),
    }
}

/// Save `snap` atomically into `dir`, updating `latest.json` and pruning old `snapshot-*.json` files.
/// Refuses to overwrite `latest.json` with an empty snapshot (`sessions.is_empty() && zellij_sessions.is_empty()`),
/// and skips identical topologies unless `force` is true.
pub fn save_snapshot_to_dir(
    dir: &Path,
    snap: &TmuxBackupSnapshot,
    max_snapshots: usize,
    force: bool,
) -> io::Result<BackupSaveOutcome> {
    let latest_path = dir.join(LATEST_FILE);
    let session_count = snap.sessions.len();
    let window_count = snap.window_count();
    let pane_count = snap.pane_count();
    let resumable_agent_count = snap.resumable_agent_count();
    let suspended_agent_count = snap.suspended_agent_count();
    let active_agent_count = snap.active_agent_count();
    let non_resumable_agent_count = snap.non_resumable_agent_count();
    let zellij_session_count = snap.zellij_sessions.len();

    let make_outcome =
        |saved: bool, skipped_reason: Option<String>, path: Option<PathBuf>| BackupSaveOutcome {
            saved,
            skipped_reason,
            path,
            latest_path: latest_path.clone(),
            session_count,
            window_count,
            pane_count,
            resumable_agent_count,
            suspended_agent_count,
            active_agent_count,
            non_resumable_agent_count,
            zellij_session_count,
        };

    if snap.sessions.is_empty() && snap.zellij_sessions.is_empty() {
        return Ok(make_outcome(false, Some("empty_tmux".to_string()), None));
    }

    if !force && latest_path.is_file() {
        if let Ok(prev) = load_snapshot_file(&latest_path) {
            if prev.same_topology(snap) {
                return Ok(make_outcome(false, Some("unchanged".to_string()), None));
            }
        }
    }

    fs::create_dir_all(dir)?;
    let bytes = serde_json::to_vec_pretty(snap)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let snap_path = unique_snapshot_path(dir, snap.created_ms);
    write_atomic_private(&snap_path, &bytes)?;
    write_atomic_private(&latest_path, &bytes)?;

    let keep = max_snapshots.max(1);
    let paths = list_snapshot_paths_for_prune(dir)?;
    for stale_path in paths.into_iter().skip(keep) {
        let _ = fs::remove_file(stale_path);
    }

    Ok(make_outcome(true, None, Some(snap_path)))
}

fn list_snapshot_paths_for_prune(dir: &Path) -> io::Result<Vec<PathBuf>> {
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut items: Vec<(u64, String, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name.starts_with(SNAPSHOT_PREFIX) || !name.ends_with(SNAPSHOT_EXT) {
            continue;
        }
        let stem = &name[SNAPSHOT_PREFIX.len()..name.len() - SNAPSHOT_EXT.len()];
        let ts_ms = stem
            .split('-')
            .next()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or_else(|| {
                entry
                    .metadata()
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_millis() as u64)
                    .unwrap_or(0)
            });
        items.push((ts_ms, name.to_string(), path));
    }
    items.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    Ok(items.into_iter().map(|(_, _, p)| p).collect())
}

pub fn load_snapshot_file(path: &Path) -> io::Result<TmuxBackupSnapshot> {
    let raw = fs::read_to_string(path)?;
    serde_json::from_str(&raw).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

pub fn load_latest_snapshot(dir: &Path) -> io::Result<Option<(PathBuf, TmuxBackupSnapshot)>> {
    let latest_path = dir.join(LATEST_FILE);
    match load_snapshot_file(&latest_path) {
        Ok(snap) => Ok(Some((latest_path, snap))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let mut listed = list_snapshots(dir)?;
            let Some(newest) = listed.drain(..).next() else {
                return Ok(None);
            };
            let snap = load_snapshot_file(&newest.path)?;
            Ok(Some((newest.path, snap)))
        }
        Err(e) => Err(e),
    }
}

pub fn list_snapshots(dir: &Path) -> io::Result<Vec<SnapshotSummary>> {
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut items = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name.starts_with(SNAPSHOT_PREFIX) || !name.ends_with(SNAPSHOT_EXT) {
            continue;
        }
        if let Ok(snap) = load_snapshot_file(&path) {
            items.push(summarize_snapshot(&path, &snap));
        }
    }
    items.sort_by(|a, b| {
        b.created_ms
            .cmp(&a.created_ms)
            .then_with(|| b.file_name.cmp(&a.file_name))
    });
    Ok(items)
}

struct PendingResume {
    session_name: String,
    window_name: String,
    pane_id: String,
    effective_cwd: Option<String>,
    agent: AgentKind,
    resume_id: String,
    argv: Vec<String>,
    command: String,
    restore_as_suspended: bool,
}

impl Tmux {
    fn resolve_restore_cwd(&self, raw: &str, warnings: &mut Vec<String>) -> Option<String> {
        if !self.transport.is_local() {
            return if raw.trim().is_empty() {
                None
            } else {
                Some(raw.to_string())
            };
        }
        let p = Path::new(raw);
        if !raw.trim().is_empty() && p.is_dir() {
            return Some(raw.to_string());
        }
        if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
            if home.is_dir() {
                warnings.push(format!(
                    "saved directory {raw:?} missing; fell back to {}",
                    home.display()
                ));
                return Some(home.to_string_lossy().into_owned());
            }
        }
        warnings.push(format!("saved directory {raw:?} missing; fell back to /"));
        Some("/".to_string())
    }

    fn run_with_cwd_fallback(
        &self,
        cwd: Option<String>,
        build_args: impl Fn(Option<&str>) -> Result<Vec<String>, TmuxError>,
        warnings: &mut Vec<String>,
    ) -> Result<(String, Option<String>), TmuxError> {
        let clean_cwd = cwd.filter(|s| !s.trim().is_empty());
        let first_args = build_args(clean_cwd.as_deref())?;
        match self.run_owned(&first_args, None) {
            Ok(stdout) => Ok((stdout, clean_cwd)),
            Err(first_err)
                if clean_cwd.is_some() && matches!(first_err, TmuxError::Command { .. }) =>
            {
                let retry_args = build_args(None)?;
                match self.run_owned(&retry_args, None) {
                    Ok(stdout) => {
                        if let Some(dir) = clean_cwd {
                            warnings.push(format!(
                                "saved directory {dir:?} missing or inaccessible; fell back to default directory"
                            ));
                        }
                        Ok((stdout, None))
                    }
                    Err(_) => Err(first_err),
                }
            }
            Err(e) => Err(e),
        }
    }

    /// Restore tmux sessions, windows, split layouts, and optionally resume `claude`/`codex`/`agy`
    /// agents from `snap` (in preserved, suspended, or active mode). Existing tmux sessions with
    /// matching names are left untouched.
    pub fn restore_snapshot(
        &self,
        snap: &TmuxBackupSnapshot,
        opts: &RestoreOptions,
    ) -> Result<RestoreReport, TmuxError> {
        let existing: HashSet<String> = self.list_sessions()?.into_iter().collect();
        let cold_server = existing.is_empty();
        let mut continuum_disarmed = false;
        let mut report = RestoreReport {
            dry_run: opts.dry_run,
            ..Default::default()
        };
        let mut pending_resumes: Vec<PendingResume> = Vec::new();

        for sess in &snap.sessions {
            if sess.name.trim().is_empty() || sess.windows.is_empty() {
                continue;
            }
            if existing.contains(&sess.name) {
                report.skipped_sessions.push(sess.name.clone());
                continue;
            }
            report.restored_sessions.push(sess.name.clone());

            if opts.dry_run {
                for w in &sess.windows {
                    report.restored_windows += 1;
                    for p in &w.panes {
                        report.restored_panes += 1;
                        if opts.restore_agents {
                            if let (Some(agent), Some(rid)) = (p.agent, p.resume_id.as_deref()) {
                                let cwd_opt = (!p.cwd.trim().is_empty()).then_some(p.cwd.as_str());
                                if let Some(argv) = build_resume_argv(
                                    agent,
                                    rid,
                                    cwd_opt,
                                    p.model.as_deref(),
                                    p.effort.as_deref(),
                                    opts,
                                ) {
                                    let restore_as_suspended = match opts.restore_mode {
                                        RestoreMode::Suspended => true,
                                        RestoreMode::Active => false,
                                        RestoreMode::Preserve => p.suspended,
                                    };
                                    report.resumed_agents.push(ResumedAgentInfo {
                                        session_name: sess.name.clone(),
                                        window_name: w.name.clone(),
                                        pane_id: None,
                                        agent,
                                        resume_id: rid.trim().to_string(),
                                        command: join_shell_quoted(&argv),
                                        restored_suspended: restore_as_suspended,
                                    });
                                }
                            }
                        }
                    }
                }
                continue;
            }

            let mut active_window_pane: Option<String> = None;
            let mut active_fallback_pane: Option<String> = None;
            let mut session_created = false;

            for w in &sess.windows {
                let Some(first_saved_pane) = w.panes.first() else {
                    continue;
                };
                let first_cwd_req =
                    self.resolve_restore_cwd(&first_saved_pane.cwd, &mut report.warnings);
                let (first_pane_id, first_effective_cwd) = if !session_created {
                    let (raw_out, eff_cwd) = self.run_with_cwd_fallback(
                        first_cwd_req,
                        |dir| {
                            let mut args = vec![
                                "new-session".to_string(),
                                "-d".to_string(),
                                "-x".to_string(),
                                crate::DEFAULT_DETACHED_COLS.to_string(),
                                "-y".to_string(),
                                crate::DEFAULT_DETACHED_ROWS.to_string(),
                                "-P".to_string(),
                                "-F".to_string(),
                                "#{pane_id}\t#{window_index}".to_string(),
                                "-s".to_string(),
                                sess.name.clone(),
                                "-n".to_string(),
                                w.name.clone(),
                            ];
                            if let Some(d) = dir {
                                args.push("-c".to_string());
                                args.push(d.to_string());
                            }
                            Ok(args)
                        },
                        &mut report.warnings,
                    )?;
                    session_created = true;
                    if cold_server && !continuum_disarmed {
                        continuum_disarmed = true;
                        // Prevent `tmux-continuum` (`sleep 1 && resurrect/restore.sh`) from racing
                        // with Starfane when Starfane itself cold-starts the tmux server on reboot.
                        let _ = self.run(&["set-option", "-gq", "@continuum-restore", "off"], None);
                        let _ = self.run(
                            &["set-option", "-gu", "@resurrect-restore-script-path"],
                            None,
                        );
                    }
                    let mut parts = raw_out.trim().splitn(2, '\t');
                    let pid_str = parts.next().unwrap_or("").trim().to_string();
                    if let Some(created_idx) =
                        parts.next().and_then(|s| s.trim().parse::<u32>().ok())
                    {
                        if created_idx != w.index {
                            let _ = self.run(
                                &[
                                    "move-window",
                                    "-d",
                                    "-s",
                                    &format!("={}:{created_idx}", sess.name),
                                    "-t",
                                    &format!("={}:{}", sess.name, w.index),
                                ],
                                None,
                            );
                        }
                    }
                    (pid_str, eff_cwd)
                } else {
                    let exact_target = format!("={}:{}", sess.name, w.index);
                    let fallback_target = format!("={}:", sess.name);
                    match self.run_with_cwd_fallback(
                        first_cwd_req.clone(),
                        |dir| {
                            let mut args = vec![
                                "new-window".to_string(),
                                "-d".to_string(),
                                "-P".to_string(),
                                "-F".to_string(),
                                "#{pane_id}".to_string(),
                                "-t".to_string(),
                                exact_target.clone(),
                                "-n".to_string(),
                                w.name.clone(),
                            ];
                            if let Some(d) = dir {
                                args.push("-c".to_string());
                                args.push(d.to_string());
                            }
                            Ok(args)
                        },
                        &mut report.warnings,
                    ) {
                        Ok(res) => res,
                        Err(_) => self.run_with_cwd_fallback(
                            first_cwd_req,
                            |dir| {
                                let mut args = vec![
                                    "new-window".to_string(),
                                    "-d".to_string(),
                                    "-P".to_string(),
                                    "-F".to_string(),
                                    "#{pane_id}".to_string(),
                                    "-t".to_string(),
                                    fallback_target.clone(),
                                    "-n".to_string(),
                                    w.name.clone(),
                                ];
                                if let Some(d) = dir {
                                    args.push("-c".to_string());
                                    args.push(d.to_string());
                                }
                                Ok(args)
                            },
                            &mut report.warnings,
                        )?,
                    }
                };
                let first_pane_id = first_pane_id.trim().to_string();
                if active_fallback_pane.is_none() {
                    active_fallback_pane = Some(first_pane_id.clone());
                }
                if w.index == sess.active_window_index || w.active {
                    active_window_pane = Some(first_pane_id.clone());
                }

                let mut created_panes = Vec::with_capacity(w.panes.len());
                created_panes.push((first_pane_id.clone(), first_effective_cwd, first_saved_pane));

                for extra_pane in w.panes.iter().skip(1) {
                    let cwd_req = self.resolve_restore_cwd(&extra_pane.cwd, &mut report.warnings);
                    let (pid, effective_cwd) = self.run_with_cwd_fallback(
                        cwd_req,
                        |dir| {
                            let mut args = vec![
                                "split-window".to_string(),
                                "-d".to_string(),
                                "-P".to_string(),
                                "-F".to_string(),
                                "#{pane_id}".to_string(),
                                "-t".to_string(),
                                first_pane_id.clone(),
                            ];
                            if let Some(d) = dir {
                                args.push("-c".to_string());
                                args.push(d.to_string());
                            }
                            Ok(args)
                        },
                        &mut report.warnings,
                    )?;
                    created_panes.push((pid.trim().to_string(), effective_cwd, extra_pane));
                }

                if created_panes.len() > 1 && !w.layout.trim().is_empty() {
                    if let Err(e) =
                        self.run(&["select-layout", "-t", &first_pane_id, &w.layout], None)
                    {
                        report.warnings.push(format!(
                            "layout restore failed for {}:{} ({}): {e}",
                            sess.name, w.name, w.index
                        ));
                    }
                }

                if let Some((active_pid, _, _)) = created_panes.iter().find(|(_, _, sp)| sp.active)
                {
                    let _ = self.run(&["select-pane", "-t", active_pid], None);
                }

                report.restored_windows += 1;
                report.restored_panes += created_panes.len();

                if opts.restore_agents {
                    for (pane_id, effective_cwd, saved_pane) in created_panes {
                        if let (Some(agent), Some(rid)) =
                            (saved_pane.agent, saved_pane.resume_id.as_deref())
                        {
                            let mut pane_for_cmd = saved_pane.clone();
                            pane_for_cmd.cwd = effective_cwd.clone().unwrap_or_default();
                            if let (Some(argv), Some(cmd)) = (
                                build_resume_argv(
                                    agent,
                                    rid,
                                    effective_cwd.as_deref(),
                                    saved_pane.model.as_deref(),
                                    saved_pane.effort.as_deref(),
                                    opts,
                                ),
                                build_resume_command_for_pane(&pane_for_cmd, opts),
                            ) {
                                let restore_as_suspended = match opts.restore_mode {
                                    RestoreMode::Suspended => true,
                                    RestoreMode::Active => false,
                                    RestoreMode::Preserve => saved_pane.suspended,
                                };
                                pending_resumes.push(PendingResume {
                                    session_name: sess.name.clone(),
                                    window_name: w.name.clone(),
                                    pane_id,
                                    effective_cwd,
                                    agent,
                                    resume_id: rid.trim().to_string(),
                                    argv,
                                    command: cmd,
                                    restore_as_suspended,
                                });
                            }
                        }
                    }
                }
            }

            if let Some(win_pane) = active_window_pane.or(active_fallback_pane) {
                let _ = self.run(&["select-window", "-t", &win_pane], None);
            }
        }

        if !pending_resumes.is_empty() {
            let mut active_settled = false;
            let mut active_launched = 0usize;
            for item in pending_resumes {
                if item.restore_as_suspended {
                    let waiter =
                        build_suspend_waiter_script(item.agent, &item.resume_id, &item.argv);
                    let target_pane = PaneId::new(&item.pane_id);
                    if let Err(e) = self.run_with_cwd_fallback(
                        item.effective_cwd.clone(),
                        |dir| Self::build_respawn_pane_args(&target_pane, dir, &waiter),
                        &mut report.warnings,
                    ) {
                        report.warnings.push(format!(
                            "failed to restore suspended pane {} ({}): {e}",
                            item.pane_id, item.session_name
                        ));
                        continue;
                    }
                } else {
                    if !active_settled {
                        // Brief settle pause so freshly spawned interactive shells finish tty setup before input.
                        thread::sleep(Duration::from_millis(120));
                        active_settled = true;
                    }
                    if active_launched > 0 {
                        thread::sleep(Duration::from_millis(150));
                    }
                    active_launched += 1;
                    if let Err(e) = self
                        .run(
                            &["send-keys", "-t", &item.pane_id, "-l", &item.command],
                            None,
                        )
                        .and_then(|_| self.run(&["send-keys", "-t", &item.pane_id, "C-m"], None))
                    {
                        report.warnings.push(format!(
                            "failed to send resume command to {} ({}): {e}",
                            item.pane_id, item.session_name
                        ));
                        continue;
                    }
                }
                report.resumed_agents.push(ResumedAgentInfo {
                    session_name: item.session_name,
                    window_name: item.window_name,
                    pane_id: Some(item.pane_id),
                    agent: item.agent,
                    resume_id: item.resume_id,
                    command: item.command,
                    restored_suspended: item.restore_as_suspended,
                });
            }
        }

        Ok(report)
    }
}

fn stderr_means_zellij_session_gone(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    lower.contains("no session")
        || lower.contains("not found")
        || lower.contains("does not exist")
        || lower.contains("no active zellij sessions")
}

/// Capture active Zellij sessions' KDL layouts and pane/agent hints for backup snapshots.
pub fn capture_zellij_backup_sessions(
    zellij: &ZellijMux,
    hints: &HashMap<PaneId, PaneAgentHint>,
) -> Result<Vec<SavedZellijSession>, TmuxError> {
    let mut session_names = zellij.list_sessions()?;
    session_names.sort();
    session_names.dedup();
    let mut saved = Vec::with_capacity(session_names.len());
    for name in session_names {
        let layout_kdl = match zellij.dump_layout(&name) {
            Ok(kdl) => kdl,
            Err(TmuxError::Command { ref stderr, .. })
                if stderr_means_zellij_session_gone(stderr) =>
            {
                continue;
            }
            Err(e) => return Err(e),
        };
        if layout_kdl.trim().is_empty() {
            continue;
        }
        let mut pane_snaps = zellij
            .list_session_pane_snapshots(&name)
            .unwrap_or_default();
        pane_snaps.sort_by(|a, b| a.pane_id.cmp(&b.pane_id));
        let panes: Vec<SavedZellijPaneHint> = pane_snaps
            .into_iter()
            .map(|p| {
                let hint = hints.get(&PaneId::new(&p.pane_id));
                let resume_id = hint
                    .and_then(|h| h.resume_id.as_deref())
                    .map(str::trim)
                    .filter(|id| validate_resume_id(id))
                    .map(str::to_string);
                SavedZellijPaneHint {
                    pane_id: p.pane_id,
                    title: p.title,
                    cwd: p.cwd,
                    agent: hint.map(|h| h.agent),
                    resume_id,
                    command: p.command,
                    effort: hint
                        .and_then(|h| h.effort.as_deref())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string),
                    suspended: hint.is_some_and(|h| h.suspended),
                }
            })
            .collect();
        let pane_count = panes.len();
        saved.push(SavedZellijSession {
            name,
            layout_kdl,
            pane_count,
            panes,
        });
    }
    Ok(saved)
}

/// Restore saved Zellij sessions non-destructively using their captured KDL layouts.
///
/// Respects `opts.dry_run`, skips sessions that are already live, and never kills existing
/// sessions. Returns `(restored_zellij_sessions, skipped_zellij_sessions, zellij_warnings)`.
pub fn restore_zellij_sessions(
    zellij: &ZellijMux,
    saved: &[SavedZellijSession],
    opts: &RestoreOptions,
) -> (Vec<String>, Vec<String>, Vec<String>) {
    if saved.is_empty() {
        return (Vec::new(), Vec::new(), Vec::new());
    }
    let mut restored = Vec::new();
    let mut skipped = Vec::new();
    let mut warnings = Vec::new();

    let mut live: HashSet<String> = match zellij.list_sessions() {
        Ok(list) => list.into_iter().collect(),
        Err(e) => {
            warnings.push(format!("zellij list-sessions failed: {e}"));
            if !opts.dry_run {
                return (restored, skipped, warnings);
            }
            HashSet::new()
        }
    };

    for sess in saved {
        let name = sess.name.trim();
        if name.is_empty() {
            warnings.push("skipped saved zellij session with empty name".to_string());
            continue;
        }
        if live.contains(name) {
            skipped.push(name.to_string());
            continue;
        }
        if sess.layout_kdl.trim().is_empty() {
            warnings.push(format!("skipped zellij session {name:?}: empty layout_kdl"));
            continue;
        }
        if opts.dry_run {
            restored.push(name.to_string());
            live.insert(name.to_string());
            continue;
        }
        match zellij.restore_session_with_layout(name, &sess.layout_kdl) {
            Ok(()) => {
                restored.push(name.to_string());
                live.insert(name.to_string());
            }
            Err(e) => {
                warnings.push(format!("failed to restore zellij session {name:?}: {e}"));
            }
        }
    }

    (restored, skipped, warnings)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_win(sess: &str, idx: u32, name: &str, layout: &str, active: bool) -> WindowInfo {
        WindowInfo {
            session_name: sess.into(),
            window_index: idx,
            window_name: name.into(),
            window_layout: layout.into(),
            window_active: active,
        }
    }

    fn mk_pane(
        id: &str,
        sess: &str,
        widx: u32,
        pidx: u32,
        wname: &str,
        cmd: &str,
        cwd: &str,
    ) -> PaneInfo {
        PaneInfo {
            pane_id: PaneId::new(id),
            session_name: sess.into(),
            window_id: format!("@{widx}"),
            window_index: widx,
            pane_index: pidx,
            pane_pid: 1000 + pidx,
            current_command: cmd.into(),
            current_path: cwd.into(),
            pane_active: true,
            window_active: true,
            session_attached: 1,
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
        }
    }

    #[test]
    fn builds_snapshot_respects_exclusions_dead_panes_and_topology_eq() {
        let windows = vec![
            mk_win("work", 0, "editor", "layout-0", false),
            mk_win("work", 1, "agent", "layout-1", true),
            mk_win("scratch", 0, "tmp", "layout-2", true),
        ];
        let mut dead_pane = mk_pane("%99", "work", 0, 1, "editor", "zsh", "/repo");
        dead_pane.pane_active = false;
        dead_pane.dead = true;
        let panes = vec![
            mk_pane("%1", "work", 0, 0, "editor", "zsh", "/repo"),
            dead_pane,
            mk_pane("%2", "work", 1, 0, "agent", "codex", "/repo"),
            mk_pane("%3", "scratch", 0, 0, "tmp", "zsh", "/tmp"),
        ];
        let clients = vec![ClientInfo {
            tty: "/dev/ttys001".into(),
            session_name: "work".into(),
            activity_s: 500,
            flags: "attached".into(),
            session_group: String::new(),
            window_id: String::new(),
        }];
        let mut hints = HashMap::new();
        hints.insert(
            PaneId::new("%2"),
            PaneAgentHint {
                agent: AgentKind::Codex,
                resume_id: Some("019ab-cd23-4567".into()),
                model: Some("gpt-5".into()),
                effort: Some("high".into()),
                suspended: true,
            },
        );
        let snap1 = build_snapshot(&windows, &panes, &clients, &hints, &["scratch".into()], 100);
        let snap2 = build_snapshot(&windows, &panes, &clients, &hints, &["scratch".into()], 999);

        assert_eq!(snap1.sessions.len(), 1);
        assert_eq!(snap1.sessions[0].name, "work");
        assert_eq!(snap1.sessions[0].active_window_index, 1);
        assert_eq!(snap1.window_count(), 2);
        assert_eq!(snap1.pane_count(), 2);
        assert_eq!(snap1.resumable_agent_count(), 1);
        assert_eq!(snap1.suspended_agent_count(), 1);
        assert_eq!(snap1.active_agent_count(), 0);
        assert_eq!(snap1.non_resumable_agent_count(), 0);
        assert_eq!(
            snap1.sessions[0].windows[1].panes[0].effort.as_deref(),
            Some("high")
        );
        assert!(snap1.sessions[0].windows[1].panes[0].suspended);
        assert_eq!(snap1.active_session.as_deref(), Some("work"));
        assert!(snap1.same_topology(&snap2));
    }

    #[test]
    fn save_empty_dedup_force_and_prunes_retention() {
        let dir = std::env::temp_dir().join(format!("sf-bk-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);

        // Save valid initial snapshot.
        let s1 = TmuxBackupSnapshot {
            v: BACKUP_VERSION,
            created_ms: 1000,
            active_session: Some("a".into()),
            sessions: vec![SavedSession {
                name: "a".into(),
                active_window_index: 0,
                windows: vec![SavedWindow {
                    index: 0,
                    name: "sh".into(),
                    layout: String::new(),
                    active: true,
                    panes: vec![SavedPane {
                        index: 0,
                        cwd: "/tmp".into(),
                        command: "zsh".into(),
                        active: true,
                        ..Default::default()
                    }],
                }],
            }],
            zellij_sessions: Vec::new(),
        };
        let out1 = save_snapshot_to_dir(&dir, &s1, 2, false).unwrap();
        assert!(out1.saved);

        // Empty snapshot never overwrites latest.json.
        let empty = TmuxBackupSnapshot {
            v: BACKUP_VERSION,
            created_ms: 2000,
            active_session: None,
            sessions: Vec::new(),
            zellij_sessions: Vec::new(),
        };
        let out_empty = save_snapshot_to_dir(&dir, &empty, 2, true).unwrap();
        assert!(!out_empty.saved);
        assert_eq!(out_empty.skipped_reason.as_deref(), Some("empty_tmux"));
        assert!(load_latest_snapshot(&dir).unwrap().is_some());

        // Identical topology skipped unless forced.
        let mut s2 = s1.clone();
        s2.created_ms = 3000;
        let out_same = save_snapshot_to_dir(&dir, &s2, 2, false).unwrap();
        assert!(!out_same.saved);
        assert_eq!(out_same.skipped_reason.as_deref(), Some("unchanged"));

        assert!(save_snapshot_to_dir(&dir, &s2, 2, true).unwrap().saved);
        let mut s3 = s1.clone();
        s3.created_ms = 4000;
        assert!(save_snapshot_to_dir(&dir, &s3, 2, true).unwrap().saved);

        let listed = list_snapshots(&dir).unwrap();
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0].created_ms, 4000);
        assert_eq!(listed[1].created_ms, 3000);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn resume_id_validation_and_shell_quoting_block_injection() {
        assert!(validate_resume_id("11111111-2222-4333-8444-555555555555"));
        assert!(validate_resume_id("abc_123-DEF"));
        assert!(!validate_resume_id(""));
        assert!(!validate_resume_id("bad; rm -rf /"));
        assert!(!validate_resume_id("$(whoami)"));
        assert!(!validate_resume_id("has space"));

        let opts = RestoreOptions {
            restore_agents: true,
            restore_bypass_permissions: true,
            dry_run: false,
            claude_bin: "/path/with'quote/claude".into(),
            codex_bin: "/usr/local/bin/codex".into(),
            agy_bin: "/usr/local/bin/agy".into(),
            ..Default::default()
        };
        let cl = build_resume_command(AgentKind::Claude, "abc-123", &opts).unwrap();
        assert_eq!(
            cl,
            "'/path/with'\\''quote/claude' '--resume' 'abc-123' '--dangerously-skip-permissions'"
        );
        let cx = build_resume_command(AgentKind::Codex, "uuid-456", &opts).unwrap();
        assert_eq!(
            cx,
            "'/usr/local/bin/codex' 'resume' '--dangerously-bypass-approvals-and-sandbox' 'uuid-456'"
        );
        let ag = build_resume_command(AgentKind::Agy, "uuid-789", &opts).unwrap();
        assert_eq!(
            ag,
            "'/usr/local/bin/agy' '--resume' 'uuid-789' '--dangerously-skip-permissions'"
        );
        assert!(build_resume_command(AgentKind::Codex, "uuid;evil", &opts).is_none());
        assert!(build_resume_command(AgentKind::Shell, "uuid-456", &opts).is_none());
    }

    #[test]
    fn legacy_snapshot_json_deserializes_and_same_topology_tracks_zellij() {
        let legacy_snap_json = r#"{
            "v": 1,
            "created_ms": 123456,
            "active_session": "work",
            "sessions": [{
                "name": "work",
                "active_window_index": 0,
                "windows": [{
                    "index": 0,
                    "name": "main",
                    "layout": "",
                    "active": true,
                    "panes": [{ "index": 0, "cwd": "/tmp", "command": "zsh", "active": true }]
                }]
            }]
        }"#;
        let snap: TmuxBackupSnapshot = serde_json::from_str(legacy_snap_json).unwrap();
        assert!(snap.zellij_sessions.is_empty());
        assert_eq!(snap.sessions[0].windows[0].panes[0].effort, None);
        assert!(!snap.sessions[0].windows[0].panes[0].suspended);

        let legacy_summary_json = r#"{
            "file_name": "snapshot-1.json",
            "path": "/tmp/snapshot-1.json",
            "created_ms": 1,
            "session_count": 1,
            "window_count": 1,
            "pane_count": 1,
            "resumable_agent_count": 0
        }"#;
        let summary: SnapshotSummary = serde_json::from_str(legacy_summary_json).unwrap();
        assert_eq!(summary.zellij_session_count, 0);
        assert_eq!(summary.suspended_agent_count, 0);
        assert_eq!(summary.active_agent_count, 0);
        assert_eq!(summary.non_resumable_agent_count, 0);

        let legacy_outcome_json = r#"{
            "saved": true,
            "latest_path": "/tmp/latest.json",
            "session_count": 1,
            "window_count": 1,
            "pane_count": 1,
            "resumable_agent_count": 0
        }"#;
        let outcome: BackupSaveOutcome = serde_json::from_str(legacy_outcome_json).unwrap();
        assert_eq!(outcome.zellij_session_count, 0);
        assert_eq!(outcome.suspended_agent_count, 0);
        assert_eq!(outcome.active_agent_count, 0);
        assert_eq!(outcome.non_resumable_agent_count, 0);

        let legacy_report_json = r#"{
            "dry_run": false,
            "restored_sessions": ["work"],
            "skipped_sessions": [],
            "restored_windows": 1,
            "restored_panes": 1,
            "resumed_agents": [{
                "session_name": "work",
                "window_name": "main",
                "agent": "claude",
                "resume_id": "cl-1",
                "command": "claude --resume cl-1"
            }]
        }"#;
        let report: RestoreReport = serde_json::from_str(legacy_report_json).unwrap();
        assert!(report.restored_zellij_sessions.is_empty());
        assert!(report.skipped_zellij_sessions.is_empty());
        assert!(report.zellij_warnings.is_empty());
        assert_eq!(report.resumed_agents.len(), 1);
        assert!(!report.resumed_agents[0].restored_suspended);

        let zj_sess = SavedZellijSession {
            name: "zj-work".into(),
            layout_kdl: "layout { tab { pane } }\n".into(),
            pane_count: 1,
            panes: vec![SavedZellijPaneHint {
                pane_id: "zj:zj-work/0".into(),
                title: "claude".into(),
                cwd: Some("/repo".into()),
                agent: Some(AgentKind::Claude),
                resume_id: Some("sess-abc-123".into()),
                command: Some("claude".into()),
                ..Default::default()
            }],
        };
        let mut with_zj_1 = snap.clone();
        with_zj_1.zellij_sessions.push(zj_sess.clone());
        assert!(!snap.same_topology(&with_zj_1));
        assert_eq!(with_zj_1.resumable_agent_count(), 1);

        let mut with_zj_2 = with_zj_1.clone();
        with_zj_2.created_ms = 999_999;
        assert!(with_zj_1.same_topology(&with_zj_2));

        with_zj_2.zellij_sessions[0].layout_kdl = "layout { tab name=\"other\" { pane } }\n".into();
        assert!(!with_zj_1.same_topology(&with_zj_2));

        // Suspended or effort changes invalidate topology equality so snapshots update cleanly.
        let mut with_zj_3 = with_zj_1.clone();
        with_zj_3.zellij_sessions[0].panes[0].suspended = true;
        assert!(!with_zj_1.same_topology(&with_zj_3));
    }

    #[test]
    fn capture_and_restore_zellij_sessions_with_mock_transport() {
        use crate::exec::{ExecOutput, ExecTransport};
        use std::sync::{Arc, Mutex};

        #[derive(Debug)]
        struct MockZellijExec {
            calls: Mutex<Vec<Vec<String>>>,
            live_sessions_out: String,
            fail_restore_for: Option<String>,
        }
        impl ExecTransport for MockZellijExec {
            fn run(
                &self,
                _bin: &Path,
                args: &[String],
                _stdin: Option<&[u8]>,
            ) -> Result<ExecOutput, TmuxError> {
                self.calls.lock().unwrap().push(args.to_vec());
                let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
                match arg_refs.as_slice() {
                    ["list-sessions", "-n"] => Ok(ExecOutput {
                        stdout: self.live_sessions_out.clone(),
                        stderr: String::new(),
                        success: true,
                        code: Some(0),
                    }),
                    ["--session", sess, "action", "dump-layout"] => Ok(ExecOutput {
                        stdout: format!(
                            "layout {{\n  tab name=\"{sess}\" {{\n    pane\n  }}\n}}\n"
                        ),
                        stderr: String::new(),
                        success: true,
                        code: Some(0),
                    }),
                    ["-s", sess, "action", "list-panes", "--all", "--json"] => {
                        let stdout = if *sess == "alpha" {
                            r#"[
                                {"id":9,"is_plugin":true,"title":"tab-bar"},
                                {"id":0,"is_plugin":false,"title":"claude-main","exited":false,"pane_command":"claude","pane_cwd":"/repo/a"},
                                {"id":1,"is_plugin":false,"title":"old","exited":true,"pane_command":"zsh","pane_cwd":"/tmp"}
                            ]"#
                        } else {
                            r#"[{"id":2,"is_plugin":false,"title":"shell","exited":false,"pane_command":"zsh","pane_cwd":"/repo/b"}]"#
                        };
                        Ok(ExecOutput {
                            stdout: stdout.to_string(),
                            stderr: String::new(),
                            success: true,
                            code: Some(0),
                        })
                    }
                    ["--new-session-with-layout", _tmp, "attach", "-b", sess] => {
                        if self.fail_restore_for.as_deref() == Some(*sess) {
                            Ok(ExecOutput {
                                stdout: String::new(),
                                stderr: format!("failed creating {sess}"),
                                success: false,
                                code: Some(1),
                            })
                        } else {
                            Ok(ExecOutput {
                                stdout: String::new(),
                                stderr: String::new(),
                                success: true,
                                code: Some(0),
                            })
                        }
                    }
                    _ => Ok(ExecOutput {
                        stdout: String::new(),
                        stderr: format!("unexpected args: {args:?}"),
                        success: false,
                        code: Some(1),
                    }),
                }
            }
            fn run_shell(&self, _script: &str) -> Result<ExecOutput, TmuxError> {
                unreachable!()
            }
            fn run_shell_bytes(
                &self,
                _script: &str,
                _stdin: Option<&[u8]>,
                _timeout: Duration,
            ) -> Result<crate::exec::ExecBytesOutput, TmuxError> {
                unreachable!()
            }
            fn is_local(&self) -> bool {
                true
            }
        }

        // 1. Capture active Zellij sessions + attach PaneAgentHint metadata.
        let cap_exec = Arc::new(MockZellijExec {
            calls: Mutex::new(Vec::new()),
            live_sessions_out: "beta [Created 2m ago]\nexited-old [Created 1h ago] (EXITED - attach to resurrect)\nalpha [Created 5m ago]\n".into(),
            fail_restore_for: None,
        });
        let zj_cap = ZellijMux::with_transport(PathBuf::from("zellij"), cap_exec);
        let mut hints = HashMap::new();
        hints.insert(
            PaneId::new("zj:alpha/0"),
            PaneAgentHint {
                agent: AgentKind::Claude,
                resume_id: Some("valid-resume-123".into()),
                model: Some("opus".into()),
                effort: Some("high".into()),
                suspended: true,
            },
        );
        let captured = capture_zellij_backup_sessions(&zj_cap, &hints).unwrap();
        assert_eq!(captured.len(), 2);
        assert_eq!(captured[0].name, "alpha");
        assert_eq!(captured[0].pane_count, 1);
        assert_eq!(captured[0].panes[0].pane_id, "zj:alpha/0");
        assert_eq!(captured[0].panes[0].title, "claude-main");
        assert_eq!(captured[0].panes[0].cwd.as_deref(), Some("/repo/a"));
        assert_eq!(captured[0].panes[0].agent, Some(AgentKind::Claude));
        assert_eq!(
            captured[0].panes[0].resume_id.as_deref(),
            Some("valid-resume-123")
        );
        assert_eq!(captured[0].panes[0].command.as_deref(), Some("claude"));
        assert_eq!(captured[0].panes[0].effort.as_deref(), Some("high"));
        assert!(captured[0].panes[0].suspended);
        assert_eq!(captured[1].name, "beta");
        assert_eq!(captured[1].pane_count, 1);
        assert_eq!(captured[1].panes[0].agent, None);
        assert_eq!(captured[1].panes[0].effort, None);
        assert!(!captured[1].panes[0].suspended);

        // 2. Dry-run skips already-live `alpha` and previews restoring `beta`, without invoking attach.
        let dry_exec = Arc::new(MockZellijExec {
            calls: Mutex::new(Vec::new()),
            live_sessions_out: "alpha [Created 1m ago]\n".into(),
            fail_restore_for: None,
        });
        let zj_dry = ZellijMux::with_transport(PathBuf::from("zellij"), dry_exec.clone());
        let dry_opts = RestoreOptions {
            dry_run: true,
            ..RestoreOptions::default()
        };
        let (dry_restored, dry_skipped, dry_warn) =
            restore_zellij_sessions(&zj_dry, &captured, &dry_opts);
        assert_eq!(dry_restored, vec!["beta"]);
        assert_eq!(dry_skipped, vec!["alpha"]);
        assert!(dry_warn.is_empty());
        assert_eq!(
            *dry_exec.calls.lock().unwrap(),
            vec![vec!["list-sessions", "-n"]],
            "dry_run must not invoke attach or kill/delete"
        );

        // 3. Real restore skips live `alpha`, restores `beta`, never kills existing sessions,
        //    and turns per-session errors into warnings cleanly.
        let mut with_extra = captured.clone();
        with_extra.push(SavedZellijSession {
            name: "gamma".into(),
            layout_kdl: "layout { tab { pane } }\n".into(),
            pane_count: 0,
            panes: Vec::new(),
        });
        let real_exec = Arc::new(MockZellijExec {
            calls: Mutex::new(Vec::new()),
            live_sessions_out: "alpha [Created 1m ago]\n".into(),
            fail_restore_for: Some("gamma".into()),
        });
        let zj_real = ZellijMux::with_transport(PathBuf::from("zellij"), real_exec.clone());
        let real_opts = RestoreOptions::default();
        let (restored, skipped, warnings) =
            restore_zellij_sessions(&zj_real, &with_extra, &real_opts);
        assert_eq!(restored, vec!["beta"]);
        assert_eq!(skipped, vec!["alpha"]);
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("gamma"), "{warnings:?}");

        let calls = real_exec.calls.lock().unwrap();
        assert!(calls.iter().all(|c| {
            !c.contains(&"kill-session".to_string()) && !c.contains(&"delete-session".to_string())
        }));
        assert!(calls.iter().any(|c| {
            c.first().map(String::as_str) == Some("--new-session-with-layout")
                && c.last().map(String::as_str) == Some("beta")
        }));
    }

    #[test]
    fn restore_mode_parse_display_and_serde() {
        assert_eq!(RestoreMode::default(), RestoreMode::Preserve);
        assert_eq!(RestoreMode::Preserve.as_str(), "preserve");
        assert_eq!(RestoreMode::Suspended.as_str(), "suspended");
        assert_eq!(RestoreMode::Active.as_str(), "active");
        assert_eq!(RestoreMode::Suspended.to_string(), "suspended");

        assert_eq!(
            " preserve ".parse::<RestoreMode>().unwrap(),
            RestoreMode::Preserve
        );
        assert_eq!(
            "SUSPENDED".parse::<RestoreMode>().unwrap(),
            RestoreMode::Suspended
        );
        assert_eq!(
            "Active".parse::<RestoreMode>().unwrap(),
            RestoreMode::Active
        );
        assert!("invalid".parse::<RestoreMode>().is_err());

        for mode in [
            RestoreMode::Preserve,
            RestoreMode::Suspended,
            RestoreMode::Active,
        ] {
            let json = serde_json::to_string(&mode).unwrap();
            let back: RestoreMode = serde_json::from_str(&json).unwrap();
            assert_eq!(back, mode);
        }

        let def_opts = RestoreOptions::default();
        assert!(def_opts.restore_agents);
        assert!(def_opts.restore_bypass_permissions);
        assert_eq!(def_opts.restore_mode, RestoreMode::Preserve);
        assert_eq!(def_opts.agy_bin, "agy");
    }

    #[test]
    fn build_resume_argv_handles_all_agents_and_agy_fixed_models() {
        let opts = RestoreOptions::default();
        assert!(opts.restore_bypass_permissions);

        // Claude with model + effort + dangerous flag.
        let cl = build_resume_argv(
            AgentKind::Claude,
            "cl-id-1",
            Some("/repo"),
            Some("opus"),
            Some("high"),
            &opts,
        )
        .unwrap();
        assert_eq!(
            cl,
            vec![
                "claude",
                "--resume",
                "cl-id-1",
                "--model",
                "opus",
                "--effort",
                "high",
                "--dangerously-skip-permissions"
            ]
        );

        // Codex maps max -> xhigh, preserves low/medium/high, includes -C cwd and trailing id.
        let cx_max = build_resume_argv(
            AgentKind::Codex,
            "cx-id-1",
            Some("/repo's dir"),
            Some("gpt-6.2-sol"),
            Some("max"),
            &opts,
        )
        .unwrap();
        assert_eq!(
            cx_max,
            vec![
                "codex",
                "resume",
                "-m",
                "gpt-6.2-sol",
                "-c",
                "model_reasoning_effort=\"max\"",
                "-C",
                "/repo's dir",
                "--dangerously-bypass-approvals-and-sandbox",
                "cx-id-1"
            ]
        );
        let cx_med = build_resume_argv(
            AgentKind::Codex,
            "cx-id-2",
            None,
            None,
            Some("medium"),
            &RestoreOptions {
                restore_bypass_permissions: false,
                ..RestoreOptions::default()
            },
        )
        .unwrap();
        assert_eq!(
            cx_med,
            vec![
                "codex",
                "resume",
                "-c",
                "model_reasoning_effort=\"medium\"",
                "cx-id-2"
            ]
        );

        // AGY base model + effort appends effort suffix + passes --effort.
        let agy_base = build_resume_argv(
            AgentKind::Agy,
            "agy-1",
            Some("/repo"),
            Some("gemini-4-neon"),
            Some("xhigh"),
            &opts,
        )
        .unwrap();
        assert_eq!(
            agy_base,
            vec![
                "agy",
                "--resume",
                "agy-1",
                "--model",
                "gemini-4-neon-xhigh",
                "--effort",
                "xhigh",
                "--dangerously-skip-permissions"
            ]
        );

        // AGY fixed orchestrator and -fixed models keep model verbatim and omit --effort.
        let agy_orch = build_resume_argv(
            AgentKind::Agy,
            "agy-2",
            None,
            Some("gemini-pro-orchestrator"),
            Some("high"),
            &opts,
        )
        .unwrap();
        assert_eq!(
            agy_orch,
            vec![
                "agy",
                "--resume",
                "agy-2",
                "--model",
                "gemini-pro-orchestrator",
                "--dangerously-skip-permissions"
            ]
        );
        let agy_fixed = build_resume_argv(
            AgentKind::Agy,
            "agy-3",
            None,
            Some("gemini-pro-fixed"),
            Some("low"),
            &opts,
        )
        .unwrap();
        assert_eq!(
            agy_fixed,
            vec![
                "agy",
                "--resume",
                "agy-3",
                "--model",
                "gemini-pro-fixed",
                "--dangerously-skip-permissions"
            ]
        );

        // AGY already-suffixed model without explicit effort keeps model as-is and skips --effort;
        // explicit overriding effort replaces the suffix cleanly without conflict.
        let agy_suffixed = build_resume_argv(
            AgentKind::Agy,
            "agy-4",
            None,
            Some("gemini-4-neon-high"),
            None,
            &opts,
        )
        .unwrap();
        assert_eq!(
            agy_suffixed,
            vec![
                "agy",
                "--resume",
                "agy-4",
                "--model",
                "gemini-4-neon-high",
                "--dangerously-skip-permissions"
            ]
        );
        let agy_override = build_resume_argv(
            AgentKind::Agy,
            "agy-5",
            None,
            Some("gemini-4-neon-high"),
            Some("xhigh"),
            &opts,
        )
        .unwrap();
        assert_eq!(
            agy_override,
            vec![
                "agy",
                "--resume",
                "agy-5",
                "--model",
                "gemini-4-neon-xhigh",
                "--effort",
                "xhigh",
                "--dangerously-skip-permissions"
            ]
        );

        // build_resume_command_for_pane uses SavedPane metadata cleanly.
        let pane = SavedPane {
            index: 0,
            cwd: "/work/my'proj".into(),
            command: "codex".into(),
            active: true,
            agent: Some(AgentKind::Codex),
            resume_id: Some("cx-pane-9".into()),
            model: Some("gpt-5".into()),
            effort: Some("high".into()),
            suspended: true,
        };
        let pane_cmd = build_resume_command_for_pane(&pane, &opts).unwrap();
        assert_eq!(
            pane_cmd,
            "'codex' 'resume' '-m' 'gpt-5' '-c' 'model_reasoning_effort=\"high\"' '-C' '/work/my'\\''proj' '--dangerously-bypass-approvals-and-sandbox' 'cx-pane-9'"
        );

        // Waiter script matches spawn.rs format verbatim.
        let waiter =
            build_suspend_waiter_script(AgentKind::Agy, "1234567890abcdefEXTRA", &agy_orch);
        assert_eq!(
            waiter,
            "printf '\\n[starfane] %s 会话已休眠 (ID: %s) — 进程已释放\\n[Enter] 唤醒原会话 | [s + Enter] 进入 Shell\\n> ' 'AGY' '1234567890abcdef'; while IFS= read -r _sf_key; do case \"$_sf_key\" in s|S) exec \"${SHELL:-/bin/sh}\" -l ;; *) exec 'agy' '--resume' 'agy-2' '--model' 'gemini-pro-orchestrator' '--dangerously-skip-permissions' ;; esac; done"
        );
    }

    #[test]
    fn snapshot_counts_all_coding_agents_across_tmux_and_zellij() {
        let snap = TmuxBackupSnapshot {
            v: BACKUP_VERSION,
            created_ms: 1000,
            active_session: Some("work".into()),
            sessions: vec![SavedSession {
                name: "work".into(),
                active_window_index: 0,
                windows: vec![SavedWindow {
                    index: 0,
                    name: "main".into(),
                    layout: String::new(),
                    active: true,
                    panes: vec![
                        SavedPane {
                            index: 0,
                            cwd: "/tmp".into(),
                            command: "claude".into(),
                            active: true,
                            agent: Some(AgentKind::Claude),
                            resume_id: Some("cl-1".into()),
                            suspended: false,
                            ..Default::default()
                        },
                        SavedPane {
                            index: 1,
                            cwd: "/tmp".into(),
                            command: "zsh".into(),
                            active: false,
                            agent: Some(AgentKind::Agy),
                            resume_id: Some("agy-1".into()),
                            suspended: true,
                            ..Default::default()
                        },
                        SavedPane {
                            index: 2,
                            cwd: "/tmp".into(),
                            command: "codex".into(),
                            active: false,
                            agent: Some(AgentKind::Codex),
                            resume_id: None,
                            suspended: false,
                            ..Default::default()
                        },
                        SavedPane {
                            index: 3,
                            cwd: "/tmp".into(),
                            command: "zsh".into(),
                            active: false,
                            agent: Some(AgentKind::Shell),
                            resume_id: None,
                            suspended: false,
                            ..Default::default()
                        },
                    ],
                }],
            }],
            zellij_sessions: vec![SavedZellijSession {
                name: "zj".into(),
                layout_kdl: "layout { tab { pane } }".into(),
                pane_count: 2,
                panes: vec![
                    SavedZellijPaneHint {
                        pane_id: "zj:zj/1".into(),
                        title: "cx".into(),
                        agent: Some(AgentKind::Codex),
                        resume_id: Some("cx-zj-1".into()),
                        suspended: true,
                        ..Default::default()
                    },
                    SavedZellijPaneHint {
                        pane_id: "zj:zj/2".into(),
                        title: "agy".into(),
                        agent: Some(AgentKind::Agy),
                        resume_id: Some("bad id;".into()),
                        suspended: false,
                        ..Default::default()
                    },
                ],
            }],
        };

        assert_eq!(snap.resumable_agent_count(), 3);
        assert_eq!(snap.suspended_agent_count(), 2);
        assert_eq!(snap.active_agent_count(), 1);
        assert_eq!(snap.non_resumable_agent_count(), 2);

        let dir = std::env::temp_dir().join(format!("sf-bk-cnt-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let out = save_snapshot_to_dir(&dir, &snap, 3, false).unwrap();
        assert_eq!(out.resumable_agent_count, 3);
        assert_eq!(out.suspended_agent_count, 2);
        assert_eq!(out.active_agent_count, 1);
        assert_eq!(out.non_resumable_agent_count, 2);
        let listed = list_snapshots(&dir).unwrap();
        assert_eq!(listed[0].resumable_agent_count, 3);
        assert_eq!(listed[0].suspended_agent_count, 2);
        assert_eq!(listed[0].active_agent_count, 1);
        assert_eq!(listed[0].non_resumable_agent_count, 2);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn restore_snapshot_modes_and_remote_cwd_fallback_with_mock_transport() {
        use crate::exec::{ExecOutput, ExecTransport};
        use std::sync::{Arc, Mutex};

        #[derive(Debug)]
        struct MockTmuxExec {
            local: bool,
            calls: Mutex<Vec<Vec<String>>>,
            fail_cwd: Option<String>,
            fail_all_new_session: bool,
            next_pane: AtomicU64,
        }
        impl ExecTransport for MockTmuxExec {
            fn run(
                &self,
                _bin: &Path,
                args: &[String],
                _stdin: Option<&[u8]>,
            ) -> Result<ExecOutput, TmuxError> {
                self.calls.lock().unwrap().push(args.to_vec());
                let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
                match arg_refs.first().copied() {
                    Some("list-sessions") => Ok(ExecOutput {
                        stdout: String::new(),
                        stderr: String::new(),
                        success: true,
                        code: Some(0),
                    }),
                    Some("new-session") => {
                        if self.fail_all_new_session {
                            return Ok(ExecOutput {
                                stdout: String::new(),
                                stderr: "duplicate session: work".into(),
                                success: false,
                                code: Some(1),
                            });
                        }
                        if let Some(ref bad) = self.fail_cwd {
                            if args.windows(2).any(|w| w[0] == "-c" && &w[1] == bad) {
                                return Ok(ExecOutput {
                                    stdout: String::new(),
                                    stderr: format!("can't change directory to {bad}: No such file or directory"),
                                    success: false,
                                    code: Some(1),
                                });
                            }
                        }
                        let id = self.next_pane.fetch_add(1, Ordering::Relaxed) + 1;
                        Ok(ExecOutput {
                            stdout: format!("%{id}\n"),
                            stderr: String::new(),
                            success: true,
                            code: Some(0),
                        })
                    }
                    Some("new-window") | Some("split-window") | Some("respawn-pane") => {
                        if let Some(ref bad) = self.fail_cwd {
                            if args.windows(2).any(|w| w[0] == "-c" && &w[1] == bad) {
                                return Ok(ExecOutput {
                                    stdout: String::new(),
                                    stderr: format!("No such file or directory: {bad}"),
                                    success: false,
                                    code: Some(1),
                                });
                            }
                        }
                        let stdout = if arg_refs.first().copied() == Some("respawn-pane") {
                            String::new()
                        } else {
                            let id = self.next_pane.fetch_add(1, Ordering::Relaxed) + 1;
                            format!("%{id}\n")
                        };
                        Ok(ExecOutput {
                            stdout,
                            stderr: String::new(),
                            success: true,
                            code: Some(0),
                        })
                    }
                    _ => Ok(ExecOutput {
                        stdout: String::new(),
                        stderr: String::new(),
                        success: true,
                        code: Some(0),
                    }),
                }
            }
            fn run_shell(&self, _script: &str) -> Result<ExecOutput, TmuxError> {
                unreachable!()
            }
            fn run_shell_bytes(
                &self,
                _script: &str,
                _stdin: Option<&[u8]>,
                _timeout: Duration,
            ) -> Result<crate::exec::ExecBytesOutput, TmuxError> {
                unreachable!()
            }
            fn is_local(&self) -> bool {
                self.local
            }
        }

        let local_dir =
            std::env::temp_dir().join(format!("sf-restore-modes-{}", std::process::id()));
        fs::create_dir_all(&local_dir).unwrap();
        let local_cwd = local_dir.to_string_lossy().into_owned();

        let snap = TmuxBackupSnapshot {
            v: BACKUP_VERSION,
            created_ms: 1000,
            active_session: Some("work".into()),
            sessions: vec![SavedSession {
                name: "work".into(),
                active_window_index: 0,
                windows: vec![
                    SavedWindow {
                        index: 0,
                        name: "agy-win".into(),
                        layout: String::new(),
                        active: true,
                        panes: vec![
                            SavedPane {
                                index: 0,
                                cwd: local_cwd.clone(),
                                command: "zsh".into(),
                                active: true,
                                agent: Some(AgentKind::Agy),
                                resume_id: Some("agy-susp-1".into()),
                                model: Some("gemini-4-neon".into()),
                                effort: Some("xhigh".into()),
                                suspended: true,
                            },
                            SavedPane {
                                index: 1,
                                cwd: local_cwd.clone(),
                                command: "claude".into(),
                                active: false,
                                agent: Some(AgentKind::Claude),
                                resume_id: Some("cl-act-2".into()),
                                model: Some("opus".into()),
                                effort: Some("high".into()),
                                suspended: false,
                            },
                        ],
                    },
                    SavedWindow {
                        index: 1,
                        name: "codex-win".into(),
                        layout: String::new(),
                        active: false,
                        panes: vec![SavedPane {
                            index: 0,
                            cwd: local_cwd.clone(),
                            command: "codex".into(),
                            active: true,
                            agent: Some(AgentKind::Codex),
                            resume_id: Some("cx-act-3".into()),
                            model: Some("gpt-5".into()),
                            effort: Some("max".into()),
                            suspended: false,
                        }],
                    },
                ],
            }],
            zellij_sessions: Vec::new(),
        };

        // 1. Dry-run Preserve reflects per-pane suspended flags accurately.
        let dry_exec = Arc::new(MockTmuxExec {
            local: true,
            calls: Mutex::new(Vec::new()),
            fail_cwd: None,
            fail_all_new_session: false,
            next_pane: AtomicU64::new(0),
        });
        let tmux_dry = Tmux::with_transport(PathBuf::from("tmux"), None, dry_exec.clone());
        let dry_rep = tmux_dry
            .restore_snapshot(
                &snap,
                &RestoreOptions {
                    dry_run: true,
                    restore_mode: RestoreMode::Preserve,
                    ..RestoreOptions::default()
                },
            )
            .unwrap();
        assert_eq!(dry_rep.resumed_agents.len(), 3);
        assert!(dry_rep.resumed_agents[0].restored_suspended);
        assert!(!dry_rep.resumed_agents[1].restored_suspended);
        assert!(!dry_rep.resumed_agents[2].restored_suspended);

        // 2. Real Preserve: pane 1 uses respawn-pane -k waiter; panes 2 & 3 use send-keys.
        let preserve_exec = Arc::new(MockTmuxExec {
            local: true,
            calls: Mutex::new(Vec::new()),
            fail_cwd: None,
            fail_all_new_session: false,
            next_pane: AtomicU64::new(0),
        });
        let tmux_preserve =
            Tmux::with_transport(PathBuf::from("tmux"), None, preserve_exec.clone());
        let rep_preserve = tmux_preserve
            .restore_snapshot(&snap, &RestoreOptions::default())
            .unwrap();
        assert!(rep_preserve.warnings.is_empty());
        assert_eq!(rep_preserve.resumed_agents.len(), 3);
        assert!(rep_preserve.resumed_agents[0].restored_suspended);
        assert!(!rep_preserve.resumed_agents[1].restored_suspended);
        assert!(!rep_preserve.resumed_agents[2].restored_suspended);
        {
            let calls = preserve_exec.calls.lock().unwrap();
            let respawns: Vec<_> = calls
                .iter()
                .filter(|c| c.first().map(String::as_str) == Some("respawn-pane"))
                .collect();
            assert_eq!(respawns.len(), 1);
            assert!(respawns[0].contains(&"-k".to_string()));
            assert!(respawns[0].contains(&"%1".to_string()));
            assert!(respawns[0].contains(&"/bin/sh".to_string()));
            assert!(respawns[0].contains(&"-lc".to_string()));
            let send_literals: Vec<_> = calls
                .iter()
                .filter(|c| {
                    c.first().map(String::as_str) == Some("send-keys")
                        && c.contains(&"-l".to_string())
                })
                .collect();
            assert_eq!(send_literals.len(), 2);
            assert!(send_literals.iter().all(|c| c[2] != "%1"));
        }

        // 3. Real Suspended mode: ALL 3 panes use respawn-pane -k and ZERO send-keys calls occur.
        let susp_exec = Arc::new(MockTmuxExec {
            local: true,
            calls: Mutex::new(Vec::new()),
            fail_cwd: None,
            fail_all_new_session: false,
            next_pane: AtomicU64::new(0),
        });
        let tmux_susp = Tmux::with_transport(PathBuf::from("tmux"), None, susp_exec.clone());
        let rep_susp = tmux_susp
            .restore_snapshot(
                &snap,
                &RestoreOptions {
                    restore_mode: RestoreMode::Suspended,
                    ..RestoreOptions::default()
                },
            )
            .unwrap();
        assert_eq!(rep_susp.resumed_agents.len(), 3);
        assert!(rep_susp.resumed_agents.iter().all(|a| a.restored_suspended));
        {
            let calls = susp_exec.calls.lock().unwrap();
            assert_eq!(
                calls
                    .iter()
                    .filter(|c| c.first().map(String::as_str) == Some("respawn-pane"))
                    .count(),
                3
            );
            assert_eq!(
                calls
                    .iter()
                    .filter(|c| c.first().map(String::as_str) == Some("send-keys"))
                    .count(),
                0
            );
        }

        // 4. Real Active mode: ALL 3 panes use send-keys and ZERO respawn-pane calls occur.
        let act_exec = Arc::new(MockTmuxExec {
            local: true,
            calls: Mutex::new(Vec::new()),
            fail_cwd: None,
            fail_all_new_session: false,
            next_pane: AtomicU64::new(0),
        });
        let tmux_act = Tmux::with_transport(PathBuf::from("tmux"), None, act_exec.clone());
        let rep_act = tmux_act
            .restore_snapshot(
                &snap,
                &RestoreOptions {
                    restore_mode: RestoreMode::Active,
                    ..RestoreOptions::default()
                },
            )
            .unwrap();
        assert_eq!(rep_act.resumed_agents.len(), 3);
        assert!(rep_act.resumed_agents.iter().all(|a| !a.restored_suspended));
        {
            let calls = act_exec.calls.lock().unwrap();
            assert_eq!(
                calls
                    .iter()
                    .filter(|c| c.first().map(String::as_str) == Some("respawn-pane"))
                    .count(),
                0
            );
            assert_eq!(
                calls
                    .iter()
                    .filter(|c| c.first().map(String::as_str) == Some("send-keys")
                        && c.contains(&"-l".to_string()))
                    .count(),
                3
            );
        }

        // 5. Remote (non-local) preserves remote paths without local is_dir() check,
        //    and retries without `-c` + appends warnings when remote directory is missing.
        let remote_snap = TmuxBackupSnapshot {
            v: BACKUP_VERSION,
            created_ms: 2000,
            active_session: Some("gpu-work".into()),
            sessions: vec![SavedSession {
                name: "gpu-work".into(),
                active_window_index: 0,
                windows: vec![
                    SavedWindow {
                        index: 0,
                        name: "remote-ok".into(),
                        layout: String::new(),
                        active: true,
                        panes: vec![
                            SavedPane {
                                index: 0,
                                cwd: "/remote/only/project".into(),
                                command: "codex".into(),
                                active: true,
                                agent: Some(AgentKind::Codex),
                                resume_id: Some("cx-rem-1".into()),
                                suspended: true,
                                ..Default::default()
                            },
                            SavedPane {
                                index: 1,
                                cwd: "/remote/gone/dir".into(),
                                command: "codex".into(),
                                active: false,
                                agent: Some(AgentKind::Codex),
                                resume_id: Some("cx-rem-2".into()),
                                suspended: false,
                                ..Default::default()
                            },
                        ],
                    },
                    SavedWindow {
                        index: 1,
                        name: "remote-missing-win".into(),
                        layout: String::new(),
                        active: false,
                        panes: vec![SavedPane {
                            index: 0,
                            cwd: "/remote/gone/dir".into(),
                            command: "claude".into(),
                            active: true,
                            agent: Some(AgentKind::Claude),
                            resume_id: Some("cl-rem-3".into()),
                            suspended: true,
                            ..Default::default()
                        }],
                    },
                ],
            }],
            zellij_sessions: Vec::new(),
        };

        let remote_exec = Arc::new(MockTmuxExec {
            local: false,
            calls: Mutex::new(Vec::new()),
            fail_cwd: Some("/remote/gone/dir".into()),
            fail_all_new_session: false,
            next_pane: AtomicU64::new(0),
        });
        let tmux_remote = Tmux::with_transport(PathBuf::from("tmux"), None, remote_exec.clone());
        let rep_remote = tmux_remote
            .restore_snapshot(&remote_snap, &RestoreOptions::default())
            .unwrap();
        assert_eq!(rep_remote.restored_sessions, vec!["gpu-work"]);
        assert_eq!(rep_remote.resumed_agents.len(), 3);
        // Remote valid path preserved intact in Codex `-C` and NOT replaced with local $HOME!
        assert!(
            rep_remote.resumed_agents[0]
                .command
                .contains("'/remote/only/project'"),
            "{:?}",
            rep_remote.resumed_agents[0]
        );
        // Missing remote dir fell back without `-c` (no broken `-C /remote/gone/dir` on Codex) and emitted warnings.
        assert!(
            !rep_remote.resumed_agents[1]
                .command
                .contains("/remote/gone/dir"),
            "{:?}",
            rep_remote.resumed_agents[1]
        );
        assert_eq!(rep_remote.warnings.len(), 2, "{:?}", rep_remote.warnings);
        assert!(rep_remote
            .warnings
            .iter()
            .all(|w| w.contains("/remote/gone/dir")));
        {
            let calls = remote_exec.calls.lock().unwrap();
            // First pane preserved `/remote/only/project` on both new-session and respawn-pane.
            assert!(calls.iter().any(|c| {
                c.first().map(String::as_str) == Some("new-session")
                    && c.windows(2)
                        .any(|w| w[0] == "-c" && w[1] == "/remote/only/project")
            }));
            assert!(calls.iter().any(|c| {
                c.first().map(String::as_str) == Some("respawn-pane")
                    && c.windows(2)
                        .any(|w| w[0] == "-c" && w[1] == "/remote/only/project")
            }));
            // Missing dir triggered retry without `-c` on split-window and new-window.
            assert!(calls.iter().any(|c| {
                c.first().map(String::as_str) == Some("split-window") && !c.contains(&"-c".into())
            }));
            assert!(calls.iter().any(|c| {
                c.first().map(String::as_str) == Some("new-window") && !c.contains(&"-c".into())
            }));
        }

        // 6. Non-cwd failure (where retry without `-c` also fails) propagates Err cleanly without spurious warning.
        let fail_exec = Arc::new(MockTmuxExec {
            local: false,
            calls: Mutex::new(Vec::new()),
            fail_cwd: None,
            fail_all_new_session: true,
            next_pane: AtomicU64::new(0),
        });
        let tmux_fail = Tmux::with_transport(PathBuf::from("tmux"), None, fail_exec);
        let err = tmux_fail
            .restore_snapshot(&remote_snap, &RestoreOptions::default())
            .unwrap_err();
        assert!(err.to_string().contains("duplicate session"), "{err}");

        let _ = fs::remove_dir_all(&local_dir);
    }
}
