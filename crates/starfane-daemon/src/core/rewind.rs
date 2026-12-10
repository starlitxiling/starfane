//! Cross-agent `/rewind` engine: pre-turn Git tree checkpoints, diff previews, code restore,
//! and clean conversation continuation/handoff across local and remote SSH hosts.

use super::git_diff::{
    build_remote_exec_for_host, is_allowed_local_workspace_dir, run_local_git_capped,
    run_local_git_with_env_and_stdin,
};
use super::state::{PendingRewindCut, SessionCheckpoint, State};
use super::transcript::{
    resolve_transcript_path_with_home, TranscriptMessageKind, TranscriptQuery, TranscriptRole,
};
use super::{lock, strip_host_colon_prefix, util, Core};
use crate::nodes::{extract_codex_turns_from_page, CodexTurnSummary};
use crate::remote_mirror::RemoteTranscriptMirror;
use serde::{Deserialize, Serialize};
use starfane_proto::{
    id, AgentKind, ApiError, DeliveryStatus, DispatchTarget, Effort, ErrorCode, HostId, SessionId,
    SessionRecord, SessionState, LOCAL_HOST_ID,
};
use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, BufWriter, Lines};

const LOCAL_CKPT_TIMEOUT: Duration = Duration::from_secs(4);
const REMOTE_CKPT_TIMEOUT: Duration = Duration::from_secs(6);
const MAX_CHECKPOINT_DIFF_CACHE_ENTRIES: usize = 512;
const MAX_UNTRACKED_CKPT_BYTES: u64 = 2 * 1024 * 1024;
const MAX_UNTRACKED_CKPT_FILES: usize = 400;
const MAX_STORED_PROMPT_BYTES: usize = 8 * 1024;
const MAX_HANDOFF_CONTEXT_BYTES: usize = 8 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointDiffStats {
    pub valid: bool,
    pub files_changed: usize,
    pub insertions: usize,
    pub deletions: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointView {
    pub id: String,
    /// `"turn"` or `"pre_rewind"`.
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_index: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_ms: Option<u64>,
    pub prompt_preview: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_text: Option<String>,
    pub has_code_snapshot: bool,
    pub snapshot_valid: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tree_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff_from_current: Option<CheckpointDiffStats>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionCheckpointsResponse {
    pub session_id: String,
    pub host_id: String,
    pub agent: String,
    pub is_git_repo: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo_root: Option<String>,
    pub supports_native_tui: bool,
    #[serde(default)]
    pub supports_inplace_rewind: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inplace_strategy: Option<String>,
    pub checkpoints: Vec<CheckpointView>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RewindSessionRequest {
    /// `"code" | "conversation" | "both"` (defaults to `"conversation"` for `native_tui`, `"both"` otherwise).
    #[serde(default)]
    pub mode: String,
    /// `"inplace" | "handoff" | "native_tui"` (defaults to `"handoff"`).
    #[serde(default)]
    pub strategy: Option<String>,
    #[serde(default)]
    pub checkpoint_id: Option<String>,
    #[serde(default)]
    pub turn_index: Option<usize>,
    /// When `mode == "code"`, notify the live agent pane about the file rollback (default `true`).
    #[serde(default)]
    pub notify_agent: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RewindSessionResponse {
    pub ok: bool,
    pub session_id: String,
    pub mode: String,
    pub strategy: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backup_checkpoint_id: Option<String>,
    #[serde(default)]
    pub restored_files: usize,
    #[serde(default)]
    pub removed_files: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_pane_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub draft_prompt: Option<String>,
    #[serde(default)]
    pub switch_to_raw: bool,
    #[serde(default)]
    pub navigated_to_turn: bool,
    #[serde(default)]
    pub suspended_old_session: bool,
    #[serde(default)]
    pub context_handoff_pending: bool,
}

#[derive(Debug, Clone)]
struct CapturedGitTree {
    repo_root: String,
    tree_sha: String,
    head_sha: Option<String>,
}

#[derive(Debug, Clone)]
struct RestoredGitOutcome {
    repo_root: String,
    backup_tree_sha: String,
    backup_head_sha: Option<String>,
    restored_files: usize,
    removed_files: usize,
}

#[derive(Debug, Clone)]
struct TranscriptUserTurn {
    turn_index: usize,
    msg_vec_idx: usize,
    text: String,
    preview: String,
    ts_ms: Option<u64>,
}

struct TempFileGuard(PathBuf);

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

fn err_conflict(msg: impl Into<String>) -> ApiError {
    ApiError::new(ErrorCode::Conflict, msg)
}

fn is_valid_git_sha(raw: &str) -> bool {
    let t = raw.trim();
    (40..=64).contains(&t.len()) && t.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub(crate) fn is_synthetic_internal_user_msg(preview: &str) -> bool {
    preview.starts_with("[后台任务")
        || preview.starts_with("[Swarm 通知]")
        || preview.starts_with("Task id \"")
        || (preview.starts_with("[来自 ") && preview.contains("消息]"))
        || preview.starts_with("[starfane /rewind")
}

fn resolve_session_workdir(session: &SessionRecord) -> Option<(String, String)> {
    let host_id = session.effective_host_id().to_string();
    let raw = session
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
        })?;
    let clean = strip_host_colon_prefix(raw, &host_id).to_string();
    if clean.is_empty() || clean.contains('\0') {
        return None;
    }
    Some((host_id, clean))
}

fn parse_nul_paths(bytes: &[u8]) -> Vec<String> {
    bytes
        .split(|&b| b == 0)
        .filter(|slice| !slice.is_empty())
        .filter_map(|slice| {
            let s = String::from_utf8_lossy(slice).into_owned();
            if s.is_empty() || s == ".git" || s.starts_with(".git/") {
                None
            } else {
                Some(s)
            }
        })
        .collect()
}

fn is_safe_repo_rel_path(raw: &str) -> Option<&Path> {
    if raw.is_empty() || raw.contains('\0') {
        return None;
    }
    let p = Path::new(raw);
    let mut has_normal = false;
    for comp in p.components() {
        match comp {
            Component::Normal(seg) => {
                if seg == ".git" {
                    return None;
                }
                has_normal = true;
            }
            _ => return None,
        }
    }
    has_normal.then_some(p)
}

fn local_git_repo_root(
    session: &SessionRecord,
    workdir: &str,
) -> Result<Option<PathBuf>, ApiError> {
    let work_path = PathBuf::from(workdir);
    let canon_work = match std::fs::canonicalize(&work_path) {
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
        LOCAL_CKPT_TIMEOUT,
    )
    .map_err(ApiError::internal)?;
    if top.exit_code != Some(0) {
        return Ok(None);
    }
    let root_str = String::from_utf8_lossy(&top.stdout).trim().to_string();
    if root_str.is_empty() {
        return Ok(None);
    }
    let root_path = PathBuf::from(&root_str);
    let canon_root = std::fs::canonicalize(&root_path).unwrap_or(root_path);
    if !is_allowed_local_workspace_dir(&canon_root, session) {
        return Err(ApiError::new(
            ErrorCode::GateRejected,
            format!(
                "git root {} is outside allowed directories",
                canon_root.display()
            ),
        ));
    }
    Ok(Some(canon_root))
}

fn capture_local_git_tree_in_repo(canon_root: &Path) -> Result<CapturedGitTree, ApiError> {
    let head_out = run_local_git_capped(
        canon_root,
        &["rev-parse", "--verify", "--quiet", "HEAD"],
        256,
        LOCAL_CKPT_TIMEOUT,
    )
    .map_err(ApiError::internal)?;
    let head_sha = (head_out.exit_code == Some(0))
        .then(|| String::from_utf8_lossy(&head_out.stdout).trim().to_string())
        .filter(|s| is_valid_git_sha(s));

    let tracked_dirty = if head_sha.is_some() {
        let d = run_local_git_capped(
            canon_root,
            &["diff", "--name-only", "-z", "HEAD"],
            2 * 1024 * 1024,
            LOCAL_CKPT_TIMEOUT,
        )
        .map_err(ApiError::internal)?;
        parse_nul_paths(&d.stdout)
    } else {
        let d = run_local_git_capped(
            canon_root,
            &["ls-files", "--cached", "-z"],
            2 * 1024 * 1024,
            LOCAL_CKPT_TIMEOUT,
        )
        .map_err(ApiError::internal)?;
        parse_nul_paths(&d.stdout)
    };

    let untracked_out = run_local_git_capped(
        canon_root,
        &["ls-files", "--others", "--exclude-standard", "-z"],
        2 * 1024 * 1024,
        LOCAL_CKPT_TIMEOUT,
    )
    .map_err(ApiError::internal)?;
    let mut untracked_filtered = Vec::new();
    for rel in parse_nul_paths(&untracked_out.stdout) {
        if untracked_filtered.len() >= MAX_UNTRACKED_CKPT_FILES {
            break;
        }
        if let Some(rel_p) = is_safe_repo_rel_path(&rel) {
            let full = canon_root.join(rel_p);
            if let Ok(meta) = std::fs::symlink_metadata(&full) {
                if meta.file_type().is_symlink() || meta.len() <= MAX_UNTRACKED_CKPT_BYTES {
                    untracked_filtered.push(rel);
                }
            }
        }
    }

    if head_sha.is_some() && tracked_dirty.is_empty() && untracked_filtered.is_empty() {
        let tree_out = run_local_git_capped(
            canon_root,
            &["rev-parse", "--verify", "--quiet", "HEAD^{tree}"],
            256,
            LOCAL_CKPT_TIMEOUT,
        )
        .map_err(ApiError::internal)?;
        let tree_sha = String::from_utf8_lossy(&tree_out.stdout).trim().to_string();
        if tree_out.exit_code == Some(0) && is_valid_git_sha(&tree_sha) {
            return Ok(CapturedGitTree {
                repo_root: canon_root.to_string_lossy().into_owned(),
                tree_sha,
                head_sha,
            });
        }
    }

    let tmp_idx =
        TempFileGuard(std::env::temp_dir().join(format!("starfane-ckpt-idx-{}", id::new_id("CK"))));
    let idx_str = tmp_idx.0.to_string_lossy().into_owned();
    let idx_env = [("GIT_INDEX_FILE", idx_str.as_str())];

    let init_args = if head_sha.is_some() {
        vec!["read-tree", "HEAD"]
    } else {
        vec!["read-tree", "--empty"]
    };
    let init_out = run_local_git_with_env_and_stdin(
        canon_root,
        &init_args,
        &idx_env,
        None,
        4096,
        LOCAL_CKPT_TIMEOUT,
    )
    .map_err(ApiError::internal)?;
    if init_out.exit_code != Some(0) {
        return Err(ApiError::internal("git read-tree failed for checkpoint"));
    }

    let mut seen = HashSet::new();
    let mut stdin_buf = Vec::new();
    for p in tracked_dirty.into_iter().chain(untracked_filtered) {
        if seen.insert(p.clone()) {
            stdin_buf.extend_from_slice(p.as_bytes());
            stdin_buf.push(0);
        }
    }
    if !stdin_buf.is_empty() {
        let up_out = run_local_git_with_env_and_stdin(
            canon_root,
            &["update-index", "--add", "--remove", "-z", "--stdin"],
            &idx_env,
            Some(&stdin_buf),
            4096,
            LOCAL_CKPT_TIMEOUT,
        )
        .map_err(ApiError::internal)?;
        if up_out.exit_code != Some(0) {
            return Err(ApiError::internal("git update-index failed for checkpoint"));
        }
    }

    let write_out = run_local_git_with_env_and_stdin(
        canon_root,
        &["write-tree"],
        &idx_env,
        None,
        256,
        LOCAL_CKPT_TIMEOUT,
    )
    .map_err(ApiError::internal)?;
    let tree_sha = String::from_utf8_lossy(&write_out.stdout)
        .trim()
        .to_string();
    if write_out.exit_code != Some(0) || !is_valid_git_sha(&tree_sha) {
        return Err(ApiError::internal("git write-tree failed for checkpoint"));
    }

    Ok(CapturedGitTree {
        repo_root: canon_root.to_string_lossy().into_owned(),
        tree_sha,
        head_sha,
    })
}

fn parse_numstat_record<'a, I>(rec: &'a str, rest: &mut I) -> Option<(usize, usize, String)>
where
    I: Iterator<Item = &'a str>,
{
    let mut cols = rec.splitn(3, '\t');
    let ins_s = cols.next()?;
    let del_s = cols.next()?;
    let path_part = cols.next()?;
    // Renamed records under `-z` leave path_part empty and put old/new in next two NUL fields.
    let file_path = if path_part.is_empty() {
        let _old = rest.next();
        rest.next().unwrap_or("").to_string()
    } else {
        path_part.to_string()
    };
    let ins = ins_s.parse::<usize>().unwrap_or(0);
    let del = del_s.parse::<usize>().unwrap_or(0);
    Some((ins, del, file_path))
}

fn parse_numstat_z(stdout: &[u8]) -> (usize, usize, usize, Vec<String>) {
    let raw = String::from_utf8_lossy(stdout);
    let mut files_changed = 0usize;
    let mut insertions = 0usize;
    let mut deletions = 0usize;
    let mut files = Vec::new();
    let mut parts = raw.split('\0');
    while let Some(rec) = parts.next() {
        if rec.is_empty() {
            continue;
        }
        let Some((ins, del, file_path)) = parse_numstat_record(rec, &mut parts) else {
            continue;
        };
        files_changed += 1;
        insertions += ins;
        deletions += del;
        if !file_path.is_empty() && files.len() < 20 {
            files.push(file_path);
        }
    }
    (files_changed, insertions, deletions, files)
}

#[derive(Default)]
struct CheckpointDiffCache {
    seq: u64,
    entries: HashMap<(PathBuf, String, String), (u64, CheckpointDiffStats)>,
}

impl CheckpointDiffCache {
    fn get(&mut self, key: &(PathBuf, String, String)) -> Option<CheckpointDiffStats> {
        self.seq = self.seq.wrapping_add(1);
        let seq = self.seq;
        let entry = self.entries.get_mut(key)?;
        entry.0 = seq;
        Some(entry.1.clone())
    }

    fn insert(&mut self, key: (PathBuf, String, String), val: CheckpointDiffStats) {
        self.seq = self.seq.wrapping_add(1);
        let seq = self.seq;
        if !self.entries.contains_key(&key)
            && self.entries.len() >= MAX_CHECKPOINT_DIFF_CACHE_ENTRIES
        {
            if let Some(victim) = self
                .entries
                .iter()
                .min_by_key(|(_, (s, _))| *s)
                .map(|(k, _)| k.clone())
            {
                self.entries.remove(&victim);
            }
        }
        self.entries.insert(key, (seq, val));
    }
}

fn diff_tree_cache() -> &'static std::sync::Mutex<CheckpointDiffCache> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<CheckpointDiffCache>> =
        std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(CheckpointDiffCache::default()))
}

fn parse_batch_numstat_z(stdout: &[u8]) -> HashMap<String, (usize, usize, usize, Vec<String>)> {
    let raw = String::from_utf8_lossy(stdout);
    let mut results: HashMap<String, (usize, usize, usize, Vec<String>)> = HashMap::new();
    let mut active_sha: Option<String> = None;
    let mut parts = raw.split('\0');
    while let Some(mut chunk) = parts.next() {
        loop {
            let Some(nl) = chunk.find('\n') else {
                break;
            };
            let line = &chunk[..nl];
            if !line.contains('\t') {
                if let Some((lhs, rhs)) = line.split_once(' ') {
                    if is_valid_git_sha(lhs) && is_valid_git_sha(rhs) {
                        active_sha = Some(lhs.to_string());
                        results.entry(lhs.to_string()).or_default();
                        chunk = &chunk[nl + 1..];
                        continue;
                    }
                }
            }
            break;
        }
        if chunk.is_empty() {
            continue;
        }
        let Some((ins, del, file_path)) = parse_numstat_record(chunk, &mut parts) else {
            continue;
        };
        if let Some(ref sha) = active_sha {
            let acc = results.entry(sha.clone()).or_default();
            acc.0 += 1;
            acc.1 += ins;
            acc.2 += del;
            if !file_path.is_empty() && acc.3.len() < 20 {
                acc.3.push(file_path);
            }
        }
    }
    results
}

