//! Read-only Git status & unified diff inspector for local and SSH sessions.
//!
//! Security invariants:
//! - Strictly read-only (`git --no-optional-locks` + `GIT_TERMINAL_PROMPT=0` so `.git/index.lock`
//!   is never touched and credentials are never prompted).
//! - Optional `?file=` filter is validated to contain only normal relative path components
//!   (no `..`, leading `/`, leading `-`, `\`, or NUL bytes) and is always passed after `--`.
//! - Untracked (`??`) file previews verify canonical path containment inside `repo_root`
//!   (preventing symlink escape) and enforce per-file (`<= 16 KiB`) and total (`<= 512 KiB`) caps.
//! - All UTF-8 string truncations snap to valid `is_char_boundary` offsets so multi-byte CJK/emoji
//!   content never panics.

use super::{lock, strip_host_colon_prefix, Core};
use crate::config::NodeKindConfig;
use serde::Deserialize;
use starfane_proto::*;
use starfane_tmux::{ExecTransport, SshExec, REMOTE_SHELL_ENV_BOOTSTRAP};
use std::collections::{BTreeMap, HashSet};
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

/// Default unified diff context lines (`-U3`).
pub const DEFAULT_DIFF_CONTEXT: usize = 3;
/// Maximum unified diff context lines accepted via `?context=`.
pub const MAX_DIFF_CONTEXT: usize = 20;
/// Per-file byte cap for untracked (`??`) text file previews (`16 KiB`).
pub const MAX_UNTRACKED_FILE_BYTES: usize = 16 * 1024;
/// Total byte cap across all untracked (`??`) previews in one response (`512 KiB`).
pub const MAX_UNTRACKED_TOTAL_BYTES: usize = 512 * 1024;
/// Maximum raw `git diff` stdout captured before marking the response truncated (`1.5 MiB`).
const MAX_DIFF_STDOUT_BYTES: usize = 1_536 * 1024;
/// Maximum number of untracked files listed in one diff payload.
const MAX_UNTRACKED_FILES: usize = 200;
/// Maximum lines emitted for a single file's hunks to keep browser DOM responsive.
const MAX_LINES_PER_FILE: usize = 4_000;
/// Maximum UTF-8 bytes per single diff line (protects UI from minified 1-line bundles).
const MAX_LINE_BYTES: usize = 4_096;
/// Hard timeout per local git command.
const LOCAL_GIT_TIMEOUT: Duration = Duration::from_secs(5);
/// Hard timeout for single-round-trip remote SSH git diff collection.
pub(crate) const REMOTE_GIT_TIMEOUT: Duration = Duration::from_secs(6);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitDiffQuery {
    pub file: Option<String>,
    pub context: usize,
    pub stat_only: bool,
    pub exclude_secrets: bool,
}

impl Default for GitDiffQuery {
    fn default() -> Self {
        Self {
            file: None,
            context: DEFAULT_DIFF_CONTEXT,
            stat_only: false,
            exclude_secrets: false,
        }
    }
}

pub type GitDiffSummary = SessionGitDiffSummary;
pub type GitDiffLine = SessionGitDiffLine;
pub type GitDiffHunk = SessionGitDiffHunk;
pub type GitDiffFile = SessionGitDiffFile;
pub type GitDiffResponse = SessionGitDiffResponse;

pub fn not_git_repo_response(
    session_id: impl Into<String>,
    host_id: impl Into<String>,
) -> SessionGitDiffResponse {
    SessionGitDiffResponse {
        session_id: session_id.into(),
        host_id: host_id.into(),
        is_git_repo: false,
        repo_root: None,
        branch: None,
        summary: SessionGitDiffSummary::default(),
        files: Vec::new(),
        truncated: false,
    }
}

/// Returns true for untracked/diff paths that likely contain `.env*` secrets or key material
/// and must be excluded from handoff diff attachments (`#466 B.10`).
pub fn is_secret_untracked_path(rel_path: &str) -> bool {
    if super::local_files::is_sensitive_rel_str(rel_path) {
        return true;
    }
    let clean = rel_path.trim();
    let name = clean
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(clean)
        .to_ascii_lowercase();
    if name.starts_with(".env") {
        return true;
    }
    if name.ends_with(".pem")
        || name.ends_with(".key")
        || name.ends_with(".p12")
        || name.ends_with(".pfx")
        || name.starts_with("id_rsa")
        || name.starts_with("id_ed25519")
        || name.starts_with("id_ecdsa")
        || name.starts_with("credentials")
        || name.starts_with("secrets.")
        || matches!(
            name.as_str(),
            ".pypirc" | ".npmrc" | ".netrc" | ".git-credentials"
        )
    {
        return true;
    }
    false
}

/// Build a bounded `HandoffDiffAttachment` (`<= 16 KiB`) from a `SessionGitDiffResponse`,
/// excluding any `.env*` or secret paths.
pub fn build_handoff_diff_attachment(
    resp: &SessionGitDiffResponse,
    max_bytes: usize,
) -> HandoffDiffAttachment {
    if !resp.is_git_repo || resp.files.is_empty() {
        return HandoffDiffAttachment::default();
    }
    let patch_cap = max_bytes.min(16 * 1024);
    let mut stat_buf = format!(
        "{} file(s) changed (+{}/-{})\n",
        resp.summary.files_changed, resp.summary.insertions, resp.summary.deletions
    );
    let mut patch_buf = String::new();
    let mut skipped_secret = false;

    for f in &resp.files {
        let is_secret = is_secret_untracked_path(&f.path);
        let tag = match f.status.as_str() {
            "added" => "A",
            "deleted" => "D",
            "renamed" => "R",
            "copied" => "C",
            "untracked" => "?",
            _ => "M",
        };
        stat_buf.push_str(&format!(
            "{tag} {} (+{}/-{})\n",
            f.path, f.insertions, f.deletions
        ));
        if is_secret {
            skipped_secret = true;
            continue;
        }
        if f.hunks.is_empty() {
            continue;
        }
        if patch_buf.len() < patch_cap {
            if f.status == "added" || f.status == "untracked" {
                patch_buf.push_str(&format!("--- /dev/null\n+++ b/{}\n", f.path));
            } else if f.status == "deleted" {
                patch_buf.push_str(&format!("--- a/{}\n+++ /dev/null\n", f.path));
            } else {
                let old_p = f.old_path.as_deref().unwrap_or(&f.path);
                patch_buf.push_str(&format!("--- a/{old_p}\n+++ b/{}\n", f.path));
            }
            for h in &f.hunks {
                if patch_buf.len() >= patch_cap {
                    break;
                }
                patch_buf.push_str(&h.header);
                patch_buf.push('\n');
                for ln in &h.lines {
                    if patch_buf.len() >= patch_cap {
                        break;
                    }
                    let prefix = match ln.kind.as_str() {
                        "add" => '+',
                        "del" => '-',
                        _ => ' ',
                    };
                    patch_buf.push(prefix);
                    patch_buf.push_str(&ln.content);
                    patch_buf.push('\n');
                }
            }
        }
    }

    if skipped_secret {
        stat_buf.push_str("[secret/.env* file previews omitted]\n");
    }

    let (stat_capped, stat_trunc) = truncate_utf8_bytes(stat_buf.trim_end(), 4096);
    let (patch_capped, patch_trunc) = truncate_utf8_bytes(patch_buf.trim_end(), patch_cap);
    HandoffDiffAttachment {
        stat: (!stat_capped.is_empty()).then(|| stat_capped.to_string()),
        patch: (!patch_capped.is_empty()).then(|| patch_capped.to_string()),
        truncated: resp.truncated || stat_trunc || patch_trunc,
    }
}

#[derive(Debug, Clone)]
pub(crate) struct UntrackedSample {
    pub path: String,
    pub bytes: Vec<u8>,
    pub total_size: u64,
    pub skipped_over_budget: bool,
    #[allow(dead_code)]
    pub stat_only_lines: Option<usize>,
}

