//! Non-invasive, reversible hook + MCP install/uninstall planner and applier (contracts §3 & §3.1).
//!
//! Hard invariants:
//! - Never touch `~/.codex/config.toml` (preserves user `notify`, Computer Use, etc.).
//! - Preserve every non-starfane hook entry (e.g., `PostToolUse` `fix-after-edit.sh`).
//! - Backup every modified file before atomic write, re-parse after write, rollback on failure.

use crate::error::AdapterError;
use serde::Serialize;
use serde_json::{json, Map, Value};
use starfane_proto::{id::now_ms, AgentKind};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const CLAUDE_EVENTS: &[&str] = &[
    "SessionStart",
    "UserPromptSubmit",
    "PermissionRequest",
    "Notification",
    "Stop",
    "StopFailure",
    "SubagentStart",
    "SubagentStop",
    "SessionEnd",
];

const CODEX_EVENTS: &[&str] = &[
    "SessionStart",
    "UserPromptSubmit",
    "PermissionRequest",
    "Stop",
    "Interrupt",
    "SubagentStart",
    "SubagentStop",
    "SessionEnd",
];

const AGY_FLAT_EVENTS: &[&str] = &["SessionStart", "PreInvocation", "Stop"];
const AGY_TOOL_EVENTS: &[&str] = &["PreToolUse", "PostToolUse"];
const AGY_TOOL_MATCHER: &str = "run_command|write_file|edit_file";
const AGY_HOOK_GROUP_KEY: &str = "starfane";
const COLLAB_BEGIN: &str = "<!-- starfane:collab:begin -->";
const COLLAB_END: &str = "<!-- starfane:collab:end -->";
const AGY_DISK_GUARD_BEGIN: &str = "<!-- starfane:agy-disk-guard:begin -->";
const AGY_DISK_GUARD_END: &str = "<!-- starfane:agy-disk-guard:end -->";
const STARFANE_AGY_DISK_GUARD_BLOCK: &str = "\
<!-- starfane:agy-disk-guard:begin -->
## AGY SSD Write-Amplification Guard (Auto-Managed by Starfane)
- **Avoid `LogProgress` O(N²) disk burn**: Never let a background or daemon `run_command` task continuously stream large stdout/stderr (>1 MB) into `agy` task logs (`task-*.log` is rewritten in full on every update).
  - For long-running or high-output commands (training loops, builds, full test suites, dev servers, `tail -f`, remote log streams), redirect output to a file (e.g. `cmd > /tmp/run.log 2>&1` and inspect with `tail -n 100`) or launch them in a dedicated `tmux` window instead of `run_command(IsDaemon=true)`.
- **Avoid SQLite WAL bloat**: Keep long sessions bounded—use `/compact` or open a fresh session once a conversation grows large, and avoid repetitive short-lived `agy --print` polling loops.
<!-- starfane:agy-disk-guard:end -->";
const STARFANE_COLLAB_BLOCK: &str = "\
<!-- starfane:collab:begin -->
## Starfane Cross-Agent Collaboration (Auto-Managed)
- Whenever the user asks to hand off work, forward context/incident reports to, consult, or have another agent/model (e.g. `claude`, `codex`, `agy`, `opus`, `sonnet`, `gpt-5`, `gemini-2.5-pro`, or another pane/host) review or continue work: **NEVER ask the user to copy-paste**, **NEVER manually craft a paste block for the user to forward**, and **NEVER ask the user to SSH or paste remote files**.
- Directly call the `starfane` MCP tools instead (across local, SSH, peer, and bridge hosts):
  1. Call `list_sessions` (optionally filtered by `project` or `host_id`) to locate an active peer (prefer non-ended, non-suspended, and prefer reusing an already-idle peer in the same project/host before opening new windows). Use `list_hosts` to inspect configured nodes, `[agents]` host policies, and active Mutagen sync mappings.
  2. Only if no suitable awake idle session exists (or parallel isolation is required), call `spawn_session` (`agent`, optional `host_id`, `model`, `effort`, `project_root`; pass `reuse_idle=true` when unsure). Remote hosts have separate filesystems from your local cwd (`project_root` maps through active syncs when available).
  3. Inspect remote/peer session workspaces read-only with `session_files`, `read_session_file`, and `session_git_diff` instead of raw SSH commands.
  4. Call `create_handoff` with `to: { session_id }`, full structured context in `body_md`, repo-relative `refs`, a concise `summary`, `intent` (`review` / `ask` / `continue` / `implement` / `fyi`), `mode` (`read_only` / `write`), and optional `include_diff=true` when cross-host diff context helps. Ad-hoc reviews (outside a formal pipeline) do NOT require `self_test`.
  5. Report the `handoff_id`, target (`host_id` / `tmux_target` / `model`), and `delivery.status` back to the user.