type DiffStatsBatch = (bool, Option<String>, HashMap<String, CheckpointDiffStats>);

fn local_diff_stats(
    session: &SessionRecord,
    workdir: &str,
    tree_shas: &[String],
) -> Result<DiffStatsBatch, ApiError> {
    let Some(canon_root) = local_git_repo_root(session, workdir)? else {
        return Ok((false, None, HashMap::new()));
    };
    let repo_root = canon_root.to_string_lossy().into_owned();
    let cur = capture_local_git_tree_in_repo(&canon_root)?;
    let mut out = HashMap::new();
    let mut unique_valid: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for sha in tree_shas {
        if is_valid_git_sha(sha) && seen.insert(sha.clone()) {
            unique_valid.push(sha.clone());
        }
    }
    if unique_valid.is_empty() {
        return Ok((true, Some(repo_root), out));
    }

    // 1. Validate all candidate trees with a single `git cat-file --batch-check`.
    let mut batch_stdin = String::with_capacity(unique_valid.len() * 49);
    for sha in &unique_valid {
        batch_stdin.push_str(sha);
        batch_stdin.push_str("^{tree}\n");
    }
    let check_out = run_local_git_with_env_and_stdin(
        &canon_root,
        &["cat-file", "--batch-check"],
        &[],
        Some(batch_stdin.as_bytes()),
        512 * 1024,
        LOCAL_CKPT_TIMEOUT,
    )
    .map_err(ApiError::internal)?;
    let check_str = String::from_utf8_lossy(&check_out.stdout);
    let check_lines: Vec<&str> = check_str.lines().collect();

    let mut uncached: Vec<String> = Vec::new();
    {
        let mut cache = lock(diff_tree_cache());
        for (idx, sha) in unique_valid.iter().enumerate() {
            let line = check_lines.get(idx).copied().unwrap_or("");
            let is_valid = check_out.exit_code == Some(0)
                && !line.ends_with(" missing")
                && line.contains(" tree ");
            if !is_valid {
                out.insert(
                    sha.clone(),
                    CheckpointDiffStats {
                        valid: false,
                        files_changed: 0,
                        insertions: 0,
                        deletions: 0,
                        files: Vec::new(),
                    },
                );
                continue;
            }
            if sha == &cur.tree_sha {
                out.insert(
                    sha.clone(),
                    CheckpointDiffStats {
                        valid: true,
                        files_changed: 0,
                        insertions: 0,
                        deletions: 0,
                        files: Vec::new(),
                    },
                );
                continue;
            }
            if let Some(hit) = cache.get(&(canon_root.clone(), sha.clone(), cur.tree_sha.clone())) {
                out.insert(sha.clone(), hit);
            } else {
                uncached.push(sha.clone());
            }
        }
    }

    if !uncached.is_empty() {
        // 2. Compute diffs for all uncached valid trees in one `git diff-tree --stdin` invocation.
        let mut diff_stdin = String::with_capacity(uncached.len() * 84);
        for sha in &uncached {
            diff_stdin.push_str(sha);
            diff_stdin.push(' ');
            diff_stdin.push_str(&cur.tree_sha);
            diff_stdin.push('\n');
        }
        let batch_diff = run_local_git_with_env_and_stdin(
            &canon_root,
            &["diff-tree", "--numstat", "-r", "-z", "--stdin"],
            &[],
            Some(diff_stdin.as_bytes()),
            4 * 1024 * 1024,
            LOCAL_CKPT_TIMEOUT,
        )
        .map_err(ApiError::internal)?;

        let mut parsed = if batch_diff.exit_code == Some(0) && !batch_diff.truncated {
            parse_batch_numstat_z(&batch_diff.stdout)
        } else {
            HashMap::new()
        };

        let mut new_entries: Vec<(String, CheckpointDiffStats)> =
            Vec::with_capacity(uncached.len());
        for sha in uncached {
            let stats =
                if let Some((files_changed, insertions, deletions, files)) = parsed.remove(&sha) {
                    CheckpointDiffStats {
                        valid: true,
                        files_changed,
                        insertions,
                        deletions,
                        files,
                    }
                } else {
                    // Fallback for truncated huge multi-tree responses: run bounded single-tree diff.
                    let diff_out = run_local_git_with_env_and_stdin(
                        &canon_root,
                        &["diff-tree", "--numstat", "-r", "-z", &sha, &cur.tree_sha],
                        &[],
                        None,
                        512 * 1024,
                        LOCAL_CKPT_TIMEOUT,
                    )
                    .map_err(ApiError::internal)?;
                    let (files_changed, insertions, deletions, files) =
                        parse_numstat_z(&diff_out.stdout);
                    CheckpointDiffStats {
                        valid: true,
                        files_changed,
                        insertions,
                        deletions,
                        files,
                    }
                };
            out.insert(sha.clone(), stats.clone());
            new_entries.push((sha, stats));
        }

        let mut cache = lock(diff_tree_cache());
        for (sha, stats) in new_entries {
            cache.insert((canon_root.clone(), sha, cur.tree_sha.clone()), stats);
        }
    }

    Ok((true, Some(repo_root), out))
}

fn restore_local_git_tree(
    session: &SessionRecord,
    workdir: &str,
    target_tree_sha: &str,
) -> Result<RestoredGitOutcome, ApiError> {
    if !is_valid_git_sha(target_tree_sha) {
        return Err(ApiError::bad_request("invalid git tree sha"));
    }
    let Some(canon_root) = local_git_repo_root(session, workdir)? else {
        return Err(err_conflict("workspace is not a Git repository"));
    };
    let spec = format!("{target_tree_sha}^{{tree}}");
    let valid = run_local_git_capped(
        &canon_root,
        &["cat-file", "-e", &spec],
        64,
        LOCAL_CKPT_TIMEOUT,
    )
    .map_err(ApiError::internal)?
    .exit_code
        == Some(0);
    if !valid {
        return Err(err_conflict(
            "checkpoint Git tree object is missing or expired",
        ));
    }

    let backup = capture_local_git_tree_in_repo(&canon_root)?;
    if backup.tree_sha == target_tree_sha {
        return Ok(RestoredGitOutcome {
            repo_root: backup.repo_root,
            backup_tree_sha: backup.tree_sha,
            backup_head_sha: backup.head_sha,
            restored_files: 0,
            removed_files: 0,
        });
    }

    let numstat = run_local_git_capped(
        &canon_root,
        &[
            "diff-tree",
            "--numstat",
            "-r",
            "-z",
            &backup.tree_sha,
            target_tree_sha,
        ],
        512 * 1024,
        LOCAL_CKPT_TIMEOUT,
    )
    .map_err(ApiError::internal)?;
    let (changed_total, _, _, _) = parse_numstat_z(&numstat.stdout);

    // 1. Delete files created after target checkpoint (present in `backup`, absent in `target`).
    let del_out = run_local_git_capped(
        &canon_root,
        &[
            "diff-tree",
            "--diff-filter=D",
            "-r",
            "--name-only",
            "-z",
            &backup.tree_sha,
            target_tree_sha,
        ],
        512 * 1024,
        LOCAL_CKPT_TIMEOUT,
    )
    .map_err(ApiError::internal)?;
    let to_remove = parse_nul_paths(&del_out.stdout);
    let mut removed_files = 0usize;
    for rel in to_remove {
        let Some(rel_p) = is_safe_repo_rel_path(&rel) else {
            continue;
        };
        let target_path = canon_root.join(rel_p);
        if let Ok(meta) = std::fs::symlink_metadata(&target_path) {
            if let Some(parent) = target_path.parent() {
                if let Ok(canon_parent) = std::fs::canonicalize(parent) {
                    if !canon_parent.starts_with(&canon_root) {
                        continue;
                    }
                }
            }
            if meta.is_dir() {
                let _ = std::fs::remove_dir_all(&target_path);
            } else if std::fs::remove_file(&target_path).is_ok() {
                removed_files += 1;
            }
            // Prune newly empty parent dirs up to `canon_root`.
            let mut cur_dir = target_path.parent().map(Path::to_path_buf);
            while let Some(d) = cur_dir {
                if d == canon_root || !d.starts_with(&canon_root) {
                    break;
                }
                if std::fs::remove_dir(&d).is_err() {
                    break;
                }
                cur_dir = d.parent().map(Path::to_path_buf);
            }
        }
    }

    // 2. Restore files from target tree using isolated temporary index.
    let tmp_idx =
        TempFileGuard(std::env::temp_dir().join(format!("starfane-rst-idx-{}", id::new_id("RS"))));
    let idx_str = tmp_idx.0.to_string_lossy().into_owned();
    let idx_env = [("GIT_INDEX_FILE", idx_str.as_str())];
    let read_out = run_local_git_with_env_and_stdin(
        &canon_root,
        &["read-tree", target_tree_sha],
        &idx_env,
        None,
        4096,
        LOCAL_CKPT_TIMEOUT,
    )
    .map_err(ApiError::internal)?;
    if read_out.exit_code != Some(0) {
        return Err(ApiError::internal(
            "git read-tree failed during rewind restore",
        ));
    }
    let co_out = run_local_git_with_env_and_stdin(
        &canon_root,
        &["checkout-index", "-a", "-f"],
        &idx_env,
        None,
        4096,
        LOCAL_CKPT_TIMEOUT,
    )
    .map_err(ApiError::internal)?;
    if co_out.exit_code != Some(0) {
        return Err(ApiError::internal(
            "git checkout-index failed during rewind restore",
        ));
    }

    Ok(RestoredGitOutcome {
        repo_root: backup.repo_root,
        backup_tree_sha: backup.tree_sha,
        backup_head_sha: backup.head_sha,
        restored_files: changed_total.saturating_sub(removed_files),
        removed_files,
    })
}

const REMOTE_CHECKPOINT_PY: &str = r#"
import json, os, re, subprocess, sys, tempfile

MAX_UNTRACKED_BYTES = 2 * 1024 * 1024
MAX_UNTRACKED_FILES = 400
SHA_RE = re.compile(r'^[0-9a-f]{40,64}$')

def out(obj):
    sys.stdout.write(json.dumps(obj, ensure_ascii=False))
    sys.exit(0)

def fail(code, msg):
    out({"ok": False, "code": code, "msg": msg})

def run_git(cwd, args, env_extra=None, stdin_bytes=None):
    env = dict(os.environ)
    env["GIT_TERMINAL_PROMPT"] = "0"
    if env_extra:
        env.update(env_extra)
    p = subprocess.run(
        ["git", "--no-optional-locks", "-c", "core.quotePath=false", "-C", cwd] + args,
        input=stdin_bytes,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        env=env,
        timeout=5,
    )
    return p.returncode, p.stdout, p.stderr

def parse_nul(b):
    res = []
    for item in b.split(b'\x00'):
        if not item:
            continue
        s = item.decode('utf-8', 'replace')
        if s and s != '.git' and not s.startswith('.git/'):
            res.append(s)
    return res

def safe_rel(raw):
    if not raw or '\x00' in raw or os.path.isabs(raw):
        return None
    norm = os.path.normpath(raw)
    if norm in ('', '.', '..') or norm.startswith('..' + os.sep) or '.git' in norm.split(os.sep):
        return None
    return norm

def capture_tree(repo):
    rc, h_out, _ = run_git(repo, ["rev-parse", "--verify", "--quiet", "HEAD"])
    head = h_out.decode('utf-8', 'replace').strip() if rc == 0 else None
    if head and not SHA_RE.match(head):
        head = None

    if head:
        _, d_out, _ = run_git(repo, ["diff", "--name-only", "-z", "HEAD"])
        tracked = parse_nul(d_out)
    else:
        _, d_out, _ = run_git(repo, ["ls-files", "--cached", "-z"])
        tracked = parse_nul(d_out)

    _, u_out, _ = run_git(repo, ["ls-files", "--others", "--exclude-standard", "-z"])
    untracked = []
    for rel in parse_nul(u_out):
        if len(untracked) >= MAX_UNTRACKED_FILES:
            break
        sr = safe_rel(rel)
        if not sr:
            continue
        full = os.path.join(repo, sr)
        try:
            st = os.lstat(full)
            if os.path.islink(full) or st.st_size <= MAX_UNTRACKED_BYTES:
                untracked.append(rel)
        except OSError:
            pass

    if head and not tracked and not untracked:
        rc_t, t_out, _ = run_git(repo, ["rev-parse", "--verify", "--quiet", "HEAD^{tree}"])
        t_sha = t_out.decode('utf-8', 'replace').strip()
        if rc_t == 0 and SHA_RE.match(t_sha):
            return t_sha, head

    fd, tmp_idx = tempfile.mkstemp(prefix="sf-ckpt-idx-")
    os.close(fd)
    try:
        os.unlink(tmp_idx)
    except OSError:
        pass
    try:
        idx_env = {"GIT_INDEX_FILE": tmp_idx}
        rc_i, _, _ = run_git(repo, ["read-tree", "HEAD" if head else "--empty"], env_extra=idx_env)
        if rc_i != 0:
            raise RuntimeError("git read-tree failed")
        seen = set()
        buf = bytearray()
        for p in tracked + untracked:
            if p not in seen:
                seen.add(p)
                buf.extend(p.encode('utf-8', 'surrogateescape'))
                buf.append(0)
        if buf:
            rc_u, _, _ = run_git(repo, ["update-index", "--add", "--remove", "-z", "--stdin"], env_extra=idx_env, stdin_bytes=bytes(buf))
            if rc_u != 0:
                raise RuntimeError("git update-index failed")
        rc_w, w_out, _ = run_git(repo, ["write-tree"], env_extra=idx_env)
        tree_sha = w_out.decode('utf-8', 'replace').strip()
        if rc_w != 0 or not SHA_RE.match(tree_sha):
            raise RuntimeError("git write-tree failed")
        return tree_sha, head
    finally:
        try:
            if os.path.exists(tmp_idx):
                os.unlink(tmp_idx)
        except OSError:
            pass

def parse_numstat(b):
    parts = b.decode('utf-8', 'replace').split('\x00')
    fc = ins = dels = 0
    files = []
    i = 0
    while i < len(parts):
        rec = parts[i]
        i += 1
        if not rec:
            continue
        cols = rec.split('\t', 2)
        if len(cols) < 3:
            continue
        ins_s, del_s, path_p = cols
        if not path_p and i + 1 < len(parts):
            i += 1
            path_p = parts[i]
            i += 1
        fc += 1
        if ins_s.isdigit():
            ins += int(ins_s)
        if del_s.isdigit():
            dels += int(del_s)
        if path_p and len(files) < 20:
            files.append(path_p)
    return {"files_changed": fc, "insertions": ins, "deletions": dels, "files": files}

try:
    req = json.loads(sys.stdin.read() or "{}")
except Exception as e:
    fail("bad_request", str(e))

op = req.get("op")
wd = (req.get("workdir") or "").strip()
if not wd or not os.path.isdir(wd):
    out({"ok": True, "is_git": False})

rc, top_out, _ = run_git(wd, ["rev-parse", "--show-toplevel"])
if rc != 0:
    out({"ok": True, "is_git": False})
repo = os.path.realpath(top_out.decode('utf-8', 'replace').strip())
if not repo or repo == "/":
    out({"ok": True, "is_git": False})

if op == "capture":
    tree_sha, head = capture_tree(repo)
    out({"ok": True, "is_git": True, "repo_root": repo, "tree_sha": tree_sha, "head_sha": head})