#[derive(Debug, Clone)]
pub(crate) struct RawGitSnapshot {
    pub repo_root: String,
    pub branch: String,
    pub porcelain_status: String,
    pub diff_text: String,
    pub diff_truncated: bool,
    pub numstat_records: Vec<NumstatEntry>,
    pub untracked: Vec<UntrackedSample>,
    pub untracked_list_truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NumstatEntry {
    pub path: String,
    pub old_path: Option<String>,
    pub insertions: usize,
    pub deletions: usize,
    pub binary: bool,
}

/// Truncate `s` to at most `max_bytes` UTF-8 bytes without splitting multi-byte codepoints.
pub(crate) fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> (&str, bool) {
    if s.len() <= max_bytes {
        return (s, false);
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    (&s[..end], true)
}

/// Validate an optional repository-relative `?file=` filter.
pub(crate) fn validate_rel_repo_path(raw: &str) -> Result<Option<String>, ApiError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.contains(['\0', '\r', '\n', '\\'])
        || trimmed.starts_with('/')
        || trimmed.starts_with('~')
        || trimmed.starts_with('-')
    {
        return Err(ApiError::bad_request(
            "invalid relative file filter (must be a clean relative path inside repository)",
        ));
    }
    let mut parts = Vec::new();
    for comp in Path::new(trimmed).components() {
        match comp {
            Component::Normal(seg) => {
                let s = seg.to_str().ok_or_else(|| {
                    ApiError::bad_request("invalid non-UTF8 path segment in file filter")
                })?;
                if s.is_empty() || s == "." || s == ".." {
                    return Err(ApiError::bad_request("invalid path segment in file filter"));
                }
                parts.push(s);
            }
            _ => {
                return Err(ApiError::bad_request(
                    "file filter cannot contain '..' or root prefixes",
                ));
            }
        }
    }
    if parts.is_empty() {
        return Ok(None);
    }
    Ok(Some(parts.join("/")))
}

pub(crate) fn sanitize_ssh_sock_id(id: &str) -> String {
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

pub(crate) fn shell_single_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for ch in s.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else if ch != '\0' {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

/// Build an `ExecTransport` reusing the daemon's persistent SSH ControlMaster socket or
/// `BridgeExec` relay for `host_id`.
pub(crate) fn build_remote_exec_for_host(
    core: &Core,
    host_id: &str,
    timeout: Duration,
) -> Result<(Arc<dyn ExecTransport>, Option<String>), ApiError> {
    if let Some(cfg) = core.inner.cfg.nodes.iter().find(|n| {
        n.id.trim() == host_id
            && n.enabled
            && n.kind == NodeKindConfig::Bridge
            && !n.exec_cmd.is_empty()
    }) {
        let hid = HostId::new(host_id);
        if let Some(provider) = core.inner.remote_nodes.get(&hid) {
            if provider.circuit_status() == HostStatus::Offline {
                if let Some(next_ms) = provider.next_retry_ms() {
                    if next_ms > id::now_ms() {
                        return Err(ApiError::new(
                            ErrorCode::Unavailable,
                            format!("remote host {host_id} is currently offline"),
                        ));
                    }
                }
            }
        }
        let provider_name = cfg.normalized_bridge_provider().unwrap_or("custom");
        let exec = crate::bridge_node::BridgeExec::new(
            provider_name,
            cfg.exec_cmd.clone(),
            cfg.effective_connect_timeout_secs(),
        );
        return Ok((Arc::new(exec), None));
    }
    let (ssh_exec, ssh_target) = build_ssh_exec_for_host(core, host_id, timeout)?;
    Ok((Arc::new(ssh_exec), Some(ssh_target)))
}
pub(crate) fn build_ssh_exec_for_host(
    core: &Core,
    host_id: &str,
    timeout: Duration,
) -> Result<(SshExec, String), ApiError> {
    let hid = HostId::new(host_id);
    if let Some(provider) = core.inner.remote_nodes.get(&hid) {
        if provider.circuit_status() == HostStatus::Offline {
            if let Some(next_ms) = provider.next_retry_ms() {
                let now = id::now_ms();
                if next_ms > now {
                    return Err(ApiError::new(
                        ErrorCode::Unavailable,
                        format!("remote host {host_id} is currently offline"),
                    ));
                }
            }
        }
    }

    let node_cfg = core
        .inner
        .cfg
        .nodes
        .iter()
        .find(|n| n.id.trim() == host_id && n.enabled && !n.ssh_target.trim().is_empty());

    let (ssh_target, ssh_bin, connect_timeout, compression, extra_args, is_peer) =
        if let Some(cfg) = node_cfg {
            (
                cfg.ssh_target.trim().to_string(),
                cfg.ssh_bin_override(),
                cfg.effective_connect_timeout_secs(),
                cfg.compression,
                cfg.ssh_args.clone(),
                cfg.kind == NodeKindConfig::Peer,
            )
        } else if let Some(target) = core
            .inner
            .remote_nodes
            .get(&hid)
            .and_then(|p| p.ssh_target_hint())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            (target.to_string(), None, 5, true, Vec::new(), false)
        } else {
            return Err(ApiError::new(
                ErrorCode::Conflict,
                format!("remote host {host_id} does not have an SSH target configured"),
            ));
        };

    let ssh_dir = core.inner.state_dir.join("ssh-cm");
    let sock_prefix = if is_peer { "cm-peer" } else { "cm" };
    let control_path = ssh_dir.join(format!(
        "{sock_prefix}-{}.sock",
        sanitize_ssh_sock_id(host_id)
    ));
    let exec = SshExec::new(ssh_target.clone(), control_path)
        .with_ssh_bin(ssh_bin)
        .with_connect_timeout_secs(connect_timeout)
        .with_compression(compression)
        .with_extra_args(extra_args)
        .with_timeout(timeout);
    Ok((exec, ssh_target))
}

static STATIC_WORKSPACE_ROOTS: std::sync::LazyLock<Vec<PathBuf>> = std::sync::LazyLock::new(|| {
    let mut roots: Vec<PathBuf> = Vec::new();
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        if let Ok(c) = std::fs::canonicalize(&home) {
            if c != Path::new("/") {
                roots.push(c);
            }
        } else if home != Path::new("/") {
            roots.push(home);
        }
    }
    let mut push_root = |p: &Path| {
        if let Ok(c) = std::fs::canonicalize(p) {
            if c != Path::new("/") && !roots.contains(&c) {
                roots.push(c);
            }
        }
    };
    for sys_tmp in [
        std::env::temp_dir(),
        PathBuf::from("/tmp"),
        PathBuf::from("/private/tmp"),
        PathBuf::from("/Volumes"),
        PathBuf::from("/var/folders"),
        PathBuf::from("/Users"),
        PathBuf::from("/home"),
        PathBuf::from("/workspace"),
        PathBuf::from("/workspaces"),
    ] {
        push_root(&sys_tmp);
    }
    roots
});

pub(super) fn is_allowed_local_workspace_dir(canon_dir: &Path, session: &SessionRecord) -> bool {
    if canon_dir == Path::new("/") {
        return false;
    }
    if STATIC_WORKSPACE_ROOTS
        .iter()
        .any(|r| canon_dir.starts_with(r))
    {
        return true;
    }
    for extra in [&session.git_root, &session.cwd] {
        if let Some(raw) = extra.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            if let Ok(c) = std::fs::canonicalize(raw) {
                if c != Path::new("/") && canon_dir.starts_with(&c) {
                    return true;
                }
            }
        }
    }
    false
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ParsedPorcelainBranch {
    pub(super) branch: Option<String>,
    pub(super) head_exists: Option<bool>,
}

pub(super) fn parse_porcelain_branch_header(porcelain: &str) -> (ParsedPorcelainBranch, &str) {
    let (first_raw, rest) = porcelain.split_once('\n').unwrap_or((porcelain, ""));
    let first = first_raw.trim_end_matches('\r');
    let Some(header) = first.strip_prefix("## ") else {
        return (
            ParsedPorcelainBranch {
                branch: None,
                head_exists: None,
            },
            porcelain,
        );
    };
    let h = header.trim();
    let parsed = if h.eq_ignore_ascii_case("HEAD (no branch)") {
        ParsedPorcelainBranch {
            branch: None,
            head_exists: Some(true),
        }
    } else if let Some(unborn) = h
        .strip_prefix("No commits yet on ")
        .or_else(|| h.strip_prefix("Initial commit on "))
    {
        let b = unborn.trim();
        ParsedPorcelainBranch {
            branch: (!b.is_empty()).then(|| b.to_string()),
            head_exists: Some(false),
        }
    } else {
        let local = h.split("...").next().unwrap_or(h).trim();
        ParsedPorcelainBranch {
            branch: (!local.is_empty()).then(|| local.to_string()),
            head_exists: Some(true),
        }
    };
    (parsed, rest)
}

pub(super) struct CappedCmdOut {
    pub(super) stdout: Vec<u8>,
    pub(super) exit_code: Option<i32>,
    pub(super) truncated: bool,
}

pub(super) fn run_local_git_capped(
    dir: &Path,
    args: &[&str],
    max_stdout: usize,
    timeout: Duration,
) -> Result<CappedCmdOut, String> {
    run_local_git_with_env_and_stdin(dir, args, &[], None, max_stdout, timeout)
}

pub(super) fn run_local_git_with_env_and_stdin(
    dir: &Path,
    args: &[&str],
    envs: &[(&str, &str)],
    stdin_bytes: Option<&[u8]>,
    max_stdout: usize,
    timeout: Duration,
) -> Result<CappedCmdOut, String> {
    let mut cmd = Command::new("git");
    cmd.arg("--no-optional-locks")
        .arg("-c")
        .arg("core.fsmonitor=false")
        .arg("-c")
        .arg("core.quotePath=false")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0");
    for (k, v) in envs {
        cmd.env(k, v);
    }
    match starfane_tmux::run_command_polled(&mut cmd, stdin_bytes, timeout, max_stdout, 8 * 1024) {
        Ok(res) => Ok(CappedCmdOut {
            stdout: res.stdout,
            exit_code: res.exit_code,
            truncated: res.stdout_truncated,
        }),
        Err(starfane_tmux::PolledExecError::Timeout) => Err(format!(
            "git command timed out after {}ms",
            timeout.as_millis()
        )),
        Err(starfane_tmux::PolledExecError::Io { what, source }) => {
            Err(format!("{what} git: {source}"))
        }
    }
}

fn parse_numstat_z(raw: &[u8]) -> Vec<NumstatEntry> {
    let parts: Vec<&[u8]> = raw.split(|&b| b == 0).collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < parts.len() {
        let p = parts[i];
        if p.is_empty() {
            i += 1;
            continue;
        }
        let line = String::from_utf8_lossy(p);
        let mut fields = line.splitn(3, '\t');
        let Some(ins_s) = fields.next() else {
            i += 1;
            continue;
        };
        let Some(del_s) = fields.next() else {
            i += 1;
            continue;
        };
        let Some(path_s) = fields.next() else {
            i += 1;
            continue;
        };
        let binary = ins_s == "-" || del_s == "-";
        let insertions = ins_s.parse::<usize>().unwrap_or(0);
        let deletions = del_s.parse::<usize>().unwrap_or(0);
        if path_s.is_empty() {
            let old_p = parts
                .get(i + 1)
                .map(|b| String::from_utf8_lossy(b).into_owned())
                .filter(|s| !s.is_empty());
            let new_p = parts
                .get(i + 2)
                .map(|b| String::from_utf8_lossy(b).into_owned())
                .unwrap_or_default();
            if !new_p.is_empty() {
                out.push(NumstatEntry {
                    path: new_p,
                    old_path: old_p,
                    insertions,
                    deletions,
                    binary,
                });
            }
            i += 3;
        } else {
            out.push(NumstatEntry {
                path: path_s.to_string(),
                old_path: None,
                insertions,
                deletions,
                binary,
            });
            i += 1;
        }
    }
    out
}

fn collect_local_git_snapshot(
    session: &SessionRecord,
    workdir: &str,
    file_filter: Option<&str>,
    context: usize,
    stat_only: bool,
    exclude_secrets: bool,
) -> Result<Option<RawGitSnapshot>, ApiError> {
    let candidate = Path::new(workdir);
    if !candidate.exists() || !candidate.is_dir() {
        return Ok(None);
    }
    let canon_work = match std::fs::canonicalize(candidate) {
        Ok(p) => p,
        Err(_) => return Ok(None),
    };
    if !is_allowed_local_workspace_dir(&canon_work, session) {
        return Err(ApiError::new(
            ErrorCode::GateRejected,
            format!(
                "workspace path {} is outside allowed directories",
                canon_work.display()
            ),
        ));
    }

    let top = run_local_git_capped(
        &canon_work,
        &["rev-parse", "--show-toplevel"],
        4096,
        LOCAL_GIT_TIMEOUT,
    )
    .map_err(ApiError::internal)?;
    if top.exit_code != Some(0) {
        return Ok(None);
    }
    let repo_root_str = String::from_utf8_lossy(&top.stdout).trim().to_string();
    if repo_root_str.is_empty() {
        return Ok(None);
    }
    let repo_root_path = PathBuf::from(&repo_root_str);
    let canon_repo = std::fs::canonicalize(&repo_root_path).unwrap_or(repo_root_path.clone());
    if !is_allowed_local_workspace_dir(&canon_repo, session) {
        return Err(ApiError::new(
            ErrorCode::GateRejected,
            format!(
                "git root {} is outside allowed directories",
                canon_repo.display()
            ),
        ));
    }

    let mut status_args = vec!["status", "--porcelain=v1", "--branch", "-uall"];
    if let Some(f) = file_filter {
        status_args.push("--");
        status_args.push(f);
    }
    let status_out = run_local_git_with_env_and_stdin(
        &canon_repo,
        &status_args,
        &[("LC_MESSAGES", "C"), ("LANGUAGE", "C")],
        None,
        512 * 1024,
        LOCAL_GIT_TIMEOUT,
    )
    .map_err(ApiError::internal)?;
    let raw_porcelain = String::from_utf8_lossy(&status_out.stdout);
    let (parsed_branch, status_body) = parse_porcelain_branch_header(&raw_porcelain);
    let porcelain_status = status_body.to_string();

    let branch = if let Some(b) = parsed_branch.branch {
        b
    } else {
        run_local_git_capped(
            &canon_repo,
            &["rev-parse", "--short", "HEAD"],
            1024,
            LOCAL_GIT_TIMEOUT,
        )
        .ok()
        .filter(|o| o.exit_code == Some(0))
        .map(|o| {
            let sha = String::from_utf8_lossy(&o.stdout).trim().to_string();
            if sha.is_empty() {
                "HEAD".to_string()
            } else {
                format!("HEAD ({sha})")
            }
        })
        .unwrap_or_else(|| "HEAD".to_string())
    };

    let head_exists = match parsed_branch.head_exists {
        Some(v) => v,
        None => run_local_git_capped(
            &canon_repo,
            &["rev-parse", "--verify", "--quiet", "HEAD"],
            256,
            LOCAL_GIT_TIMEOUT,
        )
        .is_ok_and(|o| o.exit_code == Some(0)),
    };

    let unified_arg = format!("--unified={context}");
    let (diff_text, diff_truncated, numstat_records) = if stat_only {
        if head_exists {
            let mut ns_args = vec!["diff", "HEAD", "--numstat", "-z"];
            if let Some(f) = file_filter {
                ns_args.push("--");
                ns_args.push(f);
            }
            let d = run_local_git_capped(
                &canon_repo,
                &ns_args,
                MAX_DIFF_STDOUT_BYTES,
                LOCAL_GIT_TIMEOUT,
            )
            .map_err(ApiError::internal)?;
            (String::new(), d.truncated, parse_numstat_z(&d.stdout))
        } else {
            let mut cached_args = vec!["diff", "--cached", "--numstat", "-z"];
            let mut wt_args = vec!["diff", "--numstat", "-z"];
            if let Some(f) = file_filter {
                cached_args.push("--");
                cached_args.push(f);
                wt_args.push("--");
                wt_args.push(f);
            }
            let c_out = run_local_git_capped(
                &canon_repo,
                &cached_args,
                MAX_DIFF_STDOUT_BYTES / 2,
                LOCAL_GIT_TIMEOUT,
            )
            .map_err(ApiError::internal)?;
            let w_out = run_local_git_capped(
                &canon_repo,
                &wt_args,
                MAX_DIFF_STDOUT_BYTES / 2,
                LOCAL_GIT_TIMEOUT,
            )
            .map_err(ApiError::internal)?;
            let mut records = parse_numstat_z(&c_out.stdout);
            records.extend(parse_numstat_z(&w_out.stdout));
            (String::new(), c_out.truncated || w_out.truncated, records)
        }
    } else if head_exists {
        let mut diff_args = vec!["diff", "HEAD", "--no-color", "--no-ext-diff", &unified_arg];
        if let Some(f) = file_filter {
            diff_args.push("--");
            diff_args.push(f);
        }
        let d = run_local_git_capped(
            &canon_repo,
            &diff_args,
            MAX_DIFF_STDOUT_BYTES,
            LOCAL_GIT_TIMEOUT,
        )
        .map_err(ApiError::internal)?;
        (
            String::from_utf8_lossy(&d.stdout).into_owned(),
            d.truncated,
            Vec::new(),
        )
    } else {
        // Unborn HEAD: combine staged (`--cached`) and unstaged working-tree diffs.
        let mut cached_args = vec![
            "diff",
            "--cached",
            "--no-color",
            "--no-ext-diff",
            &unified_arg,
        ];
        let mut wt_args = vec!["diff", "--no-color", "--no-ext-diff", &unified_arg];
        if let Some(f) = file_filter {
            cached_args.push("--");
            cached_args.push(f);
            wt_args.push("--");
            wt_args.push(f);
        }
        let c_out = run_local_git_capped(
            &canon_repo,
            &cached_args,
            MAX_DIFF_STDOUT_BYTES / 2,
            LOCAL_GIT_TIMEOUT,
        )
        .map_err(ApiError::internal)?;
        let w_out = run_local_git_capped(
            &canon_repo,
            &wt_args,
            MAX_DIFF_STDOUT_BYTES / 2,
            LOCAL_GIT_TIMEOUT,
        )
        .map_err(ApiError::internal)?;
        let mut combined = String::from_utf8_lossy(&c_out.stdout).into_owned();
        if !w_out.stdout.is_empty() {
            if !combined.is_empty() && !combined.ends_with('\n') {
                combined.push('\n');
            }
            combined.push_str(&String::from_utf8_lossy(&w_out.stdout));
        }
        (combined, c_out.truncated || w_out.truncated, Vec::new())
    };

    let untracked_paths = extract_untracked_paths(&porcelain_status, file_filter);
    let mut untracked = Vec::new();
    let mut total_untracked_bytes: usize = 0;
    let mut untracked_list_truncated = false;

    for (idx, rel) in untracked_paths.into_iter().enumerate() {
        if idx >= MAX_UNTRACKED_FILES {
            untracked_list_truncated = true;
            break;
        }
        let Some(clean_rel) = validate_rel_repo_path(&rel).ok().flatten() else {
            continue;
        };
        if exclude_secrets && is_secret_untracked_path(&clean_rel) {
            continue;
        }
        let full = canon_repo.join(&clean_rel);
        let Ok(sym_meta) = std::fs::symlink_metadata(&full) else {
            continue;
        };
        if sym_meta.file_type().is_symlink() || !sym_meta.is_file() {
            continue;
        }
        // Reject symlinks escaping outside `canon_repo` and special files (FIFOs/sockets/dirs).
        let Ok(canon_file) = std::fs::canonicalize(&full) else {
            continue;
        };
        if !canon_file.starts_with(&canon_repo) {
            continue;
        }
        let Ok((f, meta)) = super::local_files::open_regular_file_nofollow(&canon_file) else {
            continue;
        };
        let total_size = meta.len();
        if total_untracked_bytes >= MAX_UNTRACKED_TOTAL_BYTES {
            untracked.push(UntrackedSample {
                path: clean_rel,
                bytes: Vec::new(),
                total_size,
                skipped_over_budget: true,
                stat_only_lines: None,
            });
            continue;
        }
        let remaining_budget = MAX_UNTRACKED_TOTAL_BYTES - total_untracked_bytes;
        let read_cap = MAX_UNTRACKED_FILE_BYTES.min(remaining_budget);
        let mut buf = Vec::new();
        let _ = f.take((read_cap + 1) as u64).read_to_end(&mut buf);
        let kept = buf.len().min(read_cap);
        total_untracked_bytes += kept;
        let stat_only_lines = if stat_only && !is_binary_sample(&buf) {
            let capped = &buf[..kept];
            Some(String::from_utf8_lossy(capped).lines().count())
        } else {
            None
        };
        untracked.push(UntrackedSample {
            path: clean_rel,
            bytes: if stat_only { Vec::new() } else { buf },
            total_size,
            skipped_over_budget: false,
            stat_only_lines,
        });
    }

    Ok(Some(RawGitSnapshot {
        repo_root: repo_root_str,
        branch,
        porcelain_status,
        diff_text,
        diff_truncated,
        numstat_records,
        untracked,
        untracked_list_truncated,
    }))
}

const REMOTE_GIT_DIFF_PY: &str = r#"import base64, json, os, stat, subprocess, sys

raw_in = sys.stdin.buffer.read()
req = json.loads(raw_in.decode("utf-8"))
workdir = (req.get("workdir") or "").strip()
file_filter = req.get("file")
context = max(0, min(20, int(req.get("context") or 3)))
stat_only = bool(req.get("stat_only"))
exclude_secrets = bool(req.get("exclude_secrets"))

MAX_DIFF = 1572864
MAX_UNTRACKED_FILE = 16384
MAX_UNTRACKED_TOTAL = 524288
MAX_UNTRACKED_COUNT = 200

def emit(obj):
    sys.stdout.buffer.write((json.dumps(obj, ensure_ascii=True) + "\n").encode("utf-8"))
    sys.exit(0)

def is_secret_path(rel):
    low = rel.replace("\\", "/").lower()
    parts = [p for p in low.split("/") if p and p != "."]
    if any(p in (".ssh", ".gnupg", ".aws", ".kube", ".docker", ".netrc", ".npmrc", ".git-credentials", "web.token", "starfane.toml") for p in parts):
        return True
    name = parts[-1] if parts else ""
    if name.startswith(".env") or name.endswith(".pem") or name.endswith(".key") or name.endswith(".p12") or name.endswith(".pfx"):
        return True
    if name.startswith("id_rsa") or name.startswith("id_ed25519") or name.startswith("id_ecdsa") or name.startswith("credentials") or name.startswith("secrets.") or name == ".pypirc":
        return True
    return False

if not workdir or "\x00" in workdir:
    emit({"ok": True, "is_git": False})

if workdir.startswith("~"):
    workdir = os.path.expanduser(workdir)

if not workdir.startswith("/") or not os.path.isdir(workdir):
    emit({"ok": True, "is_git": False})

canon_work = os.path.realpath(workdir)
if canon_work == "/":
    emit({"ok": False, "code": "gate_rejected", "msg": "refusing root directory"})

env = dict(os.environ)
env["GIT_TERMINAL_PROMPT"] = "0"

def run_git(cwd, args, cap):
    p = subprocess.Popen(
        ["git", "--no-optional-locks", "-c", "core.fsmonitor=false", "-c", "core.quotePath=false", "-C", cwd] + args,
        stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        env=env,
    )
    try:
        out = p.stdout.read(cap + 1)
        trunc = len(out) > cap
        if trunc:
            out = out[:cap]
            try:
                p.kill()
            except Exception:
                pass
        err = p.stderr.read(8192)
        rc = p.wait(timeout=4)
        return rc, out, err, trunc
    except Exception as e:
        try:
            p.kill()
        except Exception:
            pass
        return -1, b"", str(e).encode("utf-8"), False

rc, top_out, _, _ = run_git(canon_work, ["rev-parse", "--show-toplevel"], 4096)
if rc != 0:
    emit({"ok": True, "is_git": False})

repo_root = top_out.decode("utf-8", "replace").strip()
if not repo_root:
    emit({"ok": True, "is_git": False})
canon_repo = os.path.realpath(repo_root)
if canon_repo == "/":
    emit({"ok": False, "code": "gate_rejected", "msg": "refusing root git repository"})

rc_b, b_out, _, _ = run_git(canon_repo, ["symbolic-ref", "--quiet", "--short", "HEAD"], 1024)
branch = b_out.decode("utf-8", "replace").strip() if rc_b == 0 else ""
if not branch:
    rc_h, h_out, _, _ = run_git(canon_repo, ["rev-parse", "--short", "HEAD"], 1024)
    sha = h_out.decode("utf-8", "replace").strip() if rc_h == 0 else ""
    branch = f"HEAD ({sha})" if sha else "HEAD"

st_args = ["status", "--porcelain=v1", "-uall"]
if file_filter:
    st_args += ["--", file_filter]
_, st_out, _, _ = run_git(canon_repo, st_args, 524288)
porcelain = st_out.decode("utf-8", "replace")

rc_head, _, _, _ = run_git(canon_repo, ["rev-parse", "--verify", "--quiet", "HEAD"], 256)
u_arg = f"--unified={context}"
numstat_b64 = ""
diff_text = ""
d_trunc = False

if stat_only:
    if rc_head == 0:
        ns_args = ["diff", "HEAD", "--numstat", "-z"]
        if file_filter:
            ns_args += ["--", file_filter]
        _, ns_out, _, d_trunc = run_git(canon_repo, ns_args, MAX_DIFF)
        numstat_b64 = base64.b64encode(ns_out).decode("ascii")
    else:
        c_args = ["diff", "--cached", "--numstat", "-z"]
        w_args = ["diff", "--numstat", "-z"]
        if file_filter:
            c_args += ["--", file_filter]
            w_args += ["--", file_filter]
        _, c_out, _, c_trunc = run_git(canon_repo, c_args, MAX_DIFF // 2)
        _, w_out, _, w_trunc = run_git(canon_repo, w_args, MAX_DIFF // 2)
        numstat_b64 = base64.b64encode(c_out + w_out).decode("ascii")
        d_trunc = c_trunc or w_trunc
elif rc_head == 0:
    d_args = ["diff", "HEAD", "--no-color", "--no-ext-diff", u_arg]
    if file_filter:
        d_args += ["--", file_filter]
    _, d_out, _, d_trunc = run_git(canon_repo, d_args, MAX_DIFF)
    diff_text = d_out.decode("utf-8", "replace")
else:
    c_args = ["diff", "--cached", "--no-color", "--no-ext-diff", u_arg]
    w_args = ["diff", "--no-color", "--no-ext-diff", u_arg]
    if file_filter:
        c_args += ["--", file_filter]
        w_args += ["--", file_filter]
    _, c_out, _, c_trunc = run_git(canon_repo, c_args, MAX_DIFF // 2)
    _, w_out, _, w_trunc = run_git(canon_repo, w_args, MAX_DIFF // 2)
    c_txt = c_out.decode("utf-8", "replace")
    w_txt = w_out.decode("utf-8", "replace")
    if c_txt and w_txt and not c_txt.endswith("\n"):
        c_txt += "\n"
    diff_text = c_txt + w_txt
    d_trunc = c_trunc or w_trunc

untracked = []
total_u = 0
list_trunc = False
u_paths = []
for line in porcelain.splitlines():
    if line.startswith("?? "):
        rel = line[3:].strip()
        if rel and (not file_filter or rel == file_filter):
            u_paths.append(rel)

prefix = canon_repo.rstrip("/") + "/"
for idx, rel in enumerate(u_paths):
    if idx >= MAX_UNTRACKED_COUNT:
        list_trunc = True
        break
    if rel.startswith("/") or ".." in rel.split("/") or "\x00" in rel:
        continue
    if exclude_secrets and is_secret_path(rel):
        continue
    full = os.path.join(canon_repo, rel)
    try:
        lmeta = os.lstat(full)
        if stat.S_ISLNK(lmeta.st_mode) or not stat.S_ISREG(lmeta.st_mode):
            continue
        cf = os.path.realpath(full)
        if not cf.startswith(prefix):
            continue
        cmeta = os.lstat(cf)
        if not stat.S_ISREG(cmeta.st_mode):
            continue
        sz = int(cmeta.st_size)
        if total_u >= MAX_UNTRACKED_TOTAL:
            untracked.append({"path": rel, "b64": "", "size": sz, "over_budget": True})
            continue
        cap = min(MAX_UNTRACKED_FILE, MAX_UNTRACKED_TOTAL - total_u)
        flags = os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0) | getattr(os, "O_NONBLOCK", 0)
        fd = os.open(cf, flags)
        try:
            fmeta = os.fstat(fd)
            if not stat.S_ISREG(fmeta.st_mode):
                continue
            chunk = os.read(fd, cap + 1)
        finally:
            os.close(fd)
        total_u += min(len(chunk), cap)
        if stat_only:
            is_bin = b"\x00" in chunk[:8192]
            lc = 0 if is_bin else len(chunk[:cap].decode("utf-8", "replace").splitlines())
            untracked.append({"path": rel, "b64": "", "size": sz, "over_budget": False, "lines": lc, "bin": is_bin})
        else:
            untracked.append({
                "path": rel,
                "b64": base64.b64encode(chunk).decode("ascii"),
                "size": sz,
                "over_budget": False,
            })
    except Exception:
        continue

emit({
    "ok": True,
    "is_git": True,
    "repo_root": repo_root,
    "branch": branch,
    "porcelain": porcelain,
    "diff": diff_text,
    "diff_truncated": d_trunc,
    "numstat_b64": numstat_b64,
    "untracked": untracked,
    "untracked_list_truncated": list_trunc,
})
"#;

#[derive(Deserialize)]
struct RemotePyGitResp {
    ok: bool,
    #[serde(default)]
    code: String,
    #[serde(default)]
    msg: String,
    #[serde(default)]
    is_git: bool,
    #[serde(default)]
    repo_root: String,
    #[serde(default)]
    branch: String,
    #[serde(default)]
    porcelain: String,
    #[serde(default)]
    diff: String,
    #[serde(default)]
    diff_truncated: bool,
    #[serde(default)]
    numstat_b64: String,
    #[serde(default)]
    untracked: Vec<RemotePyUntracked>,
    #[serde(default)]
    untracked_list_truncated: bool,
}

#[derive(Deserialize)]
struct RemotePyUntracked {
    path: String,
    #[serde(default)]
    b64: String,
    #[serde(default)]
    size: u64,
    #[serde(default)]
    over_budget: bool,
    #[serde(default)]
    lines: Option<usize>,
    #[serde(default)]
    bin: bool,
}

pub(crate) fn decode_base64_std(input: &str) -> Option<Vec<u8>> {
    fn val(b: u8) -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let clean: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if clean.is_empty() {
        return Some(Vec::new());
    }
    if clean.len() % 4 != 0 {
        return None;
    }
    let mut out = Vec::with_capacity((clean.len() / 4) * 3);
    for chunk in clean.chunks_exact(4) {
        let a = val(chunk[0])?;
        let b = val(chunk[1])?;
        out.push((a << 2) | (b >> 4));
        if chunk[2] != b'=' {
            let c = val(chunk[2])?;
            out.push(((b & 0x0f) << 4) | (c >> 2));
            if chunk[3] != b'=' {
                let d = val(chunk[3])?;
                out.push(((c & 0x03) << 6) | d);
            }
        }
    }
    Some(out)
}

fn build_posix_sh_fallback_script(
    workdir: &str,
    file_filter: Option<&str>,
    context: usize,
    stat_only: bool,
) -> String {
    let wd_q = shell_single_quote(workdir);
    let pathspec = match file_filter {
        Some(f) => format!(" -- {}", shell_single_quote(f)),
        None => String::new(),
    };
    let diff_flags = if stat_only {
        "--numstat".to_string()
    } else {
        format!("--no-color --no-ext-diff --unified={context}")
    };
    format!(
        concat!(
            "GIT_TERMINAL_PROMPT=0; export GIT_TERMINAL_PROMPT\n",
            "_wd={wd_q}\n",
            "case \"$_wd\" in '~/'*) _wd=\"$HOME/${{_wd#~/}}\" ;; '~') _wd=\"$HOME\" ;; esac\n",
            "if [ ! -d \"$_wd\" ]; then printf '__SF_NOT_GIT__\\n'; exit 0; fi\n",
            "_top=$(git -c core.fsmonitor=false --no-optional-locks -C \"$_wd\" rev-parse --show-toplevel 2>/dev/null) || {{ printf '__SF_NOT_GIT__\\n'; exit 0; }}\n",
            "if [ -z \"$_top\" ] || [ \"$_top\" = '/' ]; then printf '__SF_NOT_GIT__\\n'; exit 0; fi\n",
            "_br=$(git -c core.fsmonitor=false --no-optional-locks -C \"$_top\" symbolic-ref --quiet --short HEAD 2>/dev/null || git -c core.fsmonitor=false --no-optional-locks -C \"$_top\" rev-parse --short HEAD 2>/dev/null || printf 'HEAD')\n",
            "printf '__SF_ROOT__\\t%s\\n__SF_BRANCH__\\t%s\\n__SF_STATUS_BEGIN__\\n' \"$_top\" \"$_br\"\n",
            "git -c core.fsmonitor=false --no-optional-locks -c core.quotePath=false -C \"$_top\" status --porcelain=v1 -uall{pathspec} 2>/dev/null | head -c 524288\n",
            "printf '\\n__SF_DIFF_BEGIN__\\n'\n",
            "if git -c core.fsmonitor=false --no-optional-locks -C \"$_top\" rev-parse --verify --quiet HEAD >/dev/null 2>&1; then\n",
            "  git -c core.fsmonitor=false --no-optional-locks -c core.quotePath=false -C \"$_top\" diff HEAD {diff_flags}{pathspec} 2>/dev/null | head -c 1572864\n",
            "else\n",
            "  git -c core.fsmonitor=false --no-optional-locks -c core.quotePath=false -C \"$_top\" diff --cached {diff_flags}{pathspec} 2>/dev/null | head -c 786432\n",
            "  git -c core.fsmonitor=false --no-optional-locks -c core.quotePath=false -C \"$_top\" diff {diff_flags}{pathspec} 2>/dev/null | head -c 786432\n",
            "fi\n",
            "printf '\\n__SF_END__\\n'\n",
        ),
        wd_q = wd_q,
        pathspec = pathspec,
        diff_flags = diff_flags,
    )
}

fn parse_posix_numstat_lines(raw: &str) -> Vec<NumstatEntry> {
    let mut out = Vec::new();
    for line in raw.lines() {
        let mut fields = line.splitn(3, '\t');
        let (Some(ins_s), Some(del_s), Some(path_s)) =
            (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        let clean = unquote_git_path(path_s.trim());
        if clean.is_empty() {
            continue;
        }
        let binary = ins_s == "-" || del_s == "-";
        out.push(NumstatEntry {
            path: clean,
            old_path: None,
            insertions: ins_s.parse::<usize>().unwrap_or(0),
            deletions: del_s.parse::<usize>().unwrap_or(0),
            binary,
        });
    }
    out
}

fn parse_posix_sh_fallback_output(
    stdout: &str,
    stat_only: bool,
    exclude_secrets: bool,
) -> Option<RawGitSnapshot> {
    if stdout.contains("__SF_NOT_GIT__") {
        return None;
    }
    let mut repo_root = String::new();
    let mut branch = "HEAD".to_string();
    for line in stdout.lines() {
        if let Some(r) = line.strip_prefix("__SF_ROOT__\t") {
            repo_root = r.trim().to_string();
        } else if let Some(b) = line.strip_prefix("__SF_BRANCH__\t") {
            let bt = b.trim();
            if !bt.is_empty() {
                branch = bt.to_string();
            }
            break;
        }
    }
    if repo_root.is_empty() {
        return None;
    }
    let st_start = stdout.find("__SF_STATUS_BEGIN__\n")? + "__SF_STATUS_BEGIN__\n".len();
    let diff_marker = stdout[st_start..].find("__SF_DIFF_BEGIN__\n")? + st_start;
    let porcelain_status = stdout[st_start..diff_marker]
        .trim_end_matches('\n')
        .to_string();
    let d_start = diff_marker + "__SF_DIFF_BEGIN__\n".len();
    let d_end = stdout[d_start..]
        .rfind("__SF_END__")
        .map(|i| d_start + i)
        .unwrap_or(stdout.len());
    let raw_diff = stdout[d_start..d_end].trim_end_matches('\n');
    let (diff_text, numstat_records) = if stat_only {
        (String::new(), parse_posix_numstat_lines(raw_diff))
    } else {
        (raw_diff.to_string(), Vec::new())
    };
    let untracked = extract_untracked_paths(&porcelain_status, None)
        .into_iter()
        .filter(|p| !(exclude_secrets && is_secret_untracked_path(p)))
        .take(MAX_UNTRACKED_FILES)
        .map(|path| UntrackedSample {
            path,
            bytes: Vec::new(),
            total_size: 1,
            skipped_over_budget: true,
            stat_only_lines: None,
        })
        .collect();
    Some(RawGitSnapshot {
        repo_root,
        branch,
        porcelain_status,
        diff_text,
        diff_truncated: d_end.saturating_sub(d_start) >= MAX_DIFF_STDOUT_BYTES,
        numstat_records,
        untracked,
        untracked_list_truncated: false,
    })
}

pub(crate) fn build_remote_git_diff_script(
    workdir: &str,
    file_filter: Option<&str>,
    context: usize,
    stat_only: bool,
    exclude_secrets: bool,
) -> String {
    let req_json = serde_json::json!({
        "workdir": workdir,
        "file": file_filter,
        "context": context,
        "stat_only": stat_only,
        "exclude_secrets": exclude_secrets,
    });
    let req_str = serde_json::to_string(&req_json).unwrap_or_else(|_| "{}".to_string());
    let req_q = shell_single_quote(&req_str);
    let py_q = shell_single_quote(REMOTE_GIT_DIFF_PY);
    let sh_fallback = build_posix_sh_fallback_script(workdir, file_filter, context, stat_only);
    format!(
        concat!(
            "{bootstrap}\n",
            "if command -v python3 >/dev/null 2>&1; then\n",
            "  printf '%s' {req_q} | python3 -c {py_q}\n",
            "elif command -v python >/dev/null 2>&1; then\n",
            "  printf '%s' {req_q} | python -c {py_q}\n",
            "else\n",
            "{sh_fallback}",
            "fi\n",
        ),
        bootstrap = REMOTE_SHELL_ENV_BOOTSTRAP,
        req_q = req_q,
        py_q = py_q,
        sh_fallback = sh_fallback,
    )
}

pub(crate) fn parse_remote_git_diff_output(
    stdout: &[u8],
    stat_only: bool,
    exclude_secrets: bool,
) -> Result<Option<RawGitSnapshot>, ApiError> {
    let stdout_str = String::from_utf8_lossy(stdout);
    let trimmed = stdout_str.trim();
    if trimmed.starts_with('{') {
        let parsed: RemotePyGitResp = serde_json::from_str(trimmed)
            .map_err(|e| ApiError::internal(format!("invalid remote git-diff JSON: {e}")))?;
        if !parsed.ok {
            let code = match parsed.code.as_str() {
                "gate_rejected" => ErrorCode::GateRejected,
                "bad_request" => ErrorCode::BadRequest,
                _ => ErrorCode::Internal,
            };
            return Err(ApiError::new(code, parsed.msg));
        }
        if !parsed.is_git {
            return Ok(None);
        }
        let numstat_records = if !parsed.numstat_b64.is_empty() {
            decode_base64_std(&parsed.numstat_b64)
                .map(|b| parse_numstat_z(&b))
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let untracked = parsed
            .untracked
            .into_iter()
            .filter(|u| !(exclude_secrets && is_secret_untracked_path(&u.path)))
            .map(|u| UntrackedSample {
                path: u.path,
                bytes: if stat_only {
                    Vec::new()
                } else {
                    decode_base64_std(&u.b64).unwrap_or_default()
                },
                total_size: u.size,
                skipped_over_budget: u.over_budget,
                stat_only_lines: if stat_only && !u.bin { u.lines } else { None },
            })
            .collect();
        return Ok(Some(RawGitSnapshot {
            repo_root: parsed.repo_root,
            branch: parsed.branch,
            porcelain_status: parsed.porcelain,
            diff_text: parsed.diff,
            diff_truncated: parsed.diff_truncated,
            numstat_records,
            untracked,
            untracked_list_truncated: parsed.untracked_list_truncated,
        }));
    }

    Ok(parse_posix_sh_fallback_output(
        &stdout_str,
        stat_only,
        exclude_secrets,
    ))
}

/// Extract untracked (`?? <path>`) relative paths from `git status --porcelain=v1 -uall`.
pub(crate) fn extract_untracked_paths(porcelain: &str, file_filter: Option<&str>) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for line in porcelain.lines() {
        if let Some(rest) = line.strip_prefix("?? ") {
            let clean = unquote_git_path(rest.trim());
            if clean.is_empty() {
                continue;
            }
            if let Some(f) = file_filter {
                if clean != f {
                    continue;
                }
            }
            if seen.insert(clean.clone()) {
                out.push(clean);
            }
        }
    }
    out
}

/// Parse porcelain status map `path -> status` (`added`, `deleted`, `renamed`, `copied`, `modified`).
fn parse_porcelain_tracked_status(porcelain: &str) -> BTreeMap<String, (String, Option<String>)> {
    let mut map = BTreeMap::new();
    for line in porcelain.lines() {
        if line.len() < 4
            || line.starts_with("## ")
            || line.starts_with("?? ")
            || line.starts_with("!! ")
        {
            continue;
        }
        let Some((xy, rest)) = line
            .char_indices()
            .nth(3)
            .map(|(idx, _)| (&line[..idx], &line[idx..]))
        else {
            continue;
        };
        let xy_bytes = xy.as_bytes();
        if xy_bytes.len() < 2 {
            continue;
        }
        let x = xy_bytes[0] as char;
        let y = xy_bytes[1] as char;
        if (x == 'R' || y == 'R' || x == 'C' || y == 'C') && rest.contains(" -> ") {
            if let Some((old_raw, new_raw)) = rest.split_once(" -> ") {
                let status = if x == 'C' || y == 'C' {
                    "copied"
                } else {
                    "renamed"
                };
                map.insert(
                    unquote_git_path(new_raw.trim()),
                    (status.to_string(), Some(unquote_git_path(old_raw.trim()))),
                );
                continue;
            }
        }
        let path = unquote_git_path(rest.trim());
        if path.is_empty() {
            continue;
        }
        let status = if x == 'A' || y == 'A' {
            "added"
        } else if x == 'D' || y == 'D' {
            "deleted"
        } else {
            "modified"
        };
        map.insert(path, (status.to_string(), None));
    }
    map
}

/// Unquote C-escaped git paths (`"foo\\tbar"` or octal escapes) when present.
pub(crate) fn unquote_git_path(raw: &str) -> String {
    let t = raw.trim();
    if !(t.starts_with('"') && t.ends_with('"') && t.len() >= 2) {
        return t.to_string();
    }
    let inner = &t[1..t.len() - 1];
    let bytes = inner.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            i += 1;
            match bytes[i] {
                b'n' => {
                    out.push(b'\n');
                    i += 1;
                }
                b't' => {
                    out.push(b'\t');
                    i += 1;
                }
                b'r' => {
                    out.push(b'\r');
                    i += 1;
                }
                b'\\' => {
                    out.push(b'\\');
                    i += 1;
                }
                b'"' => {
                    out.push(b'"');
                    i += 1;
                }
                b'0'..=b'7' => {
                    let mut val: u8 = bytes[i] - b'0';
                    i += 1;
                    for _ in 0..2 {
                        if i < bytes.len() && (b'0'..=b'7').contains(&bytes[i]) {
                            val = val.wrapping_mul(8).wrapping_add(bytes[i] - b'0');
                            i += 1;
                        } else {
                            break;
                        }
                    }
                    out.push(val);
                }
                other => {
                    out.push(other);
                    i += 1;
                }
            }
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn strip_ab_prefix(raw: &str, prefix: &str) -> Option<String> {
    let unq = unquote_git_path(raw.trim());
    if unq == "/dev/null" {
        return None;
    }
    unq.strip_prefix(prefix).map(str::to_string).or(Some(unq))
}

fn parse_diff_git_header_paths(line: &str) -> Option<(String, String)> {
    let rest = line.strip_prefix("diff --git ")?.trim();
    // Fast exact match when `a/<p> b/<p>` shares identical path `<p>` (including spaces).
    if rest.starts_with("a/") && rest.len() >= 5 && (rest.len() - 5) % 2 == 0 {
        let p_len = (rest.len() - 5) / 2;
        if rest.is_char_boundary(2 + p_len) && rest.is_char_boundary(2 + p_len + 3) {
            let left = &rest[2..2 + p_len];
            let sep = &rest[2 + p_len..2 + p_len + 3];
            let right = &rest[2 + p_len + 3..];
            if sep == " b/" && left == right {
                return Some((left.to_string(), right.to_string()));
            }
        }
    }
    if let Some(idx) = rest.find(" b/") {
        let left = unquote_git_path(&rest[..idx]);
        let right = unquote_git_path(&rest[idx + 1..]);
        let lp = left.strip_prefix("a/").unwrap_or(&left).to_string();
        let rp = right.strip_prefix("b/").unwrap_or(&right).to_string();
        return Some((lp, rp));
    }
    None
}

/// Parse `@@ -old_start[,old_count] +new_start[,new_count] @@...` hunk header.
pub(crate) fn parse_hunk_header(line: &str) -> Option<(u32, u32, String)> {
    let body = line.strip_prefix("@@ -")?;
    let end_idx = body.find(" @@")?;
    let range_spec = &body[..end_idx];
    let (old_part, new_part) = range_spec.split_once(" +")?;
    let old_start_str = old_part.split(',').next()?;
    let new_start_str = new_part.split(',').next()?;
    let old_start = old_start_str.parse::<u32>().ok()?;
    let new_start = new_start_str.parse::<u32>().ok()?;
    Some((
        old_start,
        new_start,
        line.trim_end_matches('\r').to_string(),
    ))
}

/// Parse standard `git diff` unified output into structured `GitDiffFile` records.
pub fn parse_unified_diff(diff_text: &str) -> Vec<GitDiffFile> {
    let mut files: Vec<GitDiffFile> = Vec::new();
    let mut cur_file: Option<GitDiffFile> = None;
    let mut cur_hunk: Option<GitDiffHunk> = None;
    let mut old_ln: u32 = 0;
    let mut new_ln: u32 = 0;
    let mut cur_file_lines: usize = 0;

    let flush_hunk = |file: &mut Option<GitDiffFile>, hunk: &mut Option<GitDiffHunk>| {
        if let (Some(f), Some(h)) = (file.as_mut(), hunk.take()) {
            f.hunks.push(h);
        }
    };

    for raw_line in diff_text.lines() {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if line.starts_with("diff --git ") {
            flush_hunk(&mut cur_file, &mut cur_hunk);
            if let Some(f) = cur_file.take() {
                files.push(f);
            }
            cur_file_lines = 0;
            let (old_p, new_p) = parse_diff_git_header_paths(line)
                .unwrap_or_else(|| ("unknown".to_string(), "unknown".to_string()));
            let old_path = (old_p != new_p).then_some(old_p);
            cur_file = Some(GitDiffFile {
                path: new_p,
                old_path,
                status: "modified".to_string(),
                insertions: 0,
                deletions: 0,
                binary: false,
                truncated: false,
                hunks: Vec::new(),
            });
            continue;
        }

        let Some(f) = cur_file.as_mut() else {
            continue;
        };

        if cur_hunk.is_none() {
            if line.starts_with("new file mode ") {
                f.status = "added".to_string();
                continue;
            }
            if line.starts_with("deleted file mode ") {
                f.status = "deleted".to_string();
                continue;
            }
            if let Some(from) = line.strip_prefix("rename from ") {
                f.status = "renamed".to_string();
                f.old_path = Some(unquote_git_path(from));
                continue;
            }
            if let Some(to) = line.strip_prefix("rename to ") {
                f.status = "renamed".to_string();
                f.path = unquote_git_path(to);
                continue;
            }
            if let Some(from) = line.strip_prefix("copy from ") {
                f.status = "copied".to_string();
                f.old_path = Some(unquote_git_path(from));
                continue;
            }
            if let Some(to) = line.strip_prefix("copy to ") {
                f.status = "copied".to_string();
                f.path = unquote_git_path(to);
                continue;
            }
            if line.starts_with("Binary files ") || line == "GIT binary patch" {
                f.binary = true;
                continue;
            }
            if let Some(rest) = line.strip_prefix("--- ") {
                if let Some(op) = strip_ab_prefix(rest, "a/") {
                    if f.status == "deleted" {
                        f.path = op;
                    } else if f.old_path.is_none() && op != f.path {
                        f.old_path = Some(op);
                    }
                } else {
                    f.status = "added".to_string();
                }
                continue;
            }
            if let Some(rest) = line.strip_prefix("+++ ") {
                if let Some(np) = strip_ab_prefix(rest, "b/") {
                    f.path = np;
                } else {
                    f.status = "deleted".to_string();
                }
                continue;
            }
        }

        if let Some((os, ns, hdr)) = parse_hunk_header(line) {
            flush_hunk(&mut cur_file, &mut cur_hunk);
            old_ln = os;
            new_ln = ns;
            cur_hunk = Some(GitDiffHunk {
                header: hdr,
                old_start: os,
                new_start: ns,
                lines: Vec::new(),
            });
            continue;
        }

        if let Some(h) = cur_hunk.as_mut() {
            if line.starts_with('\\') {
                // `\ No newline at end of file`
                continue;
            }
            let Some(first) = line.chars().next() else {
                // Empty line inside hunk (git sometimes emits bare empty line for blank context).
                if cur_file_lines < MAX_LINES_PER_FILE {
                    h.lines.push(GitDiffLine {
                        kind: "ctx".to_string(),
                        old_lineno: Some(old_ln),
                        new_lineno: Some(new_ln),
                        content: String::new(),
                    });
                    cur_file_lines += 1;
                } else if let Some(cf) = cur_file.as_mut() {
                    cf.truncated = true;
                }
                old_ln = old_ln.saturating_add(1);
                new_ln = new_ln.saturating_add(1);
                continue;
            };
            let rest = &line[first.len_utf8()..];
            let (capped_line, line_trunc) = truncate_utf8_bytes(rest, MAX_LINE_BYTES);
            match first {
                '+' => {
                    if let Some(cf) = cur_file.as_mut() {
                        cf.insertions += 1;
                        cf.truncated |= line_trunc;
                    }
                    if cur_file_lines < MAX_LINES_PER_FILE {
                        h.lines.push(GitDiffLine {
                            kind: "add".to_string(),
                            old_lineno: None,
                            new_lineno: Some(new_ln),
                            content: capped_line.to_string(),
                        });
                        cur_file_lines += 1;
                    } else if let Some(cf) = cur_file.as_mut() {
                        cf.truncated = true;
                    }
                    new_ln = new_ln.saturating_add(1);
                }
                '-' => {
                    if let Some(cf) = cur_file.as_mut() {
                        cf.deletions += 1;
                        cf.truncated |= line_trunc;
                    }
                    if cur_file_lines < MAX_LINES_PER_FILE {
                        h.lines.push(GitDiffLine {
                            kind: "del".to_string(),
                            old_lineno: Some(old_ln),
                            new_lineno: None,
                            content: capped_line.to_string(),
                        });
                        cur_file_lines += 1;
                    } else if let Some(cf) = cur_file.as_mut() {
                        cf.truncated = true;
                    }
                    old_ln = old_ln.saturating_add(1);
                }
                ' ' => {
                    if let Some(cf) = cur_file.as_mut() {
                        cf.truncated |= line_trunc;
                    }
                    if cur_file_lines < MAX_LINES_PER_FILE {
                        h.lines.push(GitDiffLine {
                            kind: "ctx".to_string(),
                            old_lineno: Some(old_ln),
                            new_lineno: Some(new_ln),
                            content: capped_line.to_string(),
                        });
                        cur_file_lines += 1;
                    } else if let Some(cf) = cur_file.as_mut() {
                        cf.truncated = true;
                    }
                    old_ln = old_ln.saturating_add(1);
                    new_ln = new_ln.saturating_add(1);
                }
                _ => {
                    // Metadata line outside standard hunk body (e.g. concatenated diff blocks).
                }
            }
        }
    }

    flush_hunk(&mut cur_file, &mut cur_hunk);
    if let Some(f) = cur_file.take() {
        files.push(f);
    }
    files
}

fn is_binary_sample(bytes: &[u8]) -> bool {
    let check_len = bytes.len().min(8192);
    bytes[..check_len].contains(&0)
}

/// Convert an `UntrackedSample` into a `GitDiffFile` with bounded preview lines.
pub(crate) fn build_untracked_diff_file(sample: UntrackedSample) -> GitDiffFile {
    if let Some(lc) = sample.stat_only_lines {
        return GitDiffFile {
            path: sample.path,
            old_path: None,
            status: "untracked".to_string(),
            insertions: lc,
            deletions: 0,
            binary: false,
            truncated: sample.total_size > MAX_UNTRACKED_FILE_BYTES as u64,
            hunks: Vec::new(),
        };
    }
    if sample.skipped_over_budget {
        return GitDiffFile {
            path: sample.path,
            old_path: None,
            status: "untracked".to_string(),
            insertions: 0,
            deletions: 0,
            binary: false,
            truncated: sample.total_size > 0,
            hunks: Vec::new(),
        };
    }
    if sample.bytes.is_empty() {
        return GitDiffFile {
            path: sample.path,
            old_path: None,
            status: "untracked".to_string(),
            insertions: 0,
            deletions: 0,
            binary: false,
            truncated: sample.total_size > 0,
            hunks: Vec::new(),
        };
    }
    if is_binary_sample(&sample.bytes) {
        return GitDiffFile {
            path: sample.path,
            old_path: None,
            status: "untracked".to_string(),
            insertions: 0,
            deletions: 0,
            binary: true,
            truncated: false,
            hunks: Vec::new(),
        };
    }

    let over_file_cap = sample.bytes.len() > MAX_UNTRACKED_FILE_BYTES
        || sample.total_size > MAX_UNTRACKED_FILE_BYTES as u64;
    let capped_slice = &sample.bytes[..sample.bytes.len().min(MAX_UNTRACKED_FILE_BYTES)];
    let lossy = String::from_utf8_lossy(capped_slice);
    // If truncated mid-codepoint at the 16 KiB boundary, strip the trailing replacement char.
    let clean_str = if over_file_cap {
        lossy.strip_suffix('\u{FFFD}').unwrap_or(&lossy)
    } else {
        &lossy
    };

    let mut lines = Vec::new();
    let mut truncated = over_file_cap;
    for (idx, raw_line) in clean_str.lines().enumerate() {
        if idx >= MAX_LINES_PER_FILE {
            truncated = true;
            break;
        }
        let clean_line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        let (capped_line, line_trunc) = truncate_utf8_bytes(clean_line, MAX_LINE_BYTES);
        truncated |= line_trunc;
        lines.push(GitDiffLine {
            kind: "add".to_string(),
            old_lineno: None,
            new_lineno: Some((idx + 1) as u32),
            content: capped_line.to_string(),
        });
    }
    let insertions = lines.len();
    let hunks = if lines.is_empty() {
        Vec::new()
    } else {
        vec![GitDiffHunk {
            header: format!("@@ -0,0 +1,{insertions} @@"),
            old_start: 0,
            new_start: 1,
            lines,
        }]
    };
    GitDiffFile {
        path: sample.path,
        old_path: None,
        status: "untracked".to_string(),
        insertions,
        deletions: 0,
        binary: false,
        truncated,
        hunks,
    }
}

pub(crate) fn assemble_git_diff_response(
    session_id: String,
    host_id: String,
    raw: RawGitSnapshot,
    stat_only: bool,
) -> SessionGitDiffResponse {
    let tracked_status = parse_porcelain_tracked_status(&raw.porcelain_status);
    let parsed_files: Vec<GitDiffFile> = if stat_only && !raw.numstat_records.is_empty() {
        raw.numstat_records
            .into_iter()
            .map(|ns| GitDiffFile {
                path: ns.path,
                old_path: ns.old_path,
                status: "modified".to_string(),
                insertions: ns.insertions,
                deletions: ns.deletions,
                binary: ns.binary,
                truncated: false,
                hunks: Vec::new(),
            })
            .collect()
    } else {
        parse_unified_diff(&raw.diff_text)
    };

    // Deduplicate/merge files (e.g. unborn HEAD where `--cached` + worktree diff both touch a file).
    let mut by_path: BTreeMap<String, GitDiffFile> = BTreeMap::new();
    let mut order: Vec<String> = Vec::new();
    for mut f in parsed_files {
        if let Some((st, op)) = tracked_status.get(&f.path) {
            if f.status == "modified" {
                f.status = st.clone();
            }
            if f.old_path.is_none() {
                f.old_path = op.clone();
            }
        }
        if stat_only {
            f.hunks.clear();
        }
        if let Some(existing) = by_path.get_mut(&f.path) {
            existing.insertions += f.insertions;
            existing.deletions += f.deletions;
            existing.binary |= f.binary;
            existing.truncated |= f.truncated;
            if !stat_only {
                existing.hunks.extend(f.hunks);
            }
        } else {
            order.push(f.path.clone());
            by_path.insert(f.path.clone(), f);
        }
    }

    // Ensure tracked status entries without diff hunks (e.g. empty staged files) still appear.
    for (path, (st, op)) in tracked_status {
        if !by_path.contains_key(&path) {
            order.push(path.clone());
            by_path.insert(
                path.clone(),
                GitDiffFile {
                    path,
                    old_path: op,
                    status: st,
                    insertions: 0,
                    deletions: 0,
                    binary: false,
                    truncated: false,
                    hunks: Vec::new(),
                },
            );
        }
    }

    let mut files: Vec<GitDiffFile> = order
        .into_iter()
        .filter_map(|p| by_path.remove(&p))
        .collect();
    let mut seen_paths: HashSet<String> = files.iter().map(|f| f.path.clone()).collect();

    for sample in raw.untracked {
        if seen_paths.insert(sample.path.clone()) {
            let mut uf = build_untracked_diff_file(sample);
            if stat_only {
                uf.hunks.clear();
            }
            files.push(uf);
        }
    }

    let mut summary = GitDiffSummary {
        files_changed: files.len(),
        insertions: 0,
        deletions: 0,
    };
    let mut any_file_truncated = false;
    for f in &files {
        summary.insertions += f.insertions;
        summary.deletions += f.deletions;
        any_file_truncated |= f.truncated;
    }

    SessionGitDiffResponse {
        session_id,
        host_id,
        is_git_repo: true,
        repo_root: Some(raw.repo_root),
        branch: Some(raw.branch),
        summary,
        files,
        truncated: raw.diff_truncated || raw.untracked_list_truncated || any_file_truncated,
    }
}

impl Core {
    /// Inspect working-tree + staged + untracked Git diff for `session_id` (local, SSH, Bridge, or Peer).
    pub async fn session_git_diff(
        &self,
        session_id: &SessionId,
        query: GitDiffQuery,
    ) -> Result<SessionGitDiffResponse, ApiError> {
        let context = query.context.min(MAX_DIFF_CONTEXT);
        let file_filter = match query.file.as_deref() {
            Some(raw) => validate_rel_repo_path(raw)?,
            None => None,
        };
        if let Some(ref f) = file_filter {
            if super::local_files::is_sensitive_rel_str(f) {
                return Err(ApiError::new(
                    ErrorCode::GateRejected,
                    "access to sensitive credential or config path is denied",
                ));
            }
        }

        let session = {
            let st = lock(&self.inner.state);
            st.sessions.get(session_id).cloned()
        }
        .ok_or_else(|| ApiError::not_found(format!("session {session_id} not found")))?;

        let host_id = session.effective_host_id().to_string();
        let raw_workdir = session
            .git_root
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                session
                    .cwd
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            });

        let Some(workdir_raw) = raw_workdir else {
            return Ok(not_git_repo_response(session_id.as_str(), &host_id));
        };
        let workdir = strip_host_colon_prefix(workdir_raw, &host_id).to_string();
        if workdir.is_empty() || workdir.contains('\0') {
            return Ok(not_git_repo_response(session_id.as_str(), &host_id));
        }

        if !session.is_local_host() {
            let hid = HostId::new(&host_id);
            let provider = self
                .inner
                .remote_nodes
                .get(&hid)
                .cloned()
                .ok_or_else(|| ApiError::not_found(format!("unknown remote host {host_id}")))?;
            return provider
                .session_git_diff(
                    &session,
                    file_filter.as_deref(),
                    context,
                    query.stat_only,
                    query.exclude_secrets,
                )
                .await;
        }

        let sess_clone = session.clone();
        let wd = workdir.clone();
        let ff = file_filter.clone();
        let sid_str = session_id.as_str().to_string();
        let hid_for_asm = host_id.clone();
        let stat_only = query.stat_only;
        let exclude_secrets = query.exclude_secrets;
        let resp_opt = tokio::task::spawn_blocking(
            move || -> Result<Option<SessionGitDiffResponse>, ApiError> {
                let Some(snapshot) = collect_local_git_snapshot(
                    &sess_clone,
                    &wd,
                    ff.as_deref(),
                    context,
                    stat_only,
                    exclude_secrets,
                )?
                else {
                    return Ok(None);
                };
                Ok(Some(assemble_git_diff_response(
                    sid_str,
                    hid_for_asm,
                    snapshot,
                    stat_only,
                )))
            },
        )
        .await
        .map_err(|e| ApiError::internal(format!("local git-diff join: {e}")))??;

        match resp_opt {
            Some(resp) => Ok(resp),
            None => Ok(not_git_repo_response(session_id.as_str(), &host_id)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Stdio;

    #[test]
    fn validates_relative_file_filter_and_blocks_traversal_or_flags() {
        assert_eq!(validate_rel_repo_path("").unwrap(), None);
        assert_eq!(validate_rel_repo_path("   ").unwrap(), None);
        assert_eq!(
            validate_rel_repo_path("crates/starfane-daemon/src/web.rs").unwrap(),
            Some("crates/starfane-daemon/src/web.rs".to_string())
        );
        assert_eq!(
            validate_rel_repo_path("docs/中文 设计.md").unwrap(),
            Some("docs/中文 设计.md".to_string())
        );
        assert!(validate_rel_repo_path("../secret.txt").is_err());
        assert!(validate_rel_repo_path("a/../../etc/passwd").is_err());
        assert!(validate_rel_repo_path("/etc/passwd").is_err());
        assert!(validate_rel_repo_path("~/config").is_err());
        assert!(validate_rel_repo_path("--output=/tmp/pwn").is_err());
        assert!(validate_rel_repo_path("a\\b.rs").is_err());
        assert!(validate_rel_repo_path("a\0b.rs").is_err());
    }

    #[test]
    fn utf8_truncation_never_splits_cjk_or_emoji_codepoints() {
        let s = "你好世界🚀starfane";
        for limit in 0..=s.len() + 2 {
            let (sub, trunc) = truncate_utf8_bytes(s, limit);
            assert!(sub.len() <= limit);
            assert_eq!(trunc, limit < s.len());
        }
        let (sub, trunc) = truncate_utf8_bytes("中文", 4);
        assert_eq!(sub, "中");
        assert!(trunc);
    }

    #[test]
    fn parses_unified_diff_renames_deletes_binaries_and_hunk_linenos() {
        let sample = concat!(
            "diff --git a/src/lib.rs b/src/lib.rs\n",
            "index 1111111..2222222 100644\n",
            "--- a/src/lib.rs\n",
            "+++ b/src/lib.rs\n",
            "@@ -10,4 +10,5 @@ pub fn greet() {\n",
            "     let a = 1;\n",
            "-    println!(\"old\");\n",
            "+    println!(\"new 中文\");\n",
            "+    println!(\"extra\");\n",
            "     let b = 2;\n",
            "\\ No newline at end of file\n",
            "diff --git a/old name.txt b/new name.txt\n",
            "similarity index 100%\n",
            "rename from old name.txt\n",
            "rename to new name.txt\n",
            "diff --git a/assets/icon.png b/assets/icon.png\n",
            "new file mode 100644\n",
            "Binary files /dev/null and b/assets/icon.png differ\n",
            "diff --git a/obsolete.rs b/obsolete.rs\n",
            "deleted file mode 100644\n",
            "--- a/obsolete.rs\n",
            "+++ /dev/null\n",
            "@@ -1,2 +0,0 @@\n",
            "-fn gone() {}\n",
            "-// bye\n",
        );

        let files = parse_unified_diff(sample);
        assert_eq!(files.len(), 4);

        let f0 = &files[0];
        assert_eq!(f0.path, "src/lib.rs");
        assert_eq!(f0.old_path, None);
        assert_eq!(f0.status, "modified");
        assert_eq!(f0.insertions, 2);
        assert_eq!(f0.deletions, 1);
        assert!(!f0.binary);
        assert_eq!(f0.hunks.len(), 1);
        let h0 = &f0.hunks[0];
        assert_eq!(h0.old_start, 10);
        assert_eq!(h0.new_start, 10);
        assert_eq!(h0.lines.len(), 5);
        assert_eq!(h0.lines[0].kind, "ctx");
        assert_eq!(h0.lines[0].old_lineno, Some(10));
        assert_eq!(h0.lines[0].new_lineno, Some(10));
        assert_eq!(h0.lines[1].kind, "del");
        assert_eq!(h0.lines[1].old_lineno, Some(11));
        assert_eq!(h0.lines[1].new_lineno, None);
        assert_eq!(h0.lines[2].kind, "add");
        assert_eq!(h0.lines[2].old_lineno, None);
        assert_eq!(h0.lines[2].new_lineno, Some(11));
        assert_eq!(h0.lines[2].content, "    println!(\"new 中文\");");
        assert_eq!(h0.lines[3].new_lineno, Some(12));
        assert_eq!(h0.lines[4].old_lineno, Some(12));
        assert_eq!(h0.lines[4].new_lineno, Some(13));

        let f1 = &files[1];
        assert_eq!(f1.status, "renamed");
        assert_eq!(f1.old_path.as_deref(), Some("old name.txt"));
        assert_eq!(f1.path, "new name.txt");
        assert!(f1.hunks.is_empty());

        let f2 = &files[2];
        assert_eq!(f2.path, "assets/icon.png");
        assert_eq!(f2.status, "added");
        assert!(f2.binary);

        let f3 = &files[3];
        assert_eq!(f3.path, "obsolete.rs");
        assert_eq!(f3.status, "deleted");
        assert_eq!(f3.deletions, 2);
    }

    #[test]
    fn untracked_preview_handles_binary_and_16kib_cap() {
        let bin = build_untracked_diff_file(UntrackedSample {
            path: "blob.bin".into(),
            bytes: vec![0x89, b'P', b'N', b'G', 0x00, 0x01],
            total_size: 6,
            skipped_over_budget: false,
            stat_only_lines: None,
        });
        assert!(bin.binary);
        assert!(bin.hunks.is_empty());
        assert_eq!(bin.insertions, 0);

        // Build > 16 KiB CJK text payload and verify clean char-boundary truncation.
        let line = "这是一行用于测试未跟踪文件预览上限的中文内容\n";
        let big = line.repeat(600);
        assert!(big.len() > MAX_UNTRACKED_FILE_BYTES);
        let sample_bytes = big.as_bytes()[..(MAX_UNTRACKED_FILE_BYTES + 1)].to_vec();
        let text_file = build_untracked_diff_file(UntrackedSample {
            path: "notes/draft.md".into(),
            bytes: sample_bytes,
            total_size: big.len() as u64,
            skipped_over_budget: false,
            stat_only_lines: None,
        });
        assert!(!text_file.binary);
        assert!(text_file.truncated);
        assert_eq!(text_file.status, "untracked");
        assert!(text_file.insertions > 100);
        assert_eq!(text_file.hunks.len(), 1);
        assert_eq!(text_file.hunks[0].lines[0].new_lineno, Some(1));
    }

    #[test]
    fn local_git_snapshot_handles_non_git_unborn_head_and_untracked() {
        let base = std::env::temp_dir().join(format!(
            "starfane-git-diff-test-{}-{}",
            std::process::id(),
            id::now_ms()
        ));
        std::fs::create_dir_all(&base).unwrap();
        let non_git = base.join("plain-dir");
        std::fs::create_dir_all(&non_git).unwrap();

        let dummy_session: SessionRecord = serde_json::from_value(serde_json::json!({
            "session_id": "s-test",
            "agent": "codex",
            "state": "idle",
            "cwd": non_git.to_string_lossy(),
        }))
        .unwrap();

        // 1. Non-git directory gracefully returns None -> is_git_repo: false.
        let snap = collect_local_git_snapshot(
            &dummy_session,
            non_git.to_str().unwrap(),
            None,
            DEFAULT_DIFF_CONTEXT,
            false,
            false,
        )
        .unwrap();
        assert!(snap.is_none());

        // 2. Fresh `git init` (unborn HEAD) with staged + untracked files.
        let repo = base.join("unborn-repo");
        std::fs::create_dir_all(&repo).unwrap();
        let status = Command::new("git")
            .arg("init")
            .arg(&repo)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        assert!(status.success());

        std::fs::write(repo.join("staged.rs"), "pub fn staged() -> i32 { 42 }\n").unwrap();
        std::fs::write(repo.join("untracked.txt"), "first line\nsecond line\n").unwrap();
        std::fs::write(repo.join(".env.local"), "API_KEY=supersecret\n").unwrap();
        let add_st = Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["add", "staged.rs"])
            .status()
            .unwrap();
        assert!(add_st.success());

        let mut repo_session = dummy_session;
        repo_session.cwd = Some(repo.to_string_lossy().into_owned());
        let raw = collect_local_git_snapshot(
            &repo_session,
            repo.to_str().unwrap(),
            None,
            DEFAULT_DIFF_CONTEXT,
            false,
            true,
        )
        .unwrap()
        .expect("git snapshot");
        let resp = assemble_git_diff_response("s-test".into(), "local".into(), raw, false);
        assert!(resp.is_git_repo);
        assert_eq!(resp.summary.files_changed, 2);
        assert_eq!(resp.summary.insertions, 3);
        assert_eq!(resp.summary.deletions, 0);
        assert!(resp
            .files
            .iter()
            .any(|f| f.path == "staged.rs" && f.status == "added"));
        assert!(resp
            .files
            .iter()
            .any(|f| f.path == "untracked.txt" && f.status == "untracked" && f.insertions == 2));
        assert!(!resp.files.iter().any(|f| f.path == ".env.local"));

        // 3. `stat_only: true` returns accurate counts with empty hunks.
        let stat_raw = collect_local_git_snapshot(
            &repo_session,
            repo.to_str().unwrap(),
            None,
            DEFAULT_DIFF_CONTEXT,
            true,
            true,
        )
        .unwrap()
        .expect("stat_only snapshot");
        let stat_resp = assemble_git_diff_response("s-test".into(), "local".into(), stat_raw, true);
        assert!(stat_resp.is_git_repo);
        assert_eq!(stat_resp.summary.files_changed, 2);
        assert_eq!(stat_resp.summary.insertions, 3);
        assert!(stat_resp.files.iter().all(|f| f.hunks.is_empty()));

        // 4. `build_handoff_diff_attachment` caps <= 16 KiB and omits secrets.
        let att = build_handoff_diff_attachment(&resp, 16 * 1024);
        assert!(att.stat.as_deref().unwrap_or("").contains("staged.rs"));
        assert!(att
            .patch
            .as_deref()
            .unwrap_or("")
            .contains("pub fn staged()"));
        assert!(!att.patch.as_deref().unwrap_or("").contains("API_KEY"));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn parse_porcelain_branch_header_variants() {
        let (b1, rest1) =
            parse_porcelain_branch_header("## main...origin/main [ahead 1]\n M foo.rs\n");
        assert_eq!(b1.branch.as_deref(), Some("main"));
        assert_eq!(b1.head_exists, Some(true));
        assert_eq!(rest1, " M foo.rs\n");

        let (b2, rest2) =
            parse_porcelain_branch_header("## No commits yet on feature/x\n?? a.txt\n");
        assert_eq!(b2.branch.as_deref(), Some("feature/x"));
        assert_eq!(b2.head_exists, Some(false));
        assert_eq!(rest2, "?? a.txt\n");

        let (b3, rest3) = parse_porcelain_branch_header("## HEAD (no branch)\n");
        assert_eq!(b3.branch, None);
        assert_eq!(b3.head_exists, Some(true));
        assert_eq!(rest3, "");
    }
}