- When woken by a `starfane:` handoff pointer, immediately call `read_inbox`, call `ack_handoff(status=\"acked\")` before starting work, and call `ack_handoff(status=\"done\")` when finished.
<!-- starfane:collab:end -->";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Scope {
    User,
    Project(PathBuf),
}

#[derive(Debug, Clone)]
pub struct InstallOptions {
    pub scope: Scope,
    pub dry_run: bool,
    /// Absolute path to the `starfane` binary written into hook commands.
    pub starfane_bin: PathBuf,
    /// Default `false`; when `true`, adds side-effecting `PreToolUse`/`PostToolUse` hooks for agy.
    pub agy_permission_heuristic: bool,
    /// Default `true`; adds official CLI commands to register `starfane` MCP server.
    pub register_mcp: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FileChange {
    pub path: PathBuf,
    pub before: Option<String>,
    pub after: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct InstallPlan {
    pub agent: AgentKind,
    pub file_changes: Vec<FileChange>,
    /// Official CLI commands for MCP registration / removal.
    pub commands: Vec<Vec<String>>,
    /// Operator notes (e.g., Codex hook trust hash guidance).
    pub notes: Vec<String>,
}

/// Return the hook configuration path for `(agent, home, scope)` per contracts §3.1.
pub fn hook_config_path(agent: AgentKind, home: &Path, scope: &Scope) -> PathBuf {
    match (agent, scope) {
        (AgentKind::Claude, Scope::User) => home.join(".claude").join("settings.json"),
        (AgentKind::Claude, Scope::Project(root)) => {
            root.join(".claude").join("settings.local.json")
        }
        (AgentKind::Codex, Scope::User) => home.join(".codex").join("hooks.json"),
        (AgentKind::Codex, Scope::Project(root)) => root.join(".codex").join("hooks.json"),
        (AgentKind::Agy, Scope::User) => home.join(".gemini").join("config").join("hooks.json"),
        (AgentKind::Agy, Scope::Project(root)) => root.join(".agents").join("hooks.json"),
        (AgentKind::Dsh, Scope::User) => home.join(".dsh").join("starfane-hooks.json"),
        (AgentKind::Dsh, Scope::Project(root)) => root.join(".dsh").join("starfane-hooks.json"),
        (AgentKind::Shell, Scope::User) => home.join(".starfane").join("shell-hooks.json"),
        (AgentKind::Shell, Scope::Project(root)) => root.join(".starfane").join("shell-hooks.json"),
    }
}

/// Return the managed global instruction file path for `(agent, home, scope)`.
///
/// Project scope intentionally returns `None` so `starfane install` never mutates
/// repository-tracked `AGENTS.md` / `CLAUDE.md` files.
pub fn instructions_path(agent: AgentKind, home: &Path, scope: &Scope) -> Option<PathBuf> {
    match (agent, scope) {
        (AgentKind::Agy, Scope::User) => Some(home.join(".gemini").join("AGENTS.md")),
        (AgentKind::Claude, Scope::User) => Some(home.join(".claude").join("CLAUDE.md")),
        (AgentKind::Codex, Scope::User) => Some(home.join(".codex").join("AGENTS.md")),
        (AgentKind::Dsh, Scope::User) => Some(home.join(".dsh").join("AGENTS.md")),
        _ => None,
    }
}

/// Compute a non-invasive install plan for `agent` without mutating disk.
pub fn install_plan(
    agent: AgentKind,
    home: &Path,
    opts: &InstallOptions,
) -> Result<InstallPlan, AdapterError> {
    if agent.is_shell() {
        return Err(AdapterError::InvalidInput(
            "shell panes do not support hooks or MCP registration".into(),
        ));
    }
    let path = hook_config_path(agent, home, &opts.scope);
    let (before, mut root) = read_json_object(&path)?;

    let marker_prefix = starfane_command_prefix(&opts.starfane_bin);
    match agent {
        AgentKind::Claude => {
            upsert_grouped_hooks(
                &mut root,
                CLAUDE_EVENTS,
                agent,
                &opts.starfane_bin,
                &marker_prefix,
            )?;
        }
        AgentKind::Codex => {
            upsert_grouped_hooks(
                &mut root,
                CODEX_EVENTS,
                agent,
                &opts.starfane_bin,
                &marker_prefix,
            )?;
        }
        AgentKind::Agy => {
            upsert_agy_hooks(&mut root, &opts.starfane_bin, opts.agy_permission_heuristic);
        }
        AgentKind::Dsh => {
            root.insert(
                "starfane".to_string(),
                serde_json::json!({
                    "bridge": "acp",
                    "managed_by": "starfane",
                    "mcp": opts.register_mcp
                }),
            );
        }
        AgentKind::Shell => {
            return Err(AdapterError::InvalidInput(
                "shell panes do not support hooks or MCP registration".into(),
            ));
        }
    }

    let after = Some(format_pretty_json(&Value::Object(root))?);
    let mut file_changes = Vec::new();
    if before != after {
        file_changes.push(FileChange {
            path,
            before,
            after,
        });
    }

    if let Some(instr_path) = instructions_path(agent, home, &opts.scope) {
        let instr_before = read_optional_text(&instr_path)?;
        let mut next = upsert_managed_block_delimited(
            instr_before.as_deref(),
            COLLAB_BEGIN,
            COLLAB_END,
            STARFANE_COLLAB_BLOCK,
        );
        if agent == AgentKind::Agy {
            next = upsert_managed_block_delimited(
                Some(&next),
                AGY_DISK_GUARD_BEGIN,
                AGY_DISK_GUARD_END,
                STARFANE_AGY_DISK_GUARD_BLOCK,
            );
        }
        let instr_after = Some(next);
        if instr_before != instr_after {
            file_changes.push(FileChange {
                path: instr_path,
                before: instr_before,
                after: instr_after,
            });
        }
    }

    let commands = if opts.register_mcp {
        vec![mcp_add_command(agent, &opts.scope, &opts.starfane_bin)]
    } else {
        Vec::new()
    };

    let mut notes = Vec::new();
    if agent == AgentKind::Codex {
        notes.push(
            "Codex enforces SHA-256 hook trust ([hooks.state] in ~/.codex/config.toml). \
             Approve the new starfane hook entries on next Codex launch (starfane never edits config.toml `notify`)."
                .to_string(),
        );
        notes.push(
            "Optional for multi-pane Codex MCP: add `env_vars = [\"TMUX_PANE\", \"TMUX\", \"ZELLIJ_PANE_ID\", \"ZELLIJ_SESSION_NAME\"]` \
             under `[mcp_servers.starfane]` in ~/.codex/config.toml (starfane also falls back to PID-tree pane resolution automatically)."
                .to_string(),
        );
    }
    if agent == AgentKind::Agy && opts.agy_permission_heuristic {
        notes.push(
            "Enabled opt-in agy PreToolUse/PostToolUse hooks (matcher: run_command|write_file|edit_file) \
             for permission-wait heuristics."
                .to_string(),
        );
    }

    Ok(InstallPlan {
        agent,
        file_changes,
        commands,
        notes,
    })
}

/// Compute an uninstall plan removing only starfane-owned hook entries and MCP registration.
pub fn uninstall_plan(
    agent: AgentKind,
    home: &Path,
    scope: &Scope,
    starfane_bin: &Path,
) -> Result<InstallPlan, AdapterError> {
    if agent.is_shell() {
        return Err(AdapterError::InvalidInput(
            "shell panes do not support hooks or MCP registration".into(),
        ));
    }
    let path = hook_config_path(agent, home, scope);
    let (before, mut root) = read_json_object(&path)?;

    let mut file_changes = Vec::new();
    if before.is_some() {
        let marker_prefix = starfane_command_prefix(starfane_bin);
        match agent {
            AgentKind::Claude | AgentKind::Codex => {
                remove_grouped_hooks(&mut root, &marker_prefix);
            }
            AgentKind::Agy | AgentKind::Dsh | AgentKind::Shell => {
                root.remove(AGY_HOOK_GROUP_KEY);
            }
        }

        let after = if root.is_empty() {
            None
        } else {
            Some(format_pretty_json(&Value::Object(root))?)
        };

        if before != after {
            file_changes.push(FileChange {
                path,
                before,
                after,
            });
        }
    }

    if let Some(instr_path) = instructions_path(agent, home, scope) {
        if let Some(instr_before) = read_optional_text(&instr_path)? {
            let after_collab =
                remove_managed_block_delimited(&instr_before, COLLAB_BEGIN, COLLAB_END);
            let instr_after = if agent == AgentKind::Agy {
                match after_collab {
                    Some(ref s) => {
                        let stripped = remove_managed_block_delimited(
                            s,
                            AGY_DISK_GUARD_BEGIN,
                            AGY_DISK_GUARD_END,
                        );
                        if stripped.is_some() {
                            stripped
                        } else if s.contains(AGY_DISK_GUARD_BEGIN) {
                            None
                        } else {
                            Some(s.clone())
                        }
                    }
                    None => {
                        if instr_before.contains(COLLAB_BEGIN) {
                            None
                        } else {
                            remove_managed_block_delimited(
                                &instr_before,
                                AGY_DISK_GUARD_BEGIN,
                                AGY_DISK_GUARD_END,
                            )
                        }
                    }
                }
            } else {
                after_collab
            };
            let changed = if instr_after.is_none() {
                instr_before.contains(COLLAB_BEGIN)
                    || (agent == AgentKind::Agy && instr_before.contains(AGY_DISK_GUARD_BEGIN))
            } else {
                Some(instr_before.as_str()) != instr_after.as_deref()
            };
            if changed {
                file_changes.push(FileChange {
                    path: instr_path,
                    before: Some(instr_before),
                    after: instr_after,
                });
            }
        }
    }

    let commands = vec![mcp_remove_command(agent, scope)];

    Ok(InstallPlan {
        agent,
        file_changes,
        commands,
        notes: Vec::new(),
    })
}

/// Apply an [`InstallPlan`] with full backup, atomic writes, JSON verification, and rollback on failure.
pub fn apply_plan(plan: &InstallPlan, backups_root: &Path) -> Result<PathBuf, AdapterError> {
    let backup_dir = backups_root.join(now_ms().to_string());
    fs::create_dir_all(&backup_dir).map_err(|e| AdapterError::io(backup_dir.clone(), e))?;

    // Track applied changes so we can roll back if write/re-parse fails.
    let mut backups: Vec<(PathBuf, Option<PathBuf>)> = Vec::new();

    for change in &plan.file_changes {
        let backup_copy = if change.path.exists() {
            let rel = change.path.strip_prefix("/").unwrap_or(&change.path);
            let dst = backup_dir.join(rel);
            if let Some(parent) = dst.parent() {
                fs::create_dir_all(parent)
                    .map_err(|e| AdapterError::io(parent.to_path_buf(), e))?;
            }
            fs::copy(&change.path, &dst).map_err(|e| AdapterError::io(change.path.clone(), e))?;
            Some(dst)
        } else {
            None
        };
        backups.push((change.path.clone(), backup_copy));

        if let Err(err) = apply_single_change(change) {
            rollback_changes(&backups);
            return Err(err);
        }
    }

    for argv in &plan.commands {
        let Some((prog, args)) = argv.split_first() else {
            continue;
        };
        let output = Command::new(prog)
            .args(args)
            .output()
            .map_err(|e| AdapterError::io(None, e))?;
        if !output.status.success() {
            return Err(AdapterError::CommandFailed {
                cmd: argv.join(" "),
                status: output.status.code(),
                stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            });
        }
    }

    Ok(backup_dir)
}

fn apply_single_change(change: &FileChange) -> Result<(), AdapterError> {
    match &change.after {
        Some(content) => {
            if let Some(parent) = change.path.parent() {
                fs::create_dir_all(parent)
                    .map_err(|e| AdapterError::io(parent.to_path_buf(), e))?;
            }
            let tmp_name = format!(
                ".{}.starfane.tmp.{}",
                change
                    .path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("config"),
                std::process::id()
            );
            let tmp_path = change
                .path
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .join(tmp_name);

            fs::write(&tmp_path, content.as_bytes())
                .map_err(|e| AdapterError::io(tmp_path.clone(), e))?;
            fs::rename(&tmp_path, &change.path)
                .map_err(|e| AdapterError::io(change.path.clone(), e))?;

            // Read back written file to guarantee integrity (parse JSON when applicable).
            let reread = fs::read_to_string(&change.path)
                .map_err(|e| AdapterError::io(change.path.clone(), e))?;
            if change.path.extension().and_then(|e| e.to_str()) == Some("json") {
                let _: Value = serde_json::from_str(&reread)
                    .map_err(|e| AdapterError::json(change.path.clone(), e))?;
            } else if reread != *content {
                return Err(AdapterError::io(change.path.clone(), io_mismatch_error()));
            }
            Ok(())
        }
        None => {
            if change.path.exists() {
                fs::remove_file(&change.path)
                    .map_err(|e| AdapterError::io(change.path.clone(), e))?;
            }
            Ok(())
        }
    }
}

fn rollback_changes(backups: &[(PathBuf, Option<PathBuf>)]) {
    for (target, backup) in backups.iter().rev() {
        match backup {
            Some(src) => {
                let _ = fs::copy(src, target);
            }
            None => {
                let _ = fs::remove_file(target);
            }
        }
    }
}

fn read_json_object(path: &Path) -> Result<(Option<String>, Map<String, Value>), AdapterError> {
    if !path.exists() {
        return Ok((None, Map::new()));
    }
    let raw = fs::read_to_string(path).map_err(|e| AdapterError::io(path.to_path_buf(), e))?;
    if raw.trim().is_empty() {
        return Ok((Some(raw), Map::new()));
    }
    let val: Value =
        serde_json::from_str(&raw).map_err(|e| AdapterError::json(path.to_path_buf(), e))?;
    let obj = val
        .as_object()
        .cloned()
        .ok_or_else(|| AdapterError::json(path.to_path_buf(), "expected top-level JSON object"))?;
    Ok((Some(raw), obj))
}

fn format_pretty_json(v: &Value) -> Result<String, AdapterError> {
    let mut s = serde_json::to_string_pretty(v).map_err(|e| AdapterError::json(None, e))?;
    s.push('\n');
    Ok(s)
}

pub(crate) fn starfane_command_prefix(starfane_bin: &Path) -> String {
    format!("{} emit --agent ", starfane_bin.display())
}

fn upsert_grouped_hooks(
    root: &mut Map<String, Value>,
    events: &[&str],
    agent: AgentKind,
    starfane_bin: &Path,
    marker_prefix: &str,
) -> Result<(), AdapterError> {
    let hooks_val = root
        .entry("hooks".to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    let hooks_obj = hooks_val
        .as_object_mut()
        .ok_or_else(|| AdapterError::json(None, "`hooks` field must be a JSON object"))?;

    for &event in events {
        let cmd = format!(
            "{} emit --agent {} --event {event}",
            starfane_bin.display(),
            agent.as_str()
        );
        let starfane_entry = json!({
            "hooks": [
                {
                    "type": "command",
                    "command": cmd,
                    "async": true,
                    "timeout": 5
                }
            ]
        });

        let arr_val = hooks_obj
            .entry(event.to_string())
            .or_insert_with(|| Value::Array(Vec::new()));
        let arr = arr_val.as_array_mut().ok_or_else(|| {
            AdapterError::json(None, format!("`hooks.{event}` must be a JSON array"))
        })?;

        arr.retain(|entry| !is_starfane_grouped_entry(entry, marker_prefix));
        arr.push(starfane_entry);
    }
    Ok(())
}

fn remove_grouped_hooks(root: &mut Map<String, Value>, marker_prefix: &str) {
    let Some(hooks_obj) = root.get_mut("hooks").and_then(Value::as_object_mut) else {
        return;
    };

    let mut empty_events = Vec::new();
    for (event, val) in hooks_obj.iter_mut() {
        if let Some(arr) = val.as_array_mut() {
            arr.retain(|entry| !is_starfane_grouped_entry(entry, marker_prefix));
            if arr.is_empty() {
                empty_events.push(event.clone());
            }
        }
    }
    for event in empty_events {
        hooks_obj.remove(&event);
    }

    if hooks_obj.is_empty() {
        root.remove("hooks");
    }
}

fn io_mismatch_error() -> std::io::Error {
    std::io::Error::other("read-back content mismatch after atomic write")
}

fn read_optional_text(path: &Path) -> Result<Option<String>, AdapterError> {
    if !path.exists() {
        return Ok(None);
    }
    fs::read_to_string(path)
        .map(Some)
        .map_err(|e| AdapterError::io(path.to_path_buf(), e))
}

fn upsert_managed_block_delimited(
    existing: Option<&str>,
    begin: &str,
    end_marker: &str,
    block: &str,
) -> String {
    let trimmed_block = block.trim_end_matches('\n');
    if let Some(raw) = existing {
        if let Some(start) = raw.find(begin) {
            if let Some(rel_end) = raw[start..].find(end_marker) {
                let end = start + rel_end + end_marker.len();
                let mut out = String::with_capacity(raw.len() + trimmed_block.len());
                out.push_str(&raw[..start]);
                out.push_str(trimmed_block);
                out.push_str(&raw[end..]);
                if !out.ends_with('\n') {
                    out.push('\n');
                }
                return out;
            }
        }
        if !raw.trim().is_empty() {
            if raw.ends_with("\n\n") {
                return format!("{raw}{trimmed_block}\n");
            }
            if raw.ends_with('\n') {
                return format!("{raw}\n{trimmed_block}\n");
            }
            return format!("{raw}\n\n{trimmed_block}\n");
        }
    }
    format!("{trimmed_block}\n")
}

fn remove_managed_block_delimited(raw: &str, begin: &str, end_marker: &str) -> Option<String> {
    let start = raw.find(begin)?;
    let rel_end = raw[start..].find(end_marker)?;
    let end = start + rel_end + end_marker.len();
    let before = &raw[..start];
    let after_raw = &raw[end..];
    let after = after_raw
        .strip_prefix("\r\n")
        .or_else(|| after_raw.strip_prefix('\n'))
        .unwrap_or(after_raw);

    if before.trim().is_empty() && after.trim().is_empty() {
        return None;
    }
    if after.is_empty() {
        if let Some(stripped) = before.strip_suffix("\n\n") {
            return Some(format!("{stripped}\n"));
        }
        if let Some(stripped) = before.strip_suffix("\r\n\r\n") {
            return Some(format!("{stripped}\r\n"));
        }
        return Some(before.to_string());
    }
    if before.trim().is_empty() {
        return Some(after.trim_start_matches(['\r', '\n']).to_string());
    }
    let clean_before = before.trim_end_matches(['\r', '\n']);
    let clean_after = after.trim_start_matches(['\r', '\n']);
    Some(format!("{clean_before}\n\n{clean_after}"))
}

pub(crate) fn is_starfane_grouped_entry(entry: &Value, marker_prefix: &str) -> bool {
    let Some(handlers) = entry.get("hooks").and_then(Value::as_array) else {
        return false;
    };
    handlers.iter().any(|h| {
        h.get("command")
            .and_then(Value::as_str)
            .is_some_and(|c| is_starfane_hook_command(c, marker_prefix))
    })
}

fn is_starfane_hook_command(cmd: &str, marker_prefix: &str) -> bool {
    if cmd.starts_with(marker_prefix) {
        return true;
    }
    let Some((bin_part, _)) = cmd.split_once(" emit --agent ") else {
        return false;
    };
    let unquoted = bin_part.trim().trim_matches('"').trim_matches('\'');
    Path::new(unquoted)
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|name| name == "starfane")
}

fn upsert_agy_hooks(
    root: &mut Map<String, Value>,
    starfane_bin: &Path,
    permission_heuristic: bool,
) {
    let mut group = Map::new();
    for &event in AGY_FLAT_EVENTS {
        let cmd = format!(
            "{} emit --agent agy --event {event}",
            starfane_bin.display()
        );
        group.insert(
            event.to_string(),
            json!([
                {
                    "type": "command",
                    "command": cmd,
                    "timeout": 5
                }
            ]),
        );
    }

    if permission_heuristic {
        for &event in AGY_TOOL_EVENTS {
            let cmd = format!(
                "{} emit --agent agy --event {event}",
                starfane_bin.display()
            );
            group.insert(
                event.to_string(),
                json!([
                    {
                        "matcher": AGY_TOOL_MATCHER,
                        "hooks": [
                            {
                                "type": "command",
                                "command": cmd,
                                "timeout": 5
                            }
                        ]
                    }
                ]),
            );
        }
    }

    root.insert(AGY_HOOK_GROUP_KEY.to_string(), Value::Object(group));
}

fn mcp_add_command(agent: AgentKind, scope: &Scope, starfane_bin: &Path) -> Vec<String> {
    let bin = starfane_bin.display().to_string();
    match agent {
        AgentKind::Claude => {
            let scope_flag = match scope {
                Scope::User => "user",
                Scope::Project(_) => "project",
            };
            vec![
                "claude".into(),
                "mcp".into(),
                "add".into(),
                "-s".into(),
                scope_flag.into(),
                "starfane".into(),
                "--".into(),
                bin,
                "mcp".into(),
                "--agent".into(),
                "claude".into(),
            ]
        }
        AgentKind::Codex => vec![
            "codex".into(),
            "mcp".into(),
            "add".into(),
            "starfane".into(),
            "--".into(),
            bin,
            "mcp".into(),
            "--agent".into(),
            "codex".into(),
        ],
        AgentKind::Agy => vec![
            "agy".into(),
            "mcp".into(),
            "add".into(),
            "starfane".into(),
            "--".into(),
            bin,
            "mcp".into(),
            "--agent".into(),
            "agy".into(),
        ],
        AgentKind::Dsh | AgentKind::Shell => Vec::new(),
    }
}

fn mcp_remove_command(agent: AgentKind, scope: &Scope) -> Vec<String> {
    match agent {
        AgentKind::Claude => {
            let scope_flag = match scope {
                Scope::User => "user",
                Scope::Project(_) => "project",
            };
            vec![
                "claude".into(),
                "mcp".into(),
                "remove".into(),
                "-s".into(),
                scope_flag.into(),
                "starfane".into(),
            ]
        }
        AgentKind::Codex => vec![
            "codex".into(),
            "mcp".into(),
            "remove".into(),
            "starfane".into(),
        ],
        AgentKind::Agy => vec![
            "agy".into(),
            "mcp".into(),
            "remove".into(),
            "starfane".into(),
        ],
        AgentKind::Dsh | AgentKind::Shell => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::STARFANE_COLLAB_BLOCK;

    #[test]
    fn collab_block_scrubs_internal_nicknames_and_teaches_cross_node_mcp() {
        let lower = STARFANE_COLLAB_BLOCK.to_ascii_lowercase();
        assert!(!lower.contains("carbon"));
        assert!(!lower.contains("neon"));
        for required in [
            "list_sessions",
            "list_hosts",
            "spawn_session",
            "host_id",
            "session_files",
            "read_session_file",
            "session_git_diff",
            "create_handoff",
            "include_diff",
            "read_inbox",
            "ack_handoff",
        ] {
            assert!(
                STARFANE_COLLAB_BLOCK.contains(required),
                "STARFANE_COLLAB_BLOCK missing {required}"
            );
        }
    }

    #[test]
    fn agy_install_adds_disk_guard_and_uninstall_preserves_user_rules() {
        let dir = std::env::temp_dir().join(format!(
            "starfane-install-guard-{}",
            starfane_proto::id::new_id("T")
        ));
        let gem_dir = dir.join(".gemini");
        std::fs::create_dir_all(&gem_dir).unwrap();
        let agents_md = gem_dir.join("AGENTS.md");
        std::fs::write(&agents_md, "# My Rules\nKeep it clean.\n").unwrap();

        let opts = super::InstallOptions {
            scope: super::Scope::User,
            dry_run: true,
            starfane_bin: std::path::PathBuf::from("/usr/local/bin/starfane"),
            agy_permission_heuristic: false,
            register_mcp: false,
        };
        let plan = super::install_plan(super::AgentKind::Agy, &dir, &opts).unwrap();
        let md_change = plan
            .file_changes
            .iter()
            .find(|c| c.path == agents_md)
            .expect("AGENTS.md change");
        let after = md_change.after.as_deref().unwrap();
        assert!(after.contains("# My Rules"));
        assert!(after.contains(super::COLLAB_BEGIN));
        assert!(after.contains(super::AGY_DISK_GUARD_BEGIN));

        // Non-AGY agents must NOT receive the AGY-specific disk guard.
        let claude_plan = super::install_plan(super::AgentKind::Claude, &dir, &opts).unwrap();
        let claude_md = claude_plan
            .file_changes
            .iter()
            .find(|c| c.path.ends_with("CLAUDE.md"))
            .unwrap();
        assert!(!claude_md
            .after
            .as_deref()
            .unwrap()
            .contains(super::AGY_DISK_GUARD_BEGIN));

        // Uninstall must strip both managed blocks while keeping user rules intact.
        std::fs::write(&agents_md, after).unwrap();
        let uplan = super::uninstall_plan(
            super::AgentKind::Agy,
            &dir,
            &super::Scope::User,
            std::path::Path::new("/usr/local/bin/starfane"),
        )
        .unwrap();
        let uchange = uplan
            .file_changes
            .iter()
            .find(|c| c.path == agents_md)
            .expect("uninstall AGENTS.md change");
        let restored = uchange.after.as_deref().unwrap();
        assert!(restored.contains("# My Rules"));
        assert!(restored.contains("Keep it clean."));
        assert!(!restored.contains(super::COLLAB_BEGIN));
        assert!(!restored.contains(super::AGY_DISK_GUARD_BEGIN));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