elif op == "diff_stats":
    cur_tree, _ = capture_tree(repo)
    stats = {}
    for sha in (req.get("tree_shas") or []):
        if not isinstance(sha, str) or not SHA_RE.match(sha) or sha in stats:
            continue
        rc_e, _, _ = run_git(repo, ["cat-file", "-e", sha + "^{tree}"])
        if rc_e != 0:
            stats[sha] = {"valid": False, "files_changed": 0, "insertions": 0, "deletions": 0, "files": []}
        elif sha == cur_tree:
            stats[sha] = {"valid": True, "files_changed": 0, "insertions": 0, "deletions": 0, "files": []}
        else:
            _, d_out, _ = run_git(repo, ["diff-tree", "--numstat", "-r", "-z", sha, cur_tree])
            ns = parse_numstat(d_out)
            ns["valid"] = True
            stats[sha] = ns
    out({"ok": True, "is_git": True, "repo_root": repo, "stats": stats})

elif op == "restore":
    target = (req.get("target_tree_sha") or "").strip()
    if not SHA_RE.match(target):
        fail("bad_request", "invalid target tree sha")
    rc_e, _, _ = run_git(repo, ["cat-file", "-e", target + "^{tree}"])
    if rc_e != 0:
        fail("conflict", "checkpoint Git tree object is missing or expired")
    backup_tree, backup_head = capture_tree(repo)
    if backup_tree == target:
        out({"ok": True, "is_git": True, "repo_root": repo, "backup_tree_sha": backup_tree, "backup_head_sha": backup_head, "restored_files": 0, "removed_files": 0})
    _, n_out, _ = run_git(repo, ["diff-tree", "--numstat", "-r", "-z", backup_tree, target])
    ns = parse_numstat(n_out)
    _, d_out, _ = run_git(repo, ["diff-tree", "--diff-filter=D", "-r", "--name-only", "-z", backup_tree, target])
    removed = 0
    for rel in parse_nul(d_out):
        sr = safe_rel(rel)
        if not sr:
            continue
        full = os.path.join(repo, sr)
        parent = os.path.realpath(os.path.dirname(full)) if os.path.exists(os.path.dirname(full)) else ""
        if parent and not (parent == repo or parent.startswith(repo + os.sep)):
            continue
        if os.path.lexists(full):
            try:
                if os.path.isdir(full) and not os.path.islink(full):
                    import shutil
                    shutil.rmtree(full)
                else:
                    os.unlink(full)
                    removed += 1
                cur_d = os.path.dirname(full)
                while cur_d and os.path.realpath(cur_d) != repo and os.path.realpath(cur_d).startswith(repo + os.sep):
                    try:
                        os.rmdir(cur_d)
                        cur_d = os.path.dirname(cur_d)
                    except OSError:
                        break
            except OSError:
                pass
    fd, tmp_idx = tempfile.mkstemp(prefix="sf-rst-idx-")
    os.close(fd)
    try:
        os.unlink(tmp_idx)
    except OSError:
        pass
    try:
        idx_env = {"GIT_INDEX_FILE": tmp_idx}
        rc1, _, _ = run_git(repo, ["read-tree", target], env_extra=idx_env)
        rc2, _, _ = run_git(repo, ["checkout-index", "-a", "-f"], env_extra=idx_env)
        if rc1 != 0 or rc2 != 0:
            fail("internal", "git checkout-index failed during remote restore")
    finally:
        try:
            if os.path.exists(tmp_idx):
                os.unlink(tmp_idx)
        except OSError:
            pass
    out({"ok": True, "is_git": True, "repo_root": repo, "backup_tree_sha": backup_tree, "backup_head_sha": backup_head, "restored_files": max(0, ns["files_changed"] - removed), "removed_files": removed})
else:
    fail("bad_request", "unknown op")
"#;

#[derive(Debug, Deserialize)]
struct RemotePyCheckpointResp {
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
    tree_sha: String,
    #[serde(default)]
    head_sha: Option<String>,
    #[serde(default)]
    backup_tree_sha: String,
    #[serde(default)]
    backup_head_sha: Option<String>,
    #[serde(default)]
    restored_files: usize,
    #[serde(default)]
    removed_files: usize,
    #[serde(default)]
    stats: HashMap<String, CheckpointDiffStats>,
}

async fn run_remote_checkpoint_py(
    core: &Core,
    host_id: &str,
    req_json: serde_json::Value,
    background: bool,
) -> Result<RemotePyCheckpointResp, ApiError> {
    let req_str = serde_json::to_string(&req_json).unwrap_or_else(|_| "{}".to_string());
    let req_q = starfane_tmux::ssh_universal_quote(&req_str);
    let py_q = starfane_tmux::ssh_universal_quote(REMOTE_CHECKPOINT_PY);
    let script = format!(
        "{}\nif command -v python3 >/dev/null 2>&1; then\n  printf '%s' {req_q} | python3 -c {py_q}\nelse\n  printf '%s' {req_q} | python -c {py_q}\nfi\n",
        starfane_tmux::REMOTE_SHELL_ENV_BOOTSTRAP
    );
    let host_owned = host_id.to_string();
    let hid = HostId::new(host_id);
    let conduit_out = if let Some(provider) = core.inner.remote_nodes.get(&hid).cloned() {
        provider
            .run_shell_cmd(&script, REMOTE_CKPT_TIMEOUT, background)
            .await?
    } else {
        None
    };
    let out = match conduit_out {
        Some(o) => o,
        None => {
            let (remote_exec, _) = build_remote_exec_for_host(core, host_id, REMOTE_CKPT_TIMEOUT)?;
            tokio::task::spawn_blocking(move || {
                remote_exec.run_shell_bytes(&script, None, REMOTE_CKPT_TIMEOUT)
            })
            .await
            .map_err(|e| ApiError::internal(format!("ssh checkpoint join: {e}")))?
            .map_err(|e| {
                ApiError::new(
                    ErrorCode::Unavailable,
                    format!("ssh {host_owned} checkpoint failed: {e}"),
                )
            })?
        }
    };

    if out.exit_code == Some(255) {
        return Err(ApiError::new(
            ErrorCode::Unavailable,
            format!("ssh {host_id} connection failed: {}", out.stderr.trim()),
        ));
    }
    let trimmed = String::from_utf8_lossy(&out.stdout);
    let parsed: RemotePyCheckpointResp = serde_json::from_str(trimmed.trim())
        .map_err(|e| ApiError::internal(format!("invalid remote checkpoint JSON: {e}")))?;
    if !parsed.ok {
        let code = match parsed.code.as_str() {
            "conflict" => ErrorCode::Conflict,
            "bad_request" => ErrorCode::BadRequest,
            _ => ErrorCode::Internal,
        };
        return Err(ApiError::new(code, parsed.msg));
    }
    Ok(parsed)
}

async fn capture_session_git_tree(
    core: &Core,
    session: &SessionRecord,
) -> Result<Option<CapturedGitTree>, ApiError> {
    let Some((host_id, workdir)) = resolve_session_workdir(session) else {
        return Ok(None);
    };
    if session.is_local_host() {
        let s = session.clone();
        let wd = workdir.clone();
        tokio::task::spawn_blocking(move || {
            let Some(root) = local_git_repo_root(&s, &wd)? else {
                return Ok(None);
            };
            capture_local_git_tree_in_repo(&root).map(Some)
        })
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?
    } else {
        let resp = run_remote_checkpoint_py(
            core,
            &host_id,
            serde_json::json!({ "op": "capture", "workdir": workdir }),
            true,
        )
        .await?;
        if !resp.is_git || !is_valid_git_sha(&resp.tree_sha) {
            return Ok(None);
        }
        Ok(Some(CapturedGitTree {
            repo_root: resp.repo_root,
            tree_sha: resp.tree_sha,
            head_sha: resp.head_sha,
        }))
    }
}

async fn fetch_diff_stats_for_trees(
    core: &Core,
    session: &SessionRecord,
    tree_shas: &[String],
) -> DiffStatsBatch {
    let Some((host_id, workdir)) = resolve_session_workdir(session) else {
        return (false, None, HashMap::new());
    };
    if session.is_local_host() {
        let s = session.clone();
        let wd = workdir.clone();
        let shas = tree_shas.to_vec();
        tokio::task::spawn_blocking(move || local_diff_stats(&s, &wd, &shas))
            .await
            .ok()
            .and_then(|r| r.ok())
            .unwrap_or((false, None, HashMap::new()))
    } else {
        match run_remote_checkpoint_py(
            core,
            &host_id,
            serde_json::json!({ "op": "diff_stats", "workdir": workdir, "tree_shas": tree_shas }),
            false,
        )
        .await
        {
            Ok(resp) => {
                let repo = (!resp.repo_root.trim().is_empty()).then_some(resp.repo_root);
                (resp.is_git, repo, resp.stats)
            }
            Err(_) => (false, None, HashMap::new()),
        }
    }
}

async fn restore_session_git_tree(
    core: &Core,
    session: &SessionRecord,
    target_tree_sha: &str,
) -> Result<RestoredGitOutcome, ApiError> {
    let Some((host_id, workdir)) = resolve_session_workdir(session) else {
        return Err(err_conflict("session has no working directory"));
    };
    if session.is_local_host() {
        let s = session.clone();
        let wd = workdir.clone();
        let target = target_tree_sha.to_string();
        tokio::task::spawn_blocking(move || restore_local_git_tree(&s, &wd, &target))
            .await
            .map_err(|e| ApiError::internal(e.to_string()))?
    } else {
        let resp = run_remote_checkpoint_py(
            core,
            &host_id,
            serde_json::json!({
                "op": "restore",
                "workdir": workdir,
                "target_tree_sha": target_tree_sha,
            }),
            false,
        )
        .await?;
        if !resp.is_git {
            return Err(err_conflict("workspace is not a Git repository"));
        }
        Ok(RestoredGitOutcome {
            repo_root: resp.repo_root,
            backup_tree_sha: resp.backup_tree_sha,
            backup_head_sha: resp.backup_head_sha,
            restored_files: resp.restored_files,
            removed_files: resp.removed_files,
        })
    }
}

fn extract_transcript_user_turns(
    messages: &[super::transcript::TranscriptMessage],
) -> Vec<TranscriptUserTurn> {
    let mut out = Vec::new();
    let mut u_idx = 0usize;
    for (i, m) in messages.iter().enumerate() {
        if m.role != TranscriptRole::User {
            continue;
        }
        let preview = util::sanitize_line(&m.text, 120);
        if is_synthetic_internal_user_msg(&preview) {
            continue;
        }
        u_idx += 1;
        out.push(TranscriptUserTurn {
            turn_index: u_idx,
            msg_vec_idx: i,
            text: truncate_utf8_bytes(&m.text, MAX_STORED_PROMPT_BYTES),
            preview: if preview.is_empty() {
                "(empty prompt)".to_string()
            } else {
                preview
            },
            ts_ms: m.ts_ms,
        });
    }
    out
}

fn prefix_matches(a: &str, b: &str) -> bool {
    let na = util::sanitize_line(a, 40);
    let nb = util::sanitize_line(b, 40);
    if na.is_empty() || nb.is_empty() {
        return false;
    }
    let short_a: String = na.chars().take(16).collect();
    let short_b: String = nb.chars().take(16).collect();
    na == nb || na.starts_with(&short_b) || nb.starts_with(&short_a)
}

fn match_persisted_to_turns<'a>(
    turns: &[TranscriptUserTurn],
    persisted_turns: &'a [&'a SessionCheckpoint],
) -> (
    Vec<Option<&'a SessionCheckpoint>>,
    Vec<&'a SessionCheckpoint>,
) {
    let mut matched: Vec<Option<&SessionCheckpoint>> = vec![None; turns.len()];
    let mut used = vec![false; persisted_turns.len()];

    // Pass 1: timestamp + prefix match (tolerance 60s around submit vs transcript log).
    for (t_idx, turn) in turns.iter().enumerate() {
        let mut best: Option<(usize, u64)> = None;
        for (c_idx, ck) in persisted_turns.iter().enumerate() {
            if used[c_idx] {
                continue;
            }
            let prefix_ok = prefix_matches(&turn.preview, &ck.prompt_preview);
            let dt = turn.ts_ms.map(|ts| ts.abs_diff(ck.created_ms)).unwrap_or(0);
            if prefix_ok
                && (turn.ts_ms.is_none() || dt <= 90_000)
                && best.is_none_or(|(_, b_dt)| dt < b_dt)
            {
                best = Some((c_idx, dt));
            }
        }
        if let Some((c_idx, _)) = best {
            used[c_idx] = true;
            matched[t_idx] = Some(persisted_turns[c_idx]);
        }
    }

    // Pass 2: explicit turn_hint fallback when timestamp wasn't close enough.
    for (c_idx, ck) in persisted_turns.iter().enumerate() {
        if used[c_idx] {
            continue;
        }
        if let Some(hint) = ck.turn_hint {
            if hint >= 1 && hint <= turns.len() && matched[hint - 1].is_none() {
                matched[hint - 1] = Some(ck);
                used[c_idx] = true;
            }
        }
    }

    let unmatched: Vec<&SessionCheckpoint> = persisted_turns
        .iter()
        .enumerate()
        .filter(|(i, _)| !used[*i])
        .map(|(_, c)| *c)
        .collect();
    (matched, unmatched)
}

fn build_rewind_handoff_context(
    messages: &[super::transcript::TranscriptMessage],
    cut_msg_idx: usize,
    target_turn: usize,
) -> Option<String> {
    if cut_msg_idx == 0 || target_turn <= 1 {
        return None;
    }
    let slice = &messages[..cut_msg_idx.min(messages.len())];
    let mut lines = Vec::new();
    for m in slice {
        let text = m.text.trim();
        if text.is_empty() {
            continue;
        }
        if m.role == TranscriptRole::Assistant
            && matches!(m.kind, Some(TranscriptMessageKind::Intermediate))
        {
            continue;
        }
        let clean = truncate_utf8_bytes(text, 1200);
        let role_lbl = match m.role {
            TranscriptRole::User => "User",
            TranscriptRole::Assistant => "Assistant",
            TranscriptRole::System => "System",
        };
        lines.push(format!("[{role_lbl}] {clean}"));
    }
    if lines.is_empty() {
        return None;
    }
    // Keep trailing turns within MAX_HANDOFF_CONTEXT_BYTES budget.
    let mut kept_rev = Vec::new();
    let mut used = 0usize;
    for l in lines.into_iter().rev() {
        if used + l.len() + 2 > MAX_HANDOFF_CONTEXT_BYTES && !kept_rev.is_empty() {
            break;
        }
        used += l.len() + 2;
        kept_rev.push(l);
    }
    kept_rev.reverse();
    Some(format!(
        "[starfane /rewind 上下文回溯] 已将对话上下文回溯至第 #{target_turn} 轮之前（裁掉了第 #{target_turn} 轮及之后的消息）。以下是保留的前序对话脉络：\n\n{}\n\n请先确认已承接上述上下文，等待我的下一步指令。",
        kept_rev.join("\n\n")
    ))
}

const CODEX_APP_SERVER_RPC_TIMEOUT: Duration = Duration::from_secs(15);

enum CodexLocalRpcOp {
    ListTurns {
        thread_id: String,
    },
    Revert {
        thread_id: String,
        before_turn_id: String,
    },
}

async fn send_codex_stdio_rpc(
    stdin: &mut BufWriter<tokio::process::ChildStdin>,
    lines: &mut Lines<BufReader<tokio::process::ChildStdout>>,
    req_id: i64,
    method: &str,
    params: serde_json::Value,
) -> Result<serde_json::Value, ApiError> {
    let payload = serde_json::json!({
        "jsonrpc": "2.0",
        "id": req_id,
        "method": method,
        "params": params,
    });
    let mut line = serde_json::to_string(&payload)
        .map_err(|e| ApiError::internal(format!("encode codex rpc {method}: {e}")))?;
    line.push('\n');
    stdin
        .write_all(line.as_bytes())
        .await
        .map_err(|e| ApiError::new(ErrorCode::Unavailable, format!("write codex rpc: {e}")))?;
    stdin
        .flush()
        .await
        .map_err(|e| ApiError::new(ErrorCode::Unavailable, format!("flush codex rpc: {e}")))?;

    let read_res = tokio::time::timeout(CODEX_APP_SERVER_RPC_TIMEOUT, async {
        loop {
            let Some(raw) = lines.next_line().await.map_err(|e| {
                ApiError::new(ErrorCode::Unavailable, format!("read codex rpc: {e}"))
            })?
            else {
                return Err(ApiError::new(
                    ErrorCode::Unavailable,
                    format!("codex app-server closed stdout while waiting for {method}"),
                ));
            };
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(obj) = serde_json::from_str::<serde_json::Value>(trimmed) else {
                continue;
            };
            if obj.get("id").and_then(|v| v.as_i64()) != Some(req_id) {
                continue;
            }
            if let Some(err) = obj.get("error") {
                let msg = err
                    .get("message")
                    .and_then(|v| v.as_str())
                    .map(str::to_string)
                    .unwrap_or_else(|| err.to_string());
                return Err(ApiError::bad_request(format!(
                    "codex app-server {method}: {msg}"
                )));
            }
            return Ok(obj
                .get("result")
                .cloned()
                .unwrap_or(serde_json::Value::Null));
        }
    })
    .await;

    match read_res {
        Ok(res) => res,
        Err(_) => Err(ApiError::new(
            ErrorCode::Unavailable,
            format!("codex app-server {method} timed out"),
        )),
    }
}

async fn run_codex_local_app_server_op(
    codex_bin: &str,
    op: CodexLocalRpcOp,
) -> Result<Vec<CodexTurnSummary>, ApiError> {
    let clean_bin = if codex_bin.trim().is_empty() {
        "codex"
    } else {
        codex_bin.trim()
    };
    let mut cmd = tokio::process::Command::new(clean_bin);
    cmd.args(["app-server", "--stdio"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = cmd.spawn().map_err(|e| {
        ApiError::new(
            ErrorCode::Unavailable,
            format!("spawn codex app-server ({clean_bin}): {e}"),
        )
    })?;
    let stdin_raw = child
        .stdin
        .take()
        .ok_or_else(|| ApiError::internal("codex app-server missing stdin"))?;
    let stdout_raw = child
        .stdout
        .take()
        .ok_or_else(|| ApiError::internal("codex app-server missing stdout"))?;
    let mut stdin = BufWriter::new(stdin_raw);
    let mut lines = BufReader::new(stdout_raw).lines();

    let res = async {
        send_codex_stdio_rpc(
            &mut stdin,
            &mut lines,
            1,
            "initialize",
            serde_json::json!({
                "clientInfo": { "name": "starfane", "version": "0.1.0" },
                "capabilities": serde_json::Value::Null,
            }),
        )
        .await?;

        match op {
            CodexLocalRpcOp::ListTurns { thread_id } => {
                let mut turns = Vec::new();
                let mut cursor: Option<String> = None;
                for page_idx in 0..25 {
                    let req_id = 2 + page_idx as i64;
                    let page = send_codex_stdio_rpc(
                        &mut stdin,
                        &mut lines,
                        req_id,
                        "thread/turns/list",
                        serde_json::json!({
                            "threadId": thread_id,
                            "cursor": cursor,
                            "limit": 100,
                            "sortDirection": "asc",
                            "itemsView": "summary",
                        }),
                    )
                    .await?;
                    let (mut chunk, next_cursor) = extract_codex_turns_from_page(&page);
                    turns.append(&mut chunk);
                    let Some(nxt) = next_cursor else {
                        break;
                    };
                    if cursor.as_deref() == Some(nxt.as_str()) {
                        break;
                    }
                    cursor = Some(nxt);
                }
                Ok(turns)
            }
            CodexLocalRpcOp::Revert {
                thread_id,
                before_turn_id,
            } => {
                send_codex_stdio_rpc(
                    &mut stdin,
                    &mut lines,
                    2,
                    "thread/resume",
                    serde_json::json!({ "threadId": thread_id }),
                )
                .await?;
                send_codex_stdio_rpc(
                    &mut stdin,
                    &mut lines,
                    3,
                    "thread/revert",
                    serde_json::json!({
                        "threadId": thread_id,
                        "beforeTurnId": before_turn_id,
                    }),
                )
                .await?;
                Ok(Vec::new())
            }
        }
    }
    .await;

    drop(stdin);
    let _ = child.kill().await;
    let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
    res
}

fn match_codex_before_turn_id(
    turns: &[CodexTurnSummary],
    target_cp: &CheckpointView,
) -> Option<String> {
    if turns.is_empty() {
        return None;
    }
    let target_text = target_cp
        .prompt_text
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(target_cp.prompt_preview.as_str());
    let target_idx_0 = target_cp.turn_index.and_then(|k| k.checked_sub(1));

    let text_matches: Vec<(usize, &CodexTurnSummary)> = turns
        .iter()
        .enumerate()
        .filter(|(_, t)| {
            if t.user_text.trim().is_empty() {
                return false;
            }
            let preview_t = util::sanitize_line(&t.user_text, 120);
            prefix_matches(&t.user_text, target_text)
                || prefix_matches(&preview_t, &target_cp.prompt_preview)
        })
        .collect();

    if !text_matches.is_empty() {
        let best = match target_idx_0 {
            Some(want) => text_matches
                .into_iter()
                .min_by_key(|(idx, _)| idx.abs_diff(want)),
            None => text_matches.into_iter().next(),
        };
        return best.map(|(_, t)| t.id.clone());
    }

    if let Some(k) = target_cp.turn_index.filter(|&k| k >= 1) {
        let non_synth: Vec<&CodexTurnSummary> = turns
            .iter()
            .filter(|t| {
                let p = util::sanitize_line(&t.user_text, 120);
                !p.is_empty() && !is_synthetic_internal_user_msg(&p)
            })
            .collect();
        if let Some(t) = non_synth.get(k - 1) {
            return Some(t.id.clone());
        }
        return turns.get(k - 1).map(|t| t.id.clone());
    }

    None
}

fn resolve_target_checkpoint(
    checkpoints: &[CheckpointView],
    req: &RewindSessionRequest,
) -> Result<CheckpointView, ApiError> {
    if let Some(cid) = req
        .checkpoint_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        checkpoints
            .iter()
            .find(|c| c.id == cid)
            .cloned()
            .ok_or_else(|| ApiError::not_found(format!("checkpoint {cid} not found")))
    } else if let Some(tidx) = req.turn_index {
        checkpoints
            .iter()
            .find(|c| c.turn_index == Some(tidx))
            .cloned()
            .ok_or_else(|| ApiError::not_found(format!("turn #{tidx} not found")))
    } else {
        Err(ApiError::bad_request(
            "checkpoint_id or turn_index is required",
        ))
    }
}

fn is_rewind_tui_menu_open(screen: &str) -> bool {
    let lower = screen.to_ascii_lowercase();
    if lower.contains("rewind conversation") || lower.contains("rewind chat") {
        return true;
    }
    let has_nav = lower.contains("navigate") && lower.contains("cancel");
    let has_items =
        lower.contains("(current)") || (lower.contains("of ") && lower.contains("items"));
    has_nav && (has_items || lower.contains("rewind") || lower.contains("restore"))
}

fn is_agy_transcript_mode_open(screen: &str) -> bool {
    let lower = screen.to_ascii_lowercase();
    (lower.contains("transcript") && (lower.contains("q close") || lower.contains("r rewind")))
        || (lower.contains("press r again to rewind"))
}

fn is_claude_rewind_action_menu(screen: &str) -> bool {
    let lower = screen.to_ascii_lowercase();
    lower.contains("restore conversation")
        && (lower.contains("restore code")
            || lower.contains("never mind")
            || lower.contains("summarize"))
}

fn extract_tui_menu_cursor_line(screen: &str) -> Option<String> {
    for raw in screen.lines() {
        let t = raw.trim();
        let after = t
            .strip_prefix('>')
            .or_else(|| t.strip_prefix('❯'))
            .or_else(|| t.strip_prefix('›'));
        if let Some(rest) = after {
            let trimmed = rest.trim_start_matches(['\u{a0}', ' ']).trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

fn is_claude_conversation_only_option(line: &str) -> bool {
    let low = line.to_ascii_lowercase();
    let clean =
        low.trim_start_matches(|c: char| c.is_ascii_digit() || matches!(c, '.' | ')' | ' '));
    clean.contains("restore conversation") && !clean.contains("code")
}

fn is_rewind_box_divider(line: &str) -> bool {
    let t = line.trim();
    t.chars().count() >= 6 && t.chars().all(|c| matches!(c, '─' | '━' | '-' | '═' | '▔'))
}

fn is_empty_prompt_placeholder(text: &str) -> bool {
    let low = text.trim().to_ascii_lowercase();
    low.is_empty()
        || low.starts_with("try \"")
        || low.starts_with("try '")
        || low.starts_with("auto mode:")
        || low.starts_with("accept edits")
        || low.starts_with("plan mode")
        || low.starts_with("type your message")
        || low.starts_with("ask anything")
}

fn is_tui_tray_or_status_line(raw: &str) -> bool {
    let t = raw.trim();
    if t.is_empty() {
        return true;
    }
    if t.starts_with('●')
        || t.starts_with('○')
        || t.starts_with('┃')
        || t.starts_with('▸')
        || t.starts_with('↳')
    {
        return true;
    }
    let low = t.to_ascii_lowercase();
    low.contains("alt+s")
        || low.contains("alt+x")
        || low.contains("ctrl+o")
        || low.contains("esc to dismiss")
        || low.contains("esc to cancel")
        || low.contains("press ctrl+c")
        || low.contains("press ctrl-c")
        || low.contains("? for shortcuts")
        || low.contains("shift+tab")
}

/// Inspect the trailing lines of an AGY/Claude TUI pane capture and return `true` when
/// the idle input prompt currently holds user-typed draft text (ignoring placeholders and status rows).
fn is_tui_input_box_non_empty(agent: AgentKind, screen: &str) -> bool {
    let mut lines: Vec<&str> = screen.lines().collect();
    while lines.last().is_some_and(|l| l.trim().is_empty()) {
        lines.pop();
    }
    let tail_start = lines.len().saturating_sub(36);
    let tail = &lines[tail_start..];

    let mut prompt_idx: Option<usize> = None;
    let mut bottom_div_idx: Option<usize> = None;
    let mut dividers_seen = 0usize;
    for (idx, &raw) in tail.iter().enumerate().rev() {
        if is_rewind_box_divider(raw) {
            if let Some(prev_bottom) = bottom_div_idx {
                let tray_slice = &tail[(idx + 1)..prev_bottom];
                if dividers_seen < 4
                    && !tray_slice.is_empty()
                    && tray_slice.iter().all(|l| is_tui_tray_or_status_line(l))
                {
                    bottom_div_idx = Some(idx);
                    dividers_seen += 1;
                    continue;
                }
                // Hit top border divider or non-tray content before finding prompt marker; stop.
                break;
            } else if tail.len().saturating_sub(idx) <= 8 {
                bottom_div_idx = Some(idx);
                dividers_seen = 1;
                continue;
            }
        }
        let stripped = raw.trim_start_matches(['│', '┃', '║', ' ']);
        let has_marker = match agent {
            AgentKind::Claude => stripped.starts_with('❯') || stripped.starts_with("> "),
            AgentKind::Agy => stripped.starts_with('>') || stripped == ">",
            _ => {
                stripped.starts_with('>') || stripped.starts_with('❯') || stripped.starts_with('›')
            }
        };
        if has_marker {
            prompt_idx = Some(idx);
            break;
        }
    }
    let Some(p_idx) = prompt_idx else {
        return false;
    };
    let end_excl = bottom_div_idx.filter(|&d| d > p_idx).unwrap_or(tail.len());
    let mut collected = Vec::new();
    for (offset, &raw) in tail[p_idx..end_excl].iter().enumerate() {
        let mut s = raw.trim_start_matches(['│', '┃', '║', ' ']);
        if offset == 0 {
            s = s
                .strip_prefix('❯')
                .or_else(|| s.strip_prefix('>'))
                .or_else(|| s.strip_prefix('›'))
                .unwrap_or(s);
        }
        let clean = s.trim_matches(['\u{a0}', ' ', '\t', '\r']);
        if !clean.is_empty() {
            collected.push(clean);
        }
    }
    if collected.is_empty() {
        return false;
    }
    if collected.len() == 1 && is_empty_prompt_placeholder(collected[0]) {
        return false;
    }
    true
}

fn count_later_matching_turns(checkpoints: &[CheckpointView], target_cp: &CheckpointView) -> usize {
    let Some(target_idx) = target_cp.turn_index else {
        return 0;
    };
    checkpoints
        .iter()
        .filter(|c| {
            c.kind != "pre_rewind"
                && c.turn_index.is_some_and(|t| t > target_idx)
                && c.prompt_text
                    .as_deref()
                    .or(Some(c.prompt_preview.as_str()))
                    .is_some_and(|p| tui_cursor_matches_target(p, target_cp))
        })
        .count()
}

fn is_rewind_meta_or_divider_line(trimmed: &str) -> bool {
    if trimmed.is_empty() {
        return true;
    }
    if trimmed.chars().all(|c| matches!(c, '─' | '━' | '-' | '═')) {
        return true;
    }
    if trimmed.starts_with('[') && trimmed.contains("items]") {
        return true;
    }
    if trimmed.starts_with('(') && trimmed.ends_with(" ago)") {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    lower == "(just now)"
        || lower.starts_with("keyboard:")
        || lower.contains("esc cancel")
        || lower.contains("esc to cancel")
}

fn extract_tui_rewind_cursor(screen: &str) -> Option<(String, bool)> {
    if !is_rewind_tui_menu_open(screen) {
        return None;
    }
    let lines: Vec<&str> = screen.lines().collect();
    let footer_idx = lines
        .iter()
        .rposition(|l| {
            let low = l.trim().to_ascii_lowercase();
            low.starts_with("keyboard:")
                || (low.contains("navigate") && low.contains("cancel"))
                || (low.starts_with('[') && low.contains("items]"))
        })
        .unwrap_or(lines.len());
    let search_slice = &lines[..footer_idx];
    for (idx, raw) in search_slice.iter().enumerate().rev() {
        let t = raw.trim();
        let after = t
            .strip_prefix('>')
            .or_else(|| t.strip_prefix('❯'))
            .or_else(|| t.strip_prefix('›'));
        let Some(rest) = after else {
            continue;
        };
        let rest_t = rest.trim();
        if rest_t.is_empty() && t == ">" {
            continue;
        }
        let low = rest_t.to_ascii_lowercase();
        if low == "(current)" || low.starts_with("(current)") {
            return Some(("(current)".to_string(), true));
        }
        let mut parts = vec![rest_t.to_string()];
        for next_raw in search_slice.iter().skip(idx + 1).take(2) {
            let nt = next_raw.trim();
            if is_rewind_meta_or_divider_line(nt)
                || nt.starts_with('>')
                || nt.starts_with('❯')
                || nt.starts_with('›')
            {
                break;
            }
            parts.push(nt.to_string());
        }
        let joined = util::sanitize_line(&parts.join(" "), 160);
        return Some((joined, false));
    }
    None
}

fn normalize_ws_for_tui_match(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn tui_cursor_matches_target(cursor_text: &str, target_cp: &CheckpointView) -> bool {
    let clean = cursor_text
        .trim()
        .trim_end_matches("...")
        .trim_end_matches('…')
        .trim();
    if clean.is_empty() || clean.eq_ignore_ascii_case("(current)") {
        return false;
    }
    let cursor_norm = normalize_ws_for_tui_match(clean);
    if cursor_norm.is_empty() {
        return false;
    }
    let candidates = [
        target_cp.prompt_text.as_deref().unwrap_or(""),
        target_cp.prompt_preview.as_str(),
    ];
    for cand in candidates {
        let cand_clean = normalize_ws_for_tui_match(
            cand.trim()
                .trim_end_matches("...")
                .trim_end_matches('…')
                .trim(),
        );
        if cand_clean.is_empty() {
            continue;
        }
        if cursor_norm == cand_clean {
            return true;
        }
        if cursor_norm.chars().count() >= 6 && cand_clean.starts_with(&cursor_norm) {
            return true;
        }
        if prefix_matches(&cursor_norm, &cand_clean) {
            return true;
        }
    }
    false
}

fn build_pre_rewind_backup_ckpt(
    session: &SessionRecord,
    target_cp: &CheckpointView,
    outcome: &RestoredGitOutcome,
    pre_backup: Option<&CapturedGitTree>,
) -> (String, SessionCheckpoint) {
    let b_id = id::new_id("CK");
    let label = match target_cp.turn_index {
        Some(n) => format!("⏮ 回溯到第 #{n} 轮前自动备份"),
        None => format!(
            "⏮ 回溯前自动备份 ({})",
            util::sanitize_line(&target_cp.prompt_preview, 40)
        ),
    };
    let b_ckpt = SessionCheckpoint {
        id: b_id.clone(),
        session_id: session.session_id.clone(),
        created_ms: id::now_ms(),
        prompt_preview: label,
        prompt_text: None,
        turn_hint: None,
        git_root: Some(
            pre_backup
                .map(|b| b.repo_root.clone())
                .unwrap_or_else(|| outcome.repo_root.clone()),
        ),
        tree_sha: Some(
            pre_backup
                .map(|b| b.tree_sha.clone())
                .unwrap_or_else(|| outcome.backup_tree_sha.clone()),
        ),
        head_sha: pre_backup
            .and_then(|b| b.head_sha.clone())
            .or_else(|| outcome.backup_head_sha.clone()),
        kind: Some("pre_rewind".to_string()),
    };
    (b_id, b_ckpt)
}

fn prune_session_checkpoints_at_or_after(
    st: &mut State,
    sid: &SessionId,
    target_cp: &CheckpointView,
) {
    let cut_turn = target_cp.turn_index.unwrap_or(usize::MAX);
    let cut_ts = target_cp.created_ms.unwrap_or(u64::MAX);
    if let Some(ckpts) = st.session_checkpoints.get_mut(sid) {
        ckpts.retain(|c| {
            if c.kind.as_deref() == Some("pre_rewind") {
                return true;
            }
            if c.id == target_cp.id {
                return false;
            }
            if let Some(h) = c.turn_hint {
                if cut_turn != usize::MAX {
                    return h < cut_turn;
                }
            }
            c.created_ms < cut_ts
        });
    }
}

impl Core {
    /// Capture a lightweight pre-turn Git snapshot (best-effort) right before dispatching an interactive prompt.
    pub(crate) async fn capture_pre_prompt_checkpoint(&self, sid: &SessionId, prompt_text: &str) {
        let trimmed = prompt_text.trim();
        if trimmed.is_empty() || trimmed.starts_with('/') {
            return;
        }
        let preview = util::sanitize_line(trimmed, 120);
        if preview.is_empty() || is_synthetic_internal_user_msg(&preview) {
            return;
        }

        let session = {
            let st = lock(&self.inner.state);
            let Some(s) = st.sessions.get(sid) else {
                return;
            };
            if s.is_subagent || s.agent.is_shell() || s.state == SessionState::Ended {
                return;
            }
            let now_ms = id::now_ms();
            if let Some(last) = st.session_checkpoints.get(sid).and_then(|v| v.last()) {
                if last.kind.as_deref().unwrap_or("turn") == "turn"
                    && now_ms.saturating_sub(last.created_ms) <= 2_500
                    && last.prompt_preview == preview
                {
                    return;
                }
            }
            s.clone()
        };

        let is_local = session.is_local_host();
        let has_remote_git = session
            .git_root
            .as_deref()
            .map(str::trim)
            .is_some_and(|s| !s.is_empty());

        // Local capture runs synchronously (<15ms, 0 SSH).
        // Remote capture NEVER adds an RTT during `dispatch`: if `git_root` is known we record
        // the metadata checkpoint now and fill `tree_sha` asynchronously on `ConduitLane::Background`.
        let ckpt_id = id::new_id("CK");
        let captured = if is_local {
            match capture_session_git_tree(self, &session).await {
                Ok(c) => c,
                Err(e) => {
                    log::warn!("checkpoint capture failed for {sid}: {e}");
                    None
                }
            }
        } else {
            None
        };

        {
            let mut st = lock(&self.inner.state);
            if !st.sessions.contains_key(sid) {
                return;
            }
            let turn_hint = st
                .session_checkpoints
                .get(sid)
                .map(|v| {
                    v.iter()
                        .filter(|c| c.kind.as_deref().unwrap_or("turn") == "turn")
                        .count()
                        + 1
                })
                .or(Some(1));
            st.push_session_checkpoint(SessionCheckpoint {
                id: ckpt_id.clone(),
                session_id: sid.clone(),
                created_ms: id::now_ms(),
                prompt_preview: preview,
                prompt_text: Some(truncate_utf8_bytes(trimmed, MAX_STORED_PROMPT_BYTES)),
                turn_hint,
                git_root: captured.as_ref().map(|c| c.repo_root.clone()),
                tree_sha: captured.as_ref().map(|c| c.tree_sha.clone()),
                head_sha: captured.and_then(|c| c.head_sha),
                kind: Some("turn".to_string()),
            });
        }
        self.mark_dirty();

        if !is_local && has_remote_git {
            let core_bg = self.clone();
            let sid_bg = sid.clone();
            let sess_bg = session;
            tokio::spawn(async move {
                if let Ok(Some(c)) = capture_session_git_tree(&core_bg, &sess_bg).await {
                    let updated = {
                        let mut st = lock(&core_bg.inner.state);
                        if let Some(list) = st.session_checkpoints.get_mut(&sid_bg) {
                            if let Some(item) = list.iter_mut().find(|x| x.id == ckpt_id) {
                                item.git_root = Some(c.repo_root);
                                item.tree_sha = Some(c.tree_sha);
                                item.head_sha = c.head_sha;
                                true
                            } else {
                                false
                            }
                        } else {
                            false
                        }
                    };
                    if updated {
                        core_bg.mark_dirty();
                    }
                }
            });
        }
    }

    /// Return merged user-turn timeline + code snapshot diff previews for `GET /api/sessions/{id}/checkpoints`.
    pub async fn session_checkpoints(
        &self,
        sid: &SessionId,
    ) -> Result<SessionCheckpointsResponse, ApiError> {
        self.load_session_checkpoints_view(sid, true).await
    }

    async fn load_session_checkpoints_view(
        &self,
        sid: &SessionId,
        compute_diffs: bool,
    ) -> Result<SessionCheckpointsResponse, ApiError> {
        let (session, persisted) = {
            let st = lock(&self.inner.state);
            let s = st
                .sessions
                .get(sid)
                .cloned()
                .ok_or_else(|| ApiError::not_found(format!("session {sid} not found")))?;
            let ckpts = st.session_checkpoints.get(sid).cloned().unwrap_or_default();
            (s, ckpts)
        };

        let tr = self
            .session_transcript(
                sid,
                TranscriptQuery {
                    limit: 1000,
                    before: None,
                    all: true,
                },
            )
            .await
            .unwrap_or_else(|_| super::transcript::TranscriptResponse::none(None));

        let turns = extract_transcript_user_turns(&tr.messages);
        let pre_rewind_ckpts: Vec<&SessionCheckpoint> = persisted
            .iter()
            .filter(|c| c.kind.as_deref() == Some("pre_rewind"))
            .collect();
        let persisted_turns: Vec<&SessionCheckpoint> = persisted
            .iter()
            .filter(|c| c.kind.as_deref().unwrap_or("turn") != "pre_rewind")
            .collect();

        let (matched, unmatched) = match_persisted_to_turns(&turns, &persisted_turns);
        let last_turn_ts = turns.iter().filter_map(|t| t.ts_ms).max().unwrap_or(0);

        let (is_git_repo, repo_root, diff_map) = if compute_diffs {
            let mut tree_shas: Vec<String> = persisted
                .iter()
                .filter_map(|c| c.tree_sha.clone())
                .collect();
            tree_shas.sort();
            tree_shas.dedup();
            fetch_diff_stats_for_trees(self, &session, &tree_shas).await
        } else {
            (false, None, HashMap::new())
        };

        let mut items: Vec<CheckpointView> = Vec::new();
        for ck in pre_rewind_ckpts {
            let diff = ck
                .tree_sha
                .as_ref()
                .and_then(|sha| diff_map.get(sha))
                .cloned();
            let snap_valid = diff.as_ref().is_some_and(|d| d.valid);
            items.push(CheckpointView {
                id: ck.id.clone(),
                kind: "pre_rewind".to_string(),
                turn_index: None,
                created_ms: Some(ck.created_ms),
                prompt_preview: ck.prompt_preview.clone(),
                prompt_text: ck.prompt_text.clone(),
                has_code_snapshot: ck.tree_sha.is_some(),
                snapshot_valid: snap_valid,
                tree_sha: ck.tree_sha.clone(),
                head_sha: ck.head_sha.clone(),
                diff_from_current: diff,
            });
        }

        for (i, turn) in turns.iter().enumerate() {
            let ck_opt = matched.get(i).copied().flatten();
            let tree_sha = ck_opt.and_then(|c| c.tree_sha.clone());
            let head_sha = ck_opt.and_then(|c| c.head_sha.clone());
            let diff = tree_sha.as_ref().and_then(|sha| diff_map.get(sha)).cloned();
            let snap_valid = diff.as_ref().is_some_and(|d| d.valid);
            items.push(CheckpointView {
                id: ck_opt
                    .map(|c| c.id.clone())
                    .unwrap_or_else(|| format!("turn:{}", turn.turn_index)),
                kind: "turn".to_string(),
                turn_index: Some(turn.turn_index),
                created_ms: turn.ts_ms.or_else(|| ck_opt.map(|c| c.created_ms)),
                prompt_preview: turn.preview.clone(),
                prompt_text: Some(turn.text.clone()),
                has_code_snapshot: tree_sha.is_some(),
                snapshot_valid: snap_valid,
                tree_sha,
                head_sha,
                diff_from_current: diff,
            });
        }

        let mut next_turn = turns.len() + 1;
        for ck in unmatched {
            // Surface checkpoints created after transcript flush (or when transcript is empty).
            if turns.is_empty() || ck.created_ms >= last_turn_ts.saturating_sub(5_000) {
                let diff = ck
                    .tree_sha
                    .as_ref()
                    .and_then(|sha| diff_map.get(sha))
                    .cloned();
                let snap_valid = diff.as_ref().is_some_and(|d| d.valid);
                items.push(CheckpointView {
                    id: ck.id.clone(),
                    kind: "turn".to_string(),
                    turn_index: Some(next_turn),
                    created_ms: Some(ck.created_ms),
                    prompt_preview: ck.prompt_preview.clone(),
                    prompt_text: ck.prompt_text.clone(),
                    has_code_snapshot: ck.tree_sha.is_some(),
                    snapshot_valid: snap_valid,
                    tree_sha: ck.tree_sha.clone(),
                    head_sha: ck.head_sha.clone(),
                    diff_from_current: diff,
                });
                next_turn += 1;
            }
        }

        // Order newest first for instant visibility in `/rewind` timeline, keeping `pre_rewind` backups at top.
        items.sort_by(|a, b| {
            let rank = |v: &CheckpointView| match v.kind.as_str() {
                "pre_rewind" => 0u8,
                _ => 1u8,
            };
            rank(a).cmp(&rank(b)).then_with(|| {
                b.created_ms
                    .unwrap_or(0)
                    .cmp(&a.created_ms.unwrap_or(0))
                    .then_with(|| b.turn_index.unwrap_or(0).cmp(&a.turn_index.unwrap_or(0)))
            })
        });

        let supports_native_tui = matches!(session.agent, AgentKind::Agy | AgentKind::Claude);
        let inplace_strategy = match session.agent {
            AgentKind::Agy | AgentKind::Claude => Some("native_tui".to_string()),
            AgentKind::Codex => Some("codex_revert".to_string()),
            _ => None,
        };
        Ok(SessionCheckpointsResponse {
            session_id: sid.as_str().to_string(),
            host_id: session.effective_host_id().to_string(),
            agent: session.agent.as_str().to_string(),
            is_git_repo,
            repo_root,
            supports_native_tui,
            supports_inplace_rewind: inplace_strategy.is_some(),
            inplace_strategy,
            checkpoints: items,
        })
    }

    async fn codex_list_turns_for_host(
        &self,
        host_id: &str,
        thread_id: &str,
    ) -> Result<Vec<CodexTurnSummary>, ApiError> {
        if !Core::is_valid_codex_archive_id(thread_id) {
            return Err(ApiError::bad_request("invalid codex thread_id"));
        }
        if host_id == LOCAL_HOST_ID {
            let bin = self.inner.cfg.agent_bin(AgentKind::Codex);
            run_codex_local_app_server_op(
                &bin,
                CodexLocalRpcOp::ListTurns {
                    thread_id: thread_id.trim().to_string(),
                },
            )
            .await
        } else {
            let provider = self
                .inner
                .remote_nodes
                .get(&HostId::new(host_id))
                .cloned()
                .ok_or_else(|| ApiError::not_found(format!("unknown remote host {host_id}")))?;
            provider.codex_list_turns(thread_id).await
        }
    }

    async fn codex_revert_thread_for_host(
        &self,
        host_id: &str,
        thread_id: &str,
        before_turn_id: &str,
    ) -> Result<(), ApiError> {
        if !Core::is_valid_codex_archive_id(thread_id)
            || !Core::is_valid_codex_archive_id(before_turn_id)
        {
            return Err(ApiError::bad_request(
                "invalid codex thread_id or before_turn_id",
            ));
        }
        if host_id == LOCAL_HOST_ID {
            let bin = self.inner.cfg.agent_bin(AgentKind::Codex);
            run_codex_local_app_server_op(
                &bin,
                CodexLocalRpcOp::Revert {
                    thread_id: thread_id.trim().to_string(),
                    before_turn_id: before_turn_id.trim().to_string(),
                },
            )
            .await?;
            Ok(())
        } else {
            let provider = self
                .inner
                .remote_nodes
                .get(&HostId::new(host_id))
                .cloned()
                .ok_or_else(|| ApiError::not_found(format!("unknown remote host {host_id}")))?;
            provider
                .codex_revert_thread(thread_id, before_turn_id)
                .await
        }
    }

    async fn restore_git_checkpoint_with_backup(
        &self,
        session: &SessionRecord,
        target_cp: &CheckpointView,
    ) -> Result<(String, SessionCheckpoint, usize, usize), ApiError> {
        let tree_sha = target_cp.tree_sha.as_deref().ok_or_else(|| {
            err_conflict("该检查点未包含 Git 代码快照，仅支持回退对话或手动检查工作区")
        })?;
        let outcome = restore_session_git_tree(self, session, tree_sha).await?;
        let (b_id, b_ckpt) = build_pre_rewind_backup_ckpt(session, target_cp, &outcome, None);
        Ok((b_id, b_ckpt, outcome.restored_files, outcome.removed_files))
    }

    fn invalidate_session_transcript_caches(&self, session: &SessionRecord) {
        if let Some(tr_path) = session.transcript_path.as_deref() {
            let host_id = session.effective_host_id();
            if host_id != LOCAL_HOST_ID {
                let mirror = RemoteTranscriptMirror::new(self.inner.state_dir.clone())
                    .local_mirror_path(host_id, session.agent, tr_path);
                let _ = std::fs::remove_file(&mirror);
                self.inner.transcript_index.invalidate_path(&mirror);
            }
            self.inner
                .transcript_index
                .invalidate_path(Path::new(tr_path));
        }
        lock(&self.inner.discovery_cache).evict_session_output_cache(&session.session_id);
    }

    /// Rewind workspace code, in-place conversation (`inplace` / `native_tui`), or clean continuation branch (`handoff`).
    pub async fn rewind_session(
        &self,
        sid: &SessionId,
        req: RewindSessionRequest,
    ) -> Result<RewindSessionResponse, ApiError> {
        let session = {
            let st = lock(&self.inner.state);
            st.sessions
                .get(sid)
                .cloned()
                .ok_or_else(|| ApiError::not_found(format!("session {sid} not found")))?
        };
        if session.is_subagent || session.agent.is_shell() {
            return Err(ApiError::bad_request(
                "rewind is supported only on root interactive agent sessions",
            ));
        }

        let raw_strategy = req
            .strategy
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("handoff");
        if !matches!(raw_strategy, "inplace" | "native_tui" | "handoff") {
            return Err(ApiError::bad_request(format!(
                "unknown rewind strategy {raw_strategy:?}"
            )));
        }

        let raw_mode = req.mode.trim().to_ascii_lowercase();
        let mode = if raw_mode.is_empty() {
            if matches!(raw_strategy, "native_tui" | "inplace") {
                "conversation".to_string()
            } else {
                "both".to_string()
            }
        } else {
            raw_mode
        };
        if !matches!(mode.as_str(), "code" | "conversation" | "both") {
            return Err(ApiError::bad_request(format!(
                "invalid rewind mode {mode:?}; expected code | conversation | both"
            )));
        }

        if raw_strategy == "native_tui"
            && req
                .checkpoint_id
                .as_deref()
                .map(str::trim)
                .unwrap_or("")
                .is_empty()
            && req.turn_index.is_none()
            && mode == "both"
        {
            return Err(ApiError::bad_request(
                "checkpoint_id or turn_index is required when mode is both",
            ));
        }

        // Unified `inplace` path (also handles legacy `strategy == "native_tui"`).
        if matches!(raw_strategy, "inplace" | "native_tui") && mode != "code" {
            if session.state == SessionState::Ended {
                return Err(err_conflict(
                    "会话已结束，无法原地回溯，请改用「新建延续分支」",
                ));
            }
            if session.state == SessionState::Working {
                return Err(err_conflict(
                    "会话当前正在生成中，请先中断等待停止后再执行原地回溯",
                ));
            }
            let strategy_out = "inplace".to_string();

            if matches!(session.agent, AgentKind::Agy | AgentKind::Claude) {
                let Some(pane) = session.pane.clone() else {
                    return Err(err_conflict(
                        "会话未处于唤醒终端态，请先唤醒后再执行原地 /rewind，或改用「新建延续分支」",
                    ));
                };
                if session.state == SessionState::Suspended {
                    return Err(err_conflict(
                        "会话未处于唤醒终端态，请先唤醒后再执行原地 /rewind，或改用「新建延续分支」",
                    ));
                }
                let has_target_ref = req
                    .checkpoint_id
                    .as_deref()
                    .map(str::trim)
                    .is_some_and(|s| !s.is_empty())
                    || req.turn_index.is_some();
                let (list_opt, target_cp_opt) = if mode == "both" || has_target_ref {
                    let list = self.load_session_checkpoints_view(sid, false).await?;
                    let cp = resolve_target_checkpoint(&list.checkpoints, &req)?;
                    if cp.kind == "pre_rewind" {
                        return Err(ApiError::bad_request(
                            "回溯前自动备份仅包含代码快照，请选择「仅回滚代码」",
                        ));
                    }
                    if mode == "both" && cp.tree_sha.is_none() {
                        return Err(err_conflict(
                            "该检查点未包含 Git 代码快照，仅支持原地回退对话或改用「回退对话」",
                        ));
                    }
                    (Some(list), Some(cp))
                } else {
                    (None, None)
                };

                let target = DispatchTarget::Session { id: sid.clone() };

                let Some(target_cp) = target_cp_opt else {
                    let rep = self
                        .dispatch(target, "/rewind".to_string(), Vec::new(), Vec::new(), true)
                        .await?;
                    if rep.status != DeliveryStatus::Delivered {
                        return Err(err_conflict(
                            "无法在终端唤起 /rewind（终端输入框可能存在未清空草稿或会话非空闲），请先清空终端输入后重试",
                        ));
                    }
                    lock(&self.inner.discovery_cache).invalidate_tail_cache(&pane);
                    self.invalidate_pane_capture(&pane);
                    return Ok(RewindSessionResponse {
                        ok: true,
                        session_id: sid.as_str().to_string(),
                        mode,
                        strategy: strategy_out,
                        backup_checkpoint_id: None,
                        restored_files: 0,
                        removed_files: 0,
                        new_session_id: None,
                        new_pane_id: None,
                        draft_prompt: None,
                        switch_to_raw: true,
                        navigated_to_turn: false,
                        suspended_old_session: false,
                        context_handoff_pending: false,
                    });
                };

                let pre_file_len = if session.is_local_host() {
                    let home_dir = self.effective_home_dir();
                    resolve_transcript_path_with_home(home_dir.as_deref(), &session)
                        .and_then(|p| std::fs::metadata(&p).ok().map(|m| m.len()))
                        .unwrap_or(0)
                } else {
                    0
                };
                let pre_total_msgs = self
                    .session_transcript(
                        sid,
                        TranscriptQuery {
                            limit: 1,
                            before: None,
                            all: false,
                        },
                    )
                    .await
                    .map(|r| r.total_messages)
                    .unwrap_or(0);

                let pre_backup = if mode == "both" {
                    capture_session_git_tree(self, &session).await?
                } else {
                    None
                };

                let mut menu_screen: Option<String> = None;
                let pre_screen = self
                    .preview_pane(&pane, 35)
                    .await
                    .ok()
                    .map(|p| p.text)
                    .unwrap_or_default();
                if session.agent == AgentKind::Agy
                    && !is_tui_input_box_non_empty(AgentKind::Agy, &pre_screen)
                {
                    let esc_pair = vec!["Escape".to_string(), "Escape".to_string()];
                    if self
                        .send_session_keys(sid, &esc_pair, None, false)
                        .await
                        .is_ok()
                    {
                        for _ in 0..3 {
                            tokio::time::sleep(Duration::from_millis(220)).await;
                            if let Ok(pv) = self.preview_pane(&pane, 45).await {
                                if is_rewind_tui_menu_open(&pv.text) {
                                    menu_screen = Some(pv.text);
                                    break;
                                }
                                if is_agy_transcript_mode_open(&pv.text) {
                                    let _ = self
                                        .send_session_keys(
                                            sid,
                                            &["Escape".to_string()],
                                            None,
                                            false,
                                        )
                                        .await;
                                    tokio::time::sleep(Duration::from_millis(220)).await;
                                    break;
                                }
                            }
                        }
                    }
                }

                if menu_screen.is_none() {
                    let rep = self
                        .dispatch(target, "/rewind".to_string(), Vec::new(), Vec::new(), true)
                        .await?;
                    if rep.status != DeliveryStatus::Delivered {
                        return Err(err_conflict(
                            "无法在终端唤起 /rewind（终端输入框可能存在未清空草稿或会话非空闲），请先清空终端输入后重试",
                        ));
                    }
                    for attempt in 0..8 {
                        tokio::time::sleep(Duration::from_millis(if attempt == 0 {
                            320
                        } else {
                            250
                        }))
                        .await;
                        if let Ok(pv) = self.preview_pane(&pane, 45).await {
                            if is_rewind_tui_menu_open(&pv.text) {
                                menu_screen = Some(pv.text);
                                break;
                            }
                        }
                    }
                }

                let skip_dups = list_opt
                    .as_ref()
                    .map(|l| count_later_matching_turns(&l.checkpoints, &target_cp))
                    .unwrap_or(0);
                let mut navigated_to_turn = false;
                if let Some(mut screen) = menu_screen {
                    let up_key = vec!["Up".to_string()];
                    let mut same_screen_streak = 0u8;
                    let mut matched_seen = 0usize;
                    let mut last_matched_screen = String::new();
                    for _step in 0..40 {
                        if let Some((cursor_text, is_current)) = extract_tui_rewind_cursor(&screen)
                        {
                            if !is_current && tui_cursor_matches_target(&cursor_text, &target_cp) {
                                if screen != last_matched_screen {
                                    if matched_seen >= skip_dups {
                                        navigated_to_turn = true;
                                        break;
                                    }
                                    matched_seen += 1;
                                    last_matched_screen = screen.clone();
                                }
                            } else if !last_matched_screen.is_empty() {
                                last_matched_screen.clear();
                            }
                        }
                        if self
                            .send_session_keys(sid, &up_key, None, false)
                            .await
                            .is_err()
                        {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(180)).await;
                        let Ok(next_pv) = self.preview_pane(&pane, 45).await else {
                            break;
                        };
                        if !is_rewind_tui_menu_open(&next_pv.text) {
                            break;
                        }
                        if next_pv.text == screen {
                            same_screen_streak += 1;
                            if same_screen_streak >= 2 {
                                break;
                            }
                        } else {
                            same_screen_streak = 0;
                        }
                        screen = next_pv.text;
                    }
                }

                let mut confirmed = false;
                if navigated_to_turn
                    && self
                        .send_session_keys(sid, &["Enter".to_string()], None, false)
                        .await
                        .is_ok()
                {
                    for _ in 0..10 {
                        tokio::time::sleep(Duration::from_millis(220)).await;
                        let Ok(pv) = self.preview_pane(&pane, 45).await else {
                            break;
                        };
                        if session.agent == AgentKind::Claude
                            && is_claude_rewind_action_menu(&pv.text)
                        {
                            let mut sub_screen = pv.text;
                            let down_key = vec!["Down".to_string()];
                            for _sub_step in 0..6 {
                                if extract_tui_menu_cursor_line(&sub_screen)
                                    .is_some_and(|line| is_claude_conversation_only_option(&line))
                                {
                                    if self
                                        .send_session_keys(sid, &["Enter".to_string()], None, false)
                                        .await
                                        .is_ok()
                                    {
                                        for _w in 0..10 {
                                            tokio::time::sleep(Duration::from_millis(220)).await;
                                            if let Ok(after_pv) = self.preview_pane(&pane, 45).await
                                            {
                                                if !is_rewind_tui_menu_open(&after_pv.text)
                                                    && !is_claude_rewind_action_menu(&after_pv.text)
                                                {
                                                    confirmed = true;
                                                    break;
                                                }
                                            }
                                        }
                                    }
                                    break;
                                }
                                if self
                                    .send_session_keys(sid, &down_key, None, false)
                                    .await
                                    .is_err()
                                {
                                    break;
                                }
                                tokio::time::sleep(Duration::from_millis(160)).await;
                                let Ok(next_sub) = self.preview_pane(&pane, 45).await else {
                                    break;
                                };
                                if !is_claude_rewind_action_menu(&next_sub.text) {
                                    break;
                                }
                                sub_screen = next_sub.text;
                            }
                            break;
                        }
                        if !is_rewind_tui_menu_open(&pv.text)
                            && !is_claude_rewind_action_menu(&pv.text)
                        {
                            confirmed = true;
                            break;
                        }
                    }
                }

                if confirmed {
                    tokio::time::sleep(Duration::from_millis(250)).await;
                    let esc_pair = vec!["Escape".to_string(), "Escape".to_string()];
                    let esc_once = vec!["Escape".to_string()];
                    let mut waited_for_repaint = false;
                    for _attempt in 0..3 {
                        let Ok(pv) = self.preview_pane(&pane, 45).await else {
                            break;
                        };
                        if !is_tui_input_box_non_empty(session.agent, &pv.text) {
                            if !waited_for_repaint {
                                waited_for_repaint = true;
                                tokio::time::sleep(Duration::from_millis(250)).await;
                                continue;
                            }
                            break;
                        }
                        if self
                            .send_session_keys(sid, &esc_pair, None, false)
                            .await
                            .is_err()
                        {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(350)).await;
                        if let Ok(pv2) = self.preview_pane(&pane, 45).await {
                            if is_rewind_tui_menu_open(&pv2.text)
                                || is_agy_transcript_mode_open(&pv2.text)
                            {
                                let _ = self.send_session_keys(sid, &esc_once, None, false).await;
                                tokio::time::sleep(Duration::from_millis(200)).await;
                                break;
                            }
                            if !is_tui_input_box_non_empty(session.agent, &pv2.text) {
                                break;
                            }
                        }
                    }

                    let mut backup_checkpoint_id: Option<String> = None;
                    let mut backup_ckpt_obj: Option<SessionCheckpoint> = None;
                    let mut restored_files = 0usize;
                    let mut removed_files = 0usize;
                    if mode == "both" {
                        let tree_sha = target_cp.tree_sha.as_deref().ok_or_else(|| {
                            err_conflict("该检查点未包含 Git 代码快照，仅支持原地回退对话")
                        })?;
                        let outcome = restore_session_git_tree(self, &session, tree_sha).await?;
                        restored_files = outcome.restored_files;
                        removed_files = outcome.removed_files;
                        let (b_id, b_ckpt) = build_pre_rewind_backup_ckpt(
                            &session,
                            &target_cp,
                            &outcome,
                            pre_backup.as_ref(),
                        );
                        backup_checkpoint_id = Some(b_id);
                        backup_ckpt_obj = Some(b_ckpt);
                    }

                    {
                        let mut st = lock(&self.inner.state);
                        prune_session_checkpoints_at_or_after(&mut st, sid, &target_cp);
                        if let Some(b_ckpt) = backup_ckpt_obj {
                            st.push_session_checkpoint(b_ckpt);
                        }
                        if let Some(cut_turn) = target_cp.turn_index {
                            st.pending_rewind_cuts.insert(
                                sid.clone(),
                                PendingRewindCut {
                                    cut_before_user_turn: cut_turn,
                                    total_messages_at_rewind: pre_total_msgs,
                                    transcript_file_len: pre_file_len,
                                    cut_ms: id::now_ms(),
                                },
                            );
                        }
                    }
                    self.invalidate_session_transcript_caches(&session);
                    lock(&self.inner.discovery_cache).invalidate_tail_cache(&pane);
                    self.invalidate_pane_capture(&pane);
                    self.mark_dirty();

                    let target_prompt = target_cp.prompt_text.or(Some(target_cp.prompt_preview));
                    return Ok(RewindSessionResponse {
                        ok: true,
                        session_id: sid.as_str().to_string(),
                        mode,
                        strategy: strategy_out,
                        backup_checkpoint_id,
                        restored_files,
                        removed_files,
                        new_session_id: None,
                        new_pane_id: None,
                        draft_prompt: target_prompt,
                        switch_to_raw: false,
                        navigated_to_turn: true,
                        suspended_old_session: false,
                        context_handoff_pending: false,
                    });
                }

                lock(&self.inner.discovery_cache).invalidate_tail_cache(&pane);
                self.invalidate_pane_capture(&pane);
                return Ok(RewindSessionResponse {
                    ok: true,
                    session_id: sid.as_str().to_string(),
                    mode,
                    strategy: strategy_out,
                    backup_checkpoint_id: None,
                    restored_files: 0,
                    removed_files: 0,
                    new_session_id: None,
                    new_pane_id: None,
                    draft_prompt: None,
                    switch_to_raw: true,
                    navigated_to_turn,
                    suspended_old_session: false,
                    context_handoff_pending: false,
                });
            }

            if session.agent == AgentKind::Codex {
                if session.pane.is_none() {
                    return Err(err_conflict(
                        "当前 Codex 会话缺少终端窗格，无法在原窗格恢复，请改用「新建延续分支」",
                    ));
                }
                let thread_id = self.resolve_session_resume_id(&session).ok_or_else(|| {
                    ApiError::bad_request("未找到该 Codex 会话的 thread_id，请改用「新建延续分支」")
                })?;
                let list = self.load_session_checkpoints_view(sid, false).await?;
                let target_cp = resolve_target_checkpoint(&list.checkpoints, &req)?;
                if target_cp.kind == "pre_rewind" {
                    return Err(ApiError::bad_request(
                        "回溯前自动备份仅包含代码快照，请选择「仅回滚代码」",
                    ));
                }
                if mode == "both" && target_cp.tree_sha.is_none() {
                    return Err(err_conflict(
                        "该检查点未包含 Git 代码快照，仅支持原地回退对话或改用「回退对话」",
                    ));
                }

                let turns = self
                    .codex_list_turns_for_host(session.effective_host_id(), &thread_id)
                    .await?;
                let before_turn_id = match_codex_before_turn_id(&turns, &target_cp).ok_or_else(
                    || {
                        ApiError::bad_request(
                            "未能在 Codex 线程历史中定位到目标轮次，请刷新时间线后重试或改用「新建延续分支」",
                        )
                    },
                )?;

                let suspended_by_us = if session.state != SessionState::Suspended {
                    self.suspend_session(sid, false).await?;
                    true
                } else {
                    false
                };

                let revert_res: Result<
                    (Option<String>, Option<SessionCheckpoint>, usize, usize),
                    ApiError,
                > = async {
                    self.codex_revert_thread_for_host(
                        session.effective_host_id(),
                        &thread_id,
                        &before_turn_id,
                    )
                    .await?;
                    if mode == "both" {
                        let (b_id, b_ckpt, rf, rmf) = self
                            .restore_git_checkpoint_with_backup(&session, &target_cp)
                            .await?;
                        Ok((Some(b_id), Some(b_ckpt), rf, rmf))
                    } else {
                        Ok((None, None, 0, 0))
                    }
                }
                .await;

                let (backup_checkpoint_id, backup_ckpt_obj, restored_files, removed_files) =
                    match revert_res {
                        Ok(ok) => ok,
                        Err(err) => {
                            if suspended_by_us {
                                if let Err(re) = self.resume_session(sid).await {
                                    log::warn!("failed best-effort codex resume for {sid} after revert error: {re}");
                                }
                            }
                            return Err(err);
                        }
                    };

                {
                    let mut st = lock(&self.inner.state);
                    prune_session_checkpoints_at_or_after(&mut st, sid, &target_cp);
                    if let Some(b_ckpt) = backup_ckpt_obj {
                        st.push_session_checkpoint(b_ckpt);
                    }
                }
                self.invalidate_session_transcript_caches(&session);
                self.mark_dirty();

                self.resume_session(sid).await?;

                let target_prompt = target_cp.prompt_text.or(Some(target_cp.prompt_preview));
                return Ok(RewindSessionResponse {
                    ok: true,
                    session_id: sid.as_str().to_string(),
                    mode,
                    strategy: strategy_out,
                    backup_checkpoint_id,
                    restored_files,
                    removed_files,
                    new_session_id: None,
                    new_pane_id: None,
                    draft_prompt: target_prompt,
                    switch_to_raw: false,
                    navigated_to_turn: false,
                    suspended_old_session: false,
                    context_handoff_pending: false,
                });
            }

            return Err(ApiError::bad_request(format!(
                "{} 暂不支持原地对话回溯，请使用「新建延续分支」或「仅回滚代码」",
                session.agent.as_str()
            )));
        }

        if matches!(mode.as_str(), "code" | "both") && session.state == SessionState::Working {
            return Err(err_conflict(
                "会话当前正在生成中，请先按 Esc/中断等待停止后再回滚代码，以免写盘冲突",
            ));
        }

        let list = self.load_session_checkpoints_view(sid, false).await?;
        let target_cp = resolve_target_checkpoint(&list.checkpoints, &req)?;

        let mut backup_checkpoint_id: Option<String> = None;
        let mut restored_files = 0usize;
        let mut removed_files = 0usize;
        let mut backup_ckpt_obj: Option<SessionCheckpoint> = None;

        if matches!(mode.as_str(), "code" | "both") {
            let (b_id, b_ckpt, rf, rmf) = self
                .restore_git_checkpoint_with_backup(&session, &target_cp)
                .await?;
            restored_files = rf;
            removed_files = rmf;
            backup_ckpt_obj = Some(b_ckpt.clone());
            {
                let mut st = lock(&self.inner.state);
                st.push_session_checkpoint(b_ckpt);
            }
            self.mark_dirty();
            backup_checkpoint_id = Some(b_id);
        }

        if mode == "code" {
            let notify_agent = req.notify_agent.unwrap_or(true);
            if notify_agent && session.pane.is_some() && session.state == SessionState::Idle {
                let turn_desc = target_cp
                    .turn_index
                    .map(|n| format!("第 #{n} 轮开始前"))
                    .unwrap_or_else(|| "指定检查点".to_string());
                let note = format!(
                    "[starfane /rewind] 注意：用户已将工作区代码回滚到{turn_desc}的快照（恢复 {restored_files} 个、清理 {removed_files} 个文件），请先重新读取受影响文件后再继续操作。"
                );
                let target = DispatchTarget::Session { id: sid.clone() };
                if let Err(e) = self
                    .dispatch(target, note, Vec::new(), Vec::new(), true)
                    .await
                {
                    log::debug!("optional post-code-rewind agent notice skipped for {sid}: {e}");
                }
            }
            return Ok(RewindSessionResponse {
                ok: true,
                session_id: sid.as_str().to_string(),
                mode,
                strategy: raw_strategy.to_string(),
                backup_checkpoint_id,
                restored_files,
                removed_files,
                new_session_id: None,
                new_pane_id: None,
                draft_prompt: None,
                switch_to_raw: false,
                navigated_to_turn: false,
                suspended_old_session: false,
                context_handoff_pending: false,
            });
        }

        // `handoff` strategy (`mode == "conversation" | "both"`): build clean context strictly before
        // `target_turn`, spawn continuation session, suspend old session if idle, and inject context.
        if target_cp.kind == "pre_rewind" {
            return Err(ApiError::bad_request(
                "回溯前自动备份仅包含代码快照，请选择「仅回滚代码」",
            ));
        }
        let target_turn = target_cp.turn_index.unwrap_or(1);
        let tr = self
            .session_transcript(
                sid,
                TranscriptQuery {
                    limit: 1000,
                    before: None,
                    all: true,
                },
            )
            .await
            .unwrap_or_else(|_| super::transcript::TranscriptResponse::none(None));
        let turns = extract_transcript_user_turns(&tr.messages);
        let cut_msg_idx = turns
            .iter()
            .find(|t| t.turn_index == target_turn)
            .map(|t| t.msg_vec_idx)
            .unwrap_or(tr.messages.len());
        let handoff_ctx = build_rewind_handoff_context(&tr.messages, cut_msg_idx, target_turn);

        let host_id: Option<HostId> = Some(HostId::new(session.effective_host_id()));
        let raw_proj = resolve_session_workdir(&session).map(|(_, p)| p);
        let tmux_sess = session
            .tmux_target
            .as_deref()
            .and_then(|t| t.split(':').next())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let parsed_effort = session.effort.as_deref().and_then(Effort::parse);

        let spawn_res = if let Some(custom_id) = session.custom_agent.as_deref() {
            self.spawn_custom_session_with_create_dir(
                custom_id,
                host_id,
                raw_proj,
                tmux_sess,
                session.model.clone(),
                parsed_effort,
                None,
                None,
                false,
            )
            .await?
        } else {
            self.spawn_direct_session_with_create_dir(
                session.agent,
                host_id,
                raw_proj,
                tmux_sess,
                session.model.clone(),
                parsed_effort,
                None,
                None,
                false,
            )
            .await?
        };

        let new_sid_str = spawn_res
            .get("session_id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ApiError::internal("spawn did not return session_id"))?
            .to_string();
        let new_sid = SessionId::new(&new_sid_str);
        let inject_pane = lock(&self.inner.state)
            .sessions
            .get(&new_sid)
            .and_then(|s| s.pane.clone());
        let new_pane_id = inject_pane.as_ref().map(|p| p.to_string());

        if let Some(mut b_ckpt) = backup_ckpt_obj {
            b_ckpt.session_id = new_sid.clone();
            lock(&self.inner.state).push_session_checkpoint(b_ckpt);
            self.mark_dirty();
        }

        // Preserve old session cleanly by suspending if it is currently idle and resumable.
        let mut suspended_old_session = false;
        let can_suspend_old = {
            let st = lock(&self.inner.state);
            st.sessions.get(sid).is_some_and(|s| {
                s.state == SessionState::Idle
                    && s.pane.is_some()
                    && self.resolve_session_resume_id(s).is_some()
            })
        };
        if can_suspend_old && self.suspend_session(sid, true).await.is_ok() {
            suspended_old_session = true;
        }

        let context_handoff_pending = handoff_ctx.is_some();
        if let Some(ctx_msg) = handoff_ctx {
            let core_bg = self.clone();
            let inject_sid = new_sid.clone();
            let inject_pane_bg = inject_pane.clone();
            tokio::spawn(async move {
                // Track live session by `PaneId` so `tmux-%N -> UUID` migration never aborts injection,
                // and wait until the spawned CLI finishes starting up (`Idle`) before sending context.
                for attempt in 0..42 {
                    tokio::time::sleep(Duration::from_millis(if attempt == 0 {
                        1000
                    } else {
                        650
                    }))
                    .await;
                    let target_info = {
                        let st = lock(&core_bg.inner.state);
                        if let Some(ref pane) = inject_pane_bg {
                            st.sessions
                                .values()
                                .find(|s| {
                                    !s.is_subagent
                                        && s.state != SessionState::Ended
                                        && s.pane.as_ref() == Some(pane)
                                })
                                .map(|s| (s.session_id.clone(), s.state))
                        } else {
                            st.sessions
                                .get(&inject_sid)
                                .filter(|s| s.state != SessionState::Ended && s.pane.is_some())
                                .map(|s| (s.session_id.clone(), s.state))
                        }
                    };
                    let Some((cur_sid, cur_state)) = target_info else {
                        break;
                    };
                    if cur_state == SessionState::Working {
                        break;
                    }
                    let ready = cur_state == SessionState::Idle
                        || (attempt >= 30 && cur_state != SessionState::Starting);
                    if !ready {
                        continue;
                    }
                    let target = DispatchTarget::Session { id: cur_sid };
                    match core_bg
                        .dispatch(target, ctx_msg.clone(), Vec::new(), Vec::new(), true)
                        .await
                    {
                        Ok(rep)
                            if matches!(
                                rep.status,
                                DeliveryStatus::Delivered | DeliveryStatus::Queued
                            ) =>
                        {
                            break;
                        }
                        Ok(_) | Err(_) if attempt < 38 => continue,
                        Err(e) => {
                            log::warn!(
                                "failed to inject rewind handoff context for {inject_sid}: {e}"
                            );
                            break;
                        }
                        Ok(_) => break,
                    }
                }
            });
        }

        Ok(RewindSessionResponse {
            ok: true,
            session_id: sid.as_str().to_string(),
            mode,
            strategy: "handoff".to_string(),
            backup_checkpoint_id,
            restored_files,
            removed_files,
            new_session_id: Some(new_sid_str),
            new_pane_id,
            draft_prompt: target_cp.prompt_text.or(Some(target_cp.prompt_preview)),
            switch_to_raw: false,
            navigated_to_turn: false,
            suspended_old_session,
            context_handoff_pending,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn mk_local_session(dir: &Path) -> SessionRecord {
        serde_json::from_value(serde_json::json!({
            "session_id": "s-ckpt-test",
            "agent": "codex",
            "pane": "%9",
            "tmux_target": "test:0.0",
            "git_root": dir.to_string_lossy(),
            "cwd": dir.to_string_lossy(),
            "state": "idle",
        }))
        .unwrap()
    }

    #[test]
    fn local_capture_diff_and_restore_preserves_untracked_and_creates_backup() {
        let root = std::env::temp_dir().join(format!("sf-rewind-test-{}", id::new_id("RW")));
        std::fs::create_dir_all(&root).unwrap();
        let run = |args: &[&str]| {
            let st = Command::new("git")
                .arg("-C")
                .arg(&root)
                .args(args)
                .status()
                .unwrap();
            assert!(st.success(), "git {:?} failed", args);
        };
        run(&["init"]);
        run(&["config", "user.name", "Test"]);
        run(&["config", "user.email", "test@example.com"]);
        std::fs::write(root.join("a.txt"), "v1\n").unwrap();
        run(&["add", "a.txt"]);
        run(&["commit", "-m", "init"]);

        let sess = mk_local_session(&root);
        let wd = root.to_string_lossy().into_owned();

        // Turn 1 checkpoint: modified a.txt (unstaged) + untracked b.txt.
        std::fs::write(root.join("a.txt"), "v2\n").unwrap();
        std::fs::write(root.join("b.txt"), "keep me\n").unwrap();
        let repo = local_git_repo_root(&sess, &wd).unwrap().unwrap();
        let ckpt1 = capture_local_git_tree_in_repo(&repo).unwrap();

        // Subsequent edits after Turn 1: overwrite a.txt, delete b.txt, create c.txt.
        std::fs::write(root.join("a.txt"), "v3 bad\n").unwrap();
        std::fs::remove_file(root.join("b.txt")).unwrap();
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("sub/c.txt"), "delete on rewind\n").unwrap();

        let (is_git, _, stats_map) =
            local_diff_stats(&sess, &wd, std::slice::from_ref(&ckpt1.tree_sha)).unwrap();
        assert!(is_git);
        let st = stats_map.get(&ckpt1.tree_sha).unwrap();
        assert!(st.valid);
        assert_eq!(st.files_changed, 3);

        // Restore to ckpt1 -> restores a.txt=v2, restores untracked b.txt, deletes sub/c.txt,
        // and returns valid backup_tree_sha matching v3+c.txt!
        let restored = restore_local_git_tree(&sess, &wd, &ckpt1.tree_sha).unwrap();
        assert_eq!(std::fs::read_to_string(root.join("a.txt")).unwrap(), "v2\n");
        assert_eq!(
            std::fs::read_to_string(root.join("b.txt")).unwrap(),
            "keep me\n"
        );
        assert!(!root.join("sub/c.txt").exists());
        assert!(restored.removed_files >= 1);

        // Verify jumping forward via pre-rewind backup restores v3 + sub/c.txt cleanly!
        restore_local_git_tree(&sess, &wd, &restored.backup_tree_sha).unwrap();
        assert_eq!(
            std::fs::read_to_string(root.join("a.txt")).unwrap(),
            "v3 bad\n"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("sub/c.txt")).unwrap(),
            "delete on rewind\n"
        );
        assert!(!root.join("b.txt").exists());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn unborn_repo_capture_and_restore_works() {
        let root = std::env::temp_dir().join(format!("sf-rewind-unborn-{}", id::new_id("RW")));
        std::fs::create_dir_all(&root).unwrap();
        assert!(Command::new("git")
            .arg("-C")
            .arg(&root)
            .args(["init"])
            .status()
            .unwrap()
            .success());
        std::fs::write(root.join("draft.txt"), "hello\n").unwrap();
        let sess = mk_local_session(&root);
        let wd = root.to_string_lossy().into_owned();
        let repo = local_git_repo_root(&sess, &wd).unwrap().unwrap();
        let ckpt = capture_local_git_tree_in_repo(&repo).unwrap();
        assert!(ckpt.head_sha.is_none());

        std::fs::write(root.join("draft.txt"), "broken\n").unwrap();
        std::fs::write(root.join("extra.txt"), "extra\n").unwrap();
        restore_local_git_tree(&sess, &wd, &ckpt.tree_sha).unwrap();
        assert_eq!(
            std::fs::read_to_string(root.join("draft.txt")).unwrap(),
            "hello\n"
        );
        assert!(!root.join("extra.txt").exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn match_codex_before_turn_id_disambiguates_duplicate_prompts() {
        let turns = vec![
            CodexTurnSummary {
                id: "t1".to_string(),
                root_turn_id: None,
                user_text: "continue".to_string(),
            },
            CodexTurnSummary {
                id: "t2".to_string(),
                root_turn_id: None,
                user_text: "fix bug".to_string(),
            },
            CodexTurnSummary {
                id: "t3".to_string(),
                root_turn_id: None,
                user_text: "continue".to_string(),
            },
        ];
        let cp = CheckpointView {
            id: "turn:3".to_string(),
            kind: "turn".to_string(),
            turn_index: Some(3),
            created_ms: None,
            prompt_preview: "continue".to_string(),
            prompt_text: Some("continue".to_string()),
            has_code_snapshot: false,
            snapshot_valid: false,
            tree_sha: None,
            head_sha: None,
            diff_from_current: None,
        };
        assert_eq!(
            match_codex_before_turn_id(&turns, &cp).as_deref(),
            Some("t3")
        );

        // Non-matching prompt falls back to k-th non-synthetic turn.
        let synth_turns = vec![
            CodexTurnSummary {
                id: "s0".to_string(),
                root_turn_id: None,
                user_text: "[starfane /rewind] context".to_string(),
            },
            CodexTurnSummary {
                id: "u1".to_string(),
                root_turn_id: None,
                user_text: "actual task one".to_string(),
            },
            CodexTurnSummary {
                id: "u2".to_string(),
                root_turn_id: None,
                user_text: "actual task two".to_string(),
            },
        ];
        let cp_fallback = CheckpointView {
            id: "turn:2".to_string(),
            kind: "turn".to_string(),
            turn_index: Some(2),
            created_ms: None,
            prompt_preview: "unrelated edited text".to_string(),
            prompt_text: None,
            has_code_snapshot: false,
            snapshot_valid: false,
            tree_sha: None,
            head_sha: None,
            diff_from_current: None,
        };
        assert_eq!(
            match_codex_before_turn_id(&synth_turns, &cp_fallback).as_deref(),
            Some("u2")
        );
    }

    #[tokio::test]
    async fn local_codex_app_server_rpc_paginates_and_requires_resume_before_revert() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("sf-codex-rpc-{}", id::new_id("CR")));
        std::fs::create_dir_all(&dir).unwrap();
        let fake_codex = dir.join("codex");
        let log_file = dir.join("rpc_log.txt");
        let py_script = format!(
            r#"#!/usr/bin/env python3
import json, sys
if sys.argv[1:] != ['app-server', '--stdio']:
    sys.exit(2)
resumed = set()
log_path = {log_path}
for raw in sys.stdin:
    line = raw.strip()
    if not line:
        continue
    req = json.loads(line)
    rid = req.get('id')
    method = req.get('method')
    params = req.get('params') or {{}}
    with open(log_path, 'a') as f:
        f.write(method + '\n')
    if method == 'initialize':
        print(json.dumps({{'jsonrpc': '2.0', 'id': rid, 'result': {{}}}}), flush=True)
    elif method == 'thread/turns/list':
        cur = params.get('cursor')
        if cur is None:
            res = {{
                'data': [{{
                    'id': 'turn-1',
                    'rootTurnId': None,
                    'items': [{{'type': 'userMessage', 'content': [{{'type': 'text', 'text': 'hello first'}}]}}]
                }}],
                'nextCursor': 'page-2',
            }}
        else:
            res = {{
                'data': [{{
                    'id': 'turn-2',
                    'rootTurnId': 'turn-1',
                    'items': [{{'type': 'userMessage', 'content': [{{'type': 'text', 'text': 'second step'}}]}}]
                }}],
                'nextCursor': None,
            }}
        print(json.dumps({{'jsonrpc': '2.0', 'id': rid, 'result': res}}), flush=True)
    elif method == 'thread/resume':
        resumed.add(params.get('threadId'))
        print(json.dumps({{'jsonrpc': '2.0', 'id': rid, 'result': {{'thread': {{'id': params.get('threadId')}}}}}}), flush=True)
    elif method == 'thread/revert':
        tid = params.get('threadId')
        if tid not in resumed:
            print(json.dumps({{'jsonrpc': '2.0', 'id': rid, 'error': {{'code': -32600, 'message': 'thread not found'}}}}), flush=True)
        else:
            print(json.dumps({{'jsonrpc': '2.0', 'id': rid, 'result': {{'thread': {{'id': tid}}}}}}), flush=True)
"#,
            log_path = serde_json::to_string(&log_file.to_string_lossy().as_ref()).unwrap()
        );
        std::fs::write(&fake_codex, py_script).unwrap();
        let mut perms = std::fs::metadata(&fake_codex).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&fake_codex, perms).unwrap();

        let bin = fake_codex.to_string_lossy().to_string();
        let turns = run_codex_local_app_server_op(
            &bin,
            CodexLocalRpcOp::ListTurns {
                thread_id: "019d0000-0000-7000-8000-000000000001".to_string(),
            },
        )
        .await
        .expect("list turns");
        assert_eq!(turns.len(), 2);
        assert_eq!(turns[0].id, "turn-1");
        assert_eq!(turns[0].user_text, "hello first");
        assert_eq!(turns[1].id, "turn-2");
        assert_eq!(turns[1].user_text, "second step");

        run_codex_local_app_server_op(
            &bin,
            CodexLocalRpcOp::Revert {
                thread_id: "019d0000-0000-7000-8000-000000000001".to_string(),
                before_turn_id: "turn-2".to_string(),
            },
        )
        .await
        .expect("revert after resume");

        let logged = std::fs::read_to_string(&log_file).unwrap();
        assert!(logged.contains("thread/resume\nthread/revert\n"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tui_rewind_cursor_parser_matches_agy_screen_and_target() {
        let screen_current = "\
Rewind Conversation\n\
\n\
  请你帮忙解锁一下手机屏幕 (确认相机 Z 5 有电/蓝牙待机即可...\n\
  (27m ago)\n\
\n\
  我在新手机上用v0.3.0。好像还是连不上相机，比较奇怪吧，然后现在整个app太繁杂了...\n\
  (1m ago)\n\
\n\
> (current)\n\
  [61-65 of 65 items]\n\
\n\
Keyboard: ↑/↓ Navigate  enter Select  esc Cancel\n";
        assert_eq!(
            extract_tui_rewind_cursor(screen_current),
            Some(("(current)".to_string(), true))
        );

        let screen_selected = "\
Rewind Conversation\n\
\n\
> 请你帮忙解锁一下手机屏幕 (确认相机 Z 5 有电/蓝牙待机即可...\n\
  (27m ago)\n\
\n\
  我在新手机上用v0.3.0。好像还是连不上相机，比较奇怪吧，然后现在整个app太繁杂了...\n\
  (1m ago)\n\
\n\
  (current)\n\
  [61-65 of 65 items]\n\
\n\
Keyboard: ↑/↓ Navigate  enter Select  esc Cancel\n";
        let (cur, is_cur) = extract_tui_rewind_cursor(screen_selected).unwrap();
        assert!(!is_cur);
        let cp = CheckpointView {
            id: "turn:62".to_string(),
            kind: "turn".to_string(),
            turn_index: Some(62),
            created_ms: None,
            prompt_preview:
                "请你帮忙解锁一下手机屏幕 (确认相机 Z 5 有电/蓝牙待机即可，开机或关机状态都可以)"
                    .to_string(),
            prompt_text: Some(
                "请你帮忙解锁一下手机屏幕 (确认相机 Z 5 有电/蓝牙待机即可，开机或关机状态都可以)"
                    .to_string(),
            ),
            has_code_snapshot: false,
            snapshot_valid: false,
            tree_sha: None,
            head_sha: None,
            diff_from_current: None,
        };
        assert!(tui_cursor_matches_target(&cur, &cp));
        assert!(!tui_cursor_matches_target("(current)", &cp));
    }

    #[test]
    fn is_tui_input_box_non_empty_detects_agy_and_claude_drafts_and_placeholders() {
        let agy_empty = "\
──────────────────────────────────────────\n\
> Auto mode: edits & safe commands auto-approved (shift+tab to cycle)\n\
──────────────────────────────────────────\n\
? for shortcuts    auto · Gemini 4\n";
        assert!(!is_tui_input_box_non_empty(AgentKind::Agy, agy_empty));

        let agy_bare = "\
──────────────────────────────────────────\n\
>\n\
──────────────────────────────────────────\n\
? for shortcuts\n";
        assert!(!is_tui_input_box_non_empty(AgentKind::Agy, agy_bare));

        let agy_draft = "\
──────────────────────────────────────────\n\
> https://github.com/OpenPhoenix-Team/Phoenix-MWA这是我们发的模型\n\
  继续追问第二行\n\
──────────────────────────────────────────\n\
auto · Gemini 4 Carbon · high\n";
        assert!(is_tui_input_box_non_empty(AgentKind::Agy, agy_draft));

        let claude_placeholder = "\
──────────────────────────────────────────\n\
❯\u{a0}Try \"write a test for app.css\"\n\
──────────────────────────────────────────\n\
  Opus 4.8 | ~/Work/workflow\n";
        assert!(!is_tui_input_box_non_empty(
            AgentKind::Claude,
            claude_placeholder
        ));

        let claude_draft = "\
──────────────────────────────────────────\n\
❯\u{a0}fix the tokenizer bug\n\
──────────────────────────────────────────\n\
  Opus 4.8 | ~/Work/workflow\n";
        assert!(is_tui_input_box_non_empty(AgentKind::Claude, claude_draft));
    }

    #[test]
    fn claude_rewind_action_menu_detects_and_picks_conversation_only_option() {
        let screen = "\
  Rewind\n\
  Choose an option:\n\
  > 1. Restore code and conversation\n\
    2. Restore conversation\n\
    3. Restore code\n\
    4. Never mind\n";
        assert!(is_claude_rewind_action_menu(screen));
        let cur = extract_tui_menu_cursor_line(screen).unwrap();
        assert!(!is_claude_conversation_only_option(&cur));

        let screen_step2 = "\
  Rewind\n\
  Choose an option:\n\
    1. Restore code and conversation\n\
  > 2. Restore conversation\n\
    3. Restore code\n\
    4. Never mind\n";
        let cur2 = extract_tui_menu_cursor_line(screen_step2).unwrap();
        assert!(is_claude_conversation_only_option(&cur2));
    }

    #[test]
    fn count_later_matching_turns_disambiguates_duplicate_prompts() {
        let mk = |idx: usize, p: &str| CheckpointView {
            id: format!("turn:{idx}"),
            kind: "turn".to_string(),
            turn_index: Some(idx),
            created_ms: None,
            prompt_preview: p.to_string(),
            prompt_text: Some(p.to_string()),
            has_code_snapshot: false,
            snapshot_valid: false,
            tree_sha: None,
            head_sha: None,
            diff_from_current: None,
        };
        let target_first = mk(1, "continue");
        let list = vec![
            mk(4, "continue"),
            mk(3, "fix bug"),
            mk(2, "continue"),
            target_first.clone(),
        ];
        assert_eq!(count_later_matching_turns(&list, &target_first), 2);
        assert_eq!(count_later_matching_turns(&list, &list[0]), 0);
    }

    #[test]
    fn is_tui_input_box_non_empty_handles_swarm_and_task_trays_below_input_box() {
        let agy_swarm_non_empty = "\
──────────────────────────────────────────\n\
> [图片: /tmp/foo.png] 这几个你开的测试用完记得关了吧\n\
  第二行补全文本\n\
──────────────────────────────────────────\n\
  ● Swarm(Implement generic cross-node MCP & handoffs)  Done · 482 posts · alt+s board · alt+x dismiss\n\
──────────────────────────────────────────\n\
esc to cancel    auto · Orchestrator · Gemini 4 Neon · xhigh\n\n\n";
        assert!(is_tui_input_box_non_empty(
            AgentKind::Agy,
            agy_swarm_non_empty
        ));

        let agy_swarm_empty = "\
──────────────────────────────────────────\n\
>\n\
──────────────────────────────────────────\n\
  ● Swarm(Implement generic cross-node MCP & handoffs)  Done · 482 posts · alt+s board · alt+x dismiss\n\
──────────────────────────────────────────\n\
esc to cancel    auto · Orchestrator · Gemini 4 Neon · xhigh\n";
        assert!(!is_tui_input_box_non_empty(AgentKind::Agy, agy_swarm_empty));

        let agy_multi_tray_non_empty = "\
──────────────────────────────────────────\n\
> check multi tray draft\n\
──────────────────────────────────────────\n\
  ● Swarm(Research)  Working · 12 posts · alt+s board · alt+x dismiss\n\
──────────────────────────────────────────\n\
  ● Bash(cargo test) running · ctrl+o to expand\n\
──────────────────────────────────────────\n\
? for shortcuts    auto · Gemini 4\n";
        assert!(is_tui_input_box_non_empty(
            AgentKind::Agy,
            agy_multi_tray_non_empty
        ));

        let modal_negative_guard = "\
> quoted markdown from earlier reply\n\
──────────────────────────────────────────\n\
  Do you want to approve this tool execution?\n\
──────────────────────────────────────────\n\
  Press Enter to confirm\n";
        assert!(!is_tui_input_box_non_empty(
            AgentKind::Agy,
            modal_negative_guard
        ));
    }

    #[test]
    fn batched_local_diff_stats_matches_single_diff_tree_and_hits_cache() {
        let dir = std::env::temp_dir().join(format!(
            "starfane_rewind_batch_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let git = |args: &[&str]| {
            let st = std::process::Command::new("git")
                .arg("-C")
                .arg(&dir)
                .args(args)
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@example.com")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@example.com")
                .output()
                .unwrap();
            assert!(
                st.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&st.stderr)
            );
            String::from_utf8_lossy(&st.stdout).trim().to_string()
        };
        git(&["init", "-q"]);
        std::fs::write(dir.join("a.txt"), "line1\nline2\n").unwrap();
        std::fs::write(dir.join("old.txt"), "rename content line 1\nline 2\n").unwrap();
        git(&["add", "-A"]);
        git(&["commit", "-q", "-m", "c1"]);
        let t1 = git(&["rev-parse", "HEAD^{tree}"]);

        // Commit 2: no changes (empty diff against t1? Actually modify binary + rename + edit)
        std::fs::write(dir.join("a.txt"), "line1\nline2_mod\nline3\n").unwrap();
        std::fs::rename(dir.join("old.txt"), dir.join("renamed.txt")).unwrap();
        std::fs::write(dir.join("bin.dat"), [0u8, 1, 2, 0, 255]).unwrap();
        git(&["add", "-A"]);
        git(&["commit", "-q", "-m", "c2"]);
        let t2 = git(&["rev-parse", "HEAD^{tree}"]);

        // Working tree matches t2; create a commit c3 then empty t3 == working tree
        let t_missing = "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef".to_string();
        let dir_str = dir.to_string_lossy().into_owned();
        let sess = mk_local_session(&dir);

        let shas = vec![t1.clone(), t2.clone(), t_missing.clone()];
        let (is_repo, _root, map1) = local_diff_stats(&sess, &dir_str, &shas).unwrap();
        assert!(is_repo);
        assert!(!map1[&t_missing].valid);
        assert!(map1[&t2].valid);
        assert_eq!(map1[&t2].files_changed, 0);

        let d1 = &map1[&t1];
        assert!(d1.valid);
        // Compare against direct single `git diff-tree`
        let direct = run_local_git_capped(
            &dir,
            &["diff-tree", "--numstat", "-r", "-z", &t1, &t2],
            512 * 1024,
            LOCAL_CKPT_TIMEOUT,
        )
        .unwrap();
        let (exp_fc, exp_ins, exp_del, exp_files) = parse_numstat_z(&direct.stdout);
        assert_eq!(d1.files_changed, exp_fc);
        assert_eq!(d1.insertions, exp_ins);
        assert_eq!(d1.deletions, exp_del);
        assert_eq!(d1.files, exp_files);

        // Second call should hit 512-entry LRU cache cleanly with identical result.
        let (_, _, map2) = local_diff_stats(&sess, &dir_str, &shas).unwrap();
        assert_eq!(map1, map2);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
