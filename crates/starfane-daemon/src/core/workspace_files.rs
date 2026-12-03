//! Workspace `@file` path autocomplete backend (`GET /api/sessions/{id}/files`).
//!
//! Resolves a session's `git_root` or `cwd` on both `local` and `ssh` remote hosts with:
//! - Strict `<= 4s` execution timeout (`3.8s` subprocess/SSH budget + `4.0s` outer guard)
//! - Bounded `15s` TTL cache per `(core_id, host_id, root)` (capped at `8,000` files / `64` roots)
//! - `git -C <root> ls-files -co --exclude-standard` primary listing + safe shallow directory walk
//!   fallback (`max_depth = 4`, skipping `.git`, `node_modules`, `target`, `.venv`, `__pycache__`,
//!   `dist`, `build`, and symlinks)
//! - Deterministic ranking: filename prefix > path substring > fuzzy subsequence match.

use super::{lock, Core};
use crate::config::NodeKindConfig;
use serde::{Deserialize, Serialize};
use starfane_proto::{id, ApiError, HostId, HostStatus, SessionId, SessionRecord};
use starfane_tmux::{ssh_universal_quote, ExecTransport, SshExec, REMOTE_SHELL_ENV_BOOTSTRAP};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::io::AsyncReadExt;

/// Default result count returned by `GET /api/sessions/{id}/files`.
pub const DEFAULT_WORKSPACE_FILES_LIMIT: usize = 40;
/// Maximum result count returned by `GET /api/sessions/{id}/files`.
pub const MAX_WORKSPACE_FILES_LIMIT: usize = 200;
/// Maximum file paths indexed per workspace root.
pub const MAX_INDEXED_PATHS: usize = 8_000;
/// Maximum directory traversal depth when `root` is not a Git repository.
pub const MAX_WALK_DEPTH: usize = 4;
/// Cache TTL for indexed workspace file lists (`15s`).
pub const WORKSPACE_FILES_TTL_MS: u64 = 15_000;
/// Maximum cached `(core_id, host_id, root)` entries kept in RAM.
const MAX_CACHED_WORKSPACE_ROOTS: usize = 64;
/// Maximum raw stdout bytes read from `git ls-files` / remote listing (`2 MiB`).
const MAX_LISTING_STDOUT_BYTES: u64 = 2 * 1024 * 1024;
/// Subprocess / SSH inner timeout (`3.8s`, strictly `<= 4s`).
const INNER_EXEC_TIMEOUT: Duration = Duration::from_millis(3_800);
/// Outer async guard timeout (`4.0s`).
const OUTER_EXEC_TIMEOUT: Duration = Duration::from_secs(4);
/// Maximum query length accepted for `@file` filtering.
const MAX_FILE_QUERY_CHARS: usize = 200;

const SKIPPED_DIR_NAMES: &[&str] = &[
    ".git",
    "node_modules",
    "target",
    ".venv",
    "venv",
    "__pycache__",
    "dist",
    "build",
    ".next",
    ".turbo",
    ".cache",
    ".idea",
    "vendor",
    "coverage",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceFileItem {
    pub path: String,
    pub name: String,
    pub dir: String,
    /// `"prefix"`, `"substring"`, `"fuzzy"`, or `"top"`.
    pub match_kind: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceFilesResponse {
    pub session_id: SessionId,
    pub host_id: String,
    pub is_remote: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root: Option<String>,
    pub query: String,
    pub total_indexed: usize,
    pub truncated: bool,
    /// `"git"`, `"walk"`, `"remote_git"`, `"remote_walk"`, or `"none"`.
    pub source: String,
    pub items: Vec<WorkspaceFileItem>,
}

#[derive(Debug, Clone)]
pub(crate) struct IndexedFileEntry {
    pub path: String,
    pub name: String,
    pub dir: String,
    pub path_lower: String,
    pub name_lower: String,
    pub depth: usize,
}

#[derive(Debug, Clone)]
pub(crate) struct IndexedWorkspace {
    pub entries: Vec<IndexedFileEntry>,
    pub truncated: bool,
    pub source: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct RootCacheKey {
    core_id: usize,
    host_id: String,
    root: String,
}

#[derive(Debug)]
struct CachedWorkspaceEntry {
    data: Arc<IndexedWorkspace>,
    expires_ms: u64,
    last_used: u64,
}

#[derive(Debug)]
pub struct WorkspaceFilesCache {
    entries: HashMap<RootCacheKey, CachedWorkspaceEntry>,
    access_seq: u64,
    max_entries: usize,
    ttl_ms: u64,
}

impl Default for WorkspaceFilesCache {
    fn default() -> Self {
        Self::new(MAX_CACHED_WORKSPACE_ROOTS, WORKSPACE_FILES_TTL_MS)
    }
}

impl WorkspaceFilesCache {
    pub fn new(max_entries: usize, ttl_ms: u64) -> Self {
        Self {
            entries: HashMap::new(),
            access_seq: 0,
            max_entries: max_entries.max(1),
            ttl_ms: ttl_ms.max(1),
        }
    }

    fn next_seq(&mut self) -> u64 {
        self.access_seq = self.access_seq.wrapping_add(1);
        self.access_seq
    }

    fn get_fresh(&mut self, key: &RootCacheKey, now_ms: u64) -> Option<Arc<IndexedWorkspace>> {
        let expired = self
            .entries
            .get(key)
            .is_some_and(|e| now_ms >= e.expires_ms);
        if expired {
            self.entries.remove(key);
            return None;
        }
        let seq = self.next_seq();
        let entry = self.entries.get_mut(key)?;
        entry.last_used = seq;
        Some(Arc::clone(&entry.data))
    }

    fn insert(&mut self, key: RootCacheKey, data: Arc<IndexedWorkspace>, now_ms: u64) {
        self.entries.retain(|_, v| now_ms < v.expires_ms);
        if !self.entries.contains_key(&key) && self.entries.len() >= self.max_entries {
            let victim = self
                .entries
                .iter()
                .min_by_key(|(_, v)| v.last_used)
                .map(|(k, _)| k.clone());
            if let Some(v) = victim {
                self.entries.remove(&v);
            }
        }
        let seq = self.next_seq();
        self.entries.insert(
            key,
            CachedWorkspaceEntry {
                data,
                expires_ms: now_ms.saturating_add(self.ttl_ms),
                last_used: seq,
            },
        );
    }
}

fn global_workspace_files_cache() -> &'static Mutex<WorkspaceFilesCache> {
    static CACHE: OnceLock<Mutex<WorkspaceFilesCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(WorkspaceFilesCache::default()))
}

/// Strictly validate an absolute POSIX workspace root (`git_root` or `cwd`).
/// Rejects empty strings, root `/`, control characters, and any `..` traversal components.
pub fn validate_workspace_root(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || !trimmed.starts_with('/') {
        return None;
    }
    if trimmed.chars().any(|c| c == '\0' || c.is_control()) {
        return None;
    }
    let path = Path::new(trimmed);
    let mut has_normal = false;
    for comp in path.components() {
        match comp {
            Component::RootDir | Component::CurDir => {}
            Component::Normal(_) => has_normal = true,
            Component::ParentDir | Component::Prefix(_) => return None,
        }
    }
    if !has_normal {
        // Never allow scanning filesystem root `/`.
        return None;
    }
    let clean = trimmed.trim_end_matches('/');
    if clean.is_empty() {
        None
    } else {
        Some(clean.to_string())
    }
}

/// Sanitize and validate a relative file path inside a workspace root.
/// Rejects absolute paths, control characters, `.DS_Store`, and `.` / `..` segments.
pub fn sanitize_relative_file_path(raw: &str) -> Option<String> {
    let s = raw.trim_matches(|c| c == '\r' || c == '\n');
    let stripped = s.strip_prefix("./").unwrap_or(s);
    if stripped.is_empty()
        || stripped.starts_with('/')
        || stripped.starts_with('\\')
        || stripped.chars().any(|c| c == '\0' || c.is_control())
    {
        return None;
    }
    let mut parts = Vec::new();
    for seg in stripped.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." || seg.contains('\\') {
            return None;
        }
        if SKIPPED_DIR_NAMES.contains(&seg) {
            return None;
        }
        parts.push(seg);
    }
    if parts.is_empty() {
        return None;
    }
    if parts.last() == Some(&".DS_Store") {
        return None;
    }
    Some(parts.join("/"))
}

fn build_indexed_entry(rel_path: String) -> IndexedFileEntry {
    let (dir, name) = match rel_path.rsplit_once('/') {
        Some((d, n)) => (d.to_string(), n.to_string()),
        None => (String::new(), rel_path.clone()),
    };
    let depth = rel_path.bytes().filter(|&b| b == b'/').count();
    let path_lower = rel_path.to_lowercase();
    let name_lower = name.to_lowercase();
    IndexedFileEntry {
        path: rel_path,
        name,
        dir,
        path_lower,
        name_lower,
        depth,
    }
}

pub(crate) fn build_indexed_workspace_from_paths<I, S>(
    raw_paths: I,
    cap: usize,
    source: &str,
) -> IndexedWorkspace
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut seen: HashSet<String> = HashSet::new();
    let mut entries = Vec::new();
    let mut truncated = false;
    for raw in raw_paths {
        let Some(clean) = sanitize_relative_file_path(raw.as_ref()) else {
            continue;
        };
        if !seen.insert(clean.clone()) {
            continue;
        }
        if entries.len() >= cap {
            truncated = true;
            break;
        }
        entries.push(build_indexed_entry(clean));
    }
    IndexedWorkspace {
        entries,
        truncated,
        source: source.to_string(),
    }
}

/// Normalize a user `@file` filter query (strips leading `@` and `./`, normalizes `\` -> `/`).
pub fn normalize_file_query(raw: &str) -> String {
    let trimmed = raw.trim();
    let without_at = trimmed.strip_prefix('@').unwrap_or(trimmed).trim();
    let unified = without_at.replace('\\', "/");
    let stripped = unified.strip_prefix("./").unwrap_or(&unified);
    stripped.chars().take(MAX_FILE_QUERY_CHARS).collect()
}

/// Compute a fuzzy subsequence penalty score when all characters of `needle_chars` appear in order
/// inside `haystack_lower` (`Some(lower_penalty_is_better)`, `None` if not a subsequence).
fn fuzzy_subsequence_penalty(needle_chars: &[char], haystack_lower: &str) -> Option<u32> {
    if needle_chars.is_empty() {
        return Some(0);
    }
    let mut n_idx = 0usize;
    let mut first_pos = 0usize;
    let mut prev_match_pos: Option<usize> = None;
    let mut boundary_hits = 0u32;
    let mut consecutive_hits = 0u32;
    let mut prev_char = '/';

    for (pos, hch) in haystack_lower.chars().enumerate() {
        if hch == needle_chars[n_idx] {
            if n_idx == 0 {
                first_pos = pos;
            }
            if matches!(prev_char, '/' | '_' | '-' | '.') || pos == 0 {
                boundary_hits += 1;
            }
            if prev_match_pos == Some(pos.saturating_sub(1)) {
                consecutive_hits += 1;
            }
            prev_match_pos = Some(pos);
            n_idx += 1;
            if n_idx == needle_chars.len() {
                let span = (pos + 1).saturating_sub(first_pos) as u32;
                let gap_penalty = span.saturating_sub(needle_chars.len() as u32) * 4;
                let bonus = boundary_hits * 3 + consecutive_hits * 2;
                return Some((1000u32 + gap_penalty + (first_pos as u32)).saturating_sub(bonus));
            }
        }
        prev_char = hch;
    }
    None
}

/// Rank indexed workspace files against `raw_query` using strict tier precedence:
/// 1. Filename prefix (`match_kind = "prefix"`, with exact filename/path first)
/// 2. Path substring (`match_kind = "substring"`, with path/segment prefix first)
/// 3. Fuzzy subsequence (`match_kind = "fuzzy"`)
pub(crate) fn rank_workspace_files(
    entries: &[IndexedFileEntry],
    raw_query: &str,
    limit: usize,
) -> Vec<WorkspaceFileItem> {
    let eff_limit = if limit == 0 {
        DEFAULT_WORKSPACE_FILES_LIMIT
    } else {
        limit.clamp(1, MAX_WORKSPACE_FILES_LIMIT)
    };
    let q = normalize_file_query(raw_query);
    if q.is_empty() {
        let mut top: Vec<&IndexedFileEntry> = entries.iter().collect();
        top.sort_by(|a, b| {
            a.depth
                .cmp(&b.depth)
                .then_with(|| a.path.len().cmp(&b.path.len()))
                .then_with(|| a.path.cmp(&b.path))
        });
        return top
            .into_iter()
            .take(eff_limit)
            .map(|e| WorkspaceFileItem {
                path: e.path.clone(),
                name: e.name.clone(),
                dir: e.dir.clone(),
                match_kind: "top".to_string(),
            })
            .collect();
    }

    let q_lower = q.to_lowercase();
    let slash_q = format!("/{q_lower}");
    let q_chars: Vec<char> = q_lower.chars().collect();

    struct ScoredFile<'a> {
        tier: u8,
        sub_rank: u32,
        depth: usize,
        name_len: usize,
        path_len: usize,
        kind: &'static str,
        entry: &'a IndexedFileEntry,
    }

    let mut scored: Vec<ScoredFile<'_>> = Vec::new();

    for e in entries {
        if e.name_lower == q_lower || e.path_lower == q_lower {
            scored.push(ScoredFile {
                tier: 0,
                sub_rank: 0,
                depth: e.depth,
                name_len: e.name.len(),
                path_len: e.path.len(),
                kind: "prefix",
                entry: e,
            });
        } else if e.name_lower.starts_with(&q_lower) {
            scored.push(ScoredFile {
                tier: 1,
                sub_rank: 0,
                depth: e.depth,
                name_len: e.name.len(),
                path_len: e.path.len(),
                kind: "prefix",
                entry: e,
            });
        } else if let Some(pos) = e.path_lower.find(&q_lower) {
            let sub = if pos == 0 {
                0
            } else if e.path_lower.contains(&slash_q) {
                1
            } else if e.name_lower.contains(&q_lower) {
                2
            } else {
                3 + (pos.min(500) as u32)
            };
            scored.push(ScoredFile {
                tier: 2,
                sub_rank: sub,
                depth: e.depth,
                name_len: e.name.len(),
                path_len: e.path.len(),
                kind: "substring",
                entry: e,
            });
        } else if let Some(penalty) = fuzzy_subsequence_penalty(&q_chars, &e.path_lower) {
            scored.push(ScoredFile {
                tier: 3,
                sub_rank: penalty,
                depth: e.depth,
                name_len: e.name.len(),
                path_len: e.path.len(),
                kind: "fuzzy",
                entry: e,
            });
        }
    }

    scored.sort_by(|a, b| {
        a.tier
            .cmp(&b.tier)
            .then_with(|| a.sub_rank.cmp(&b.sub_rank))
            .then_with(|| a.name_len.cmp(&b.name_len))
            .then_with(|| a.depth.cmp(&b.depth))
            .then_with(|| a.path_len.cmp(&b.path_len))
            .then_with(|| a.entry.path.cmp(&b.entry.path))
    });

    scored
        .into_iter()
        .take(eff_limit)
        .map(|s| WorkspaceFileItem {
            path: s.entry.path.clone(),
            name: s.entry.name.clone(),
            dir: s.entry.dir.clone(),
            match_kind: s.kind.to_string(),
        })
        .collect()
}

/// Safe non-symlink shallow directory walk (`max_depth = 4`, skipping ignored build/vendor dirs).
pub(crate) fn shallow_walk_workspace(
    root: &Path,
    max_depth: usize,
    cap: usize,
    deadline: Instant,
) -> IndexedWorkspace {
    let mut raw_paths: Vec<String> = Vec::new();
    let mut truncated = false;
    let mut queue: VecDeque<(PathBuf, String, usize)> = VecDeque::new();
    queue.push_back((root.to_path_buf(), String::new(), 1));

    while let Some((dir_path, rel_prefix, depth)) = queue.pop_front() {
        if Instant::now() >= deadline {
            truncated = true;
            break;
        }
        let Ok(rd) = fs::read_dir(&dir_path) else {
            continue;
        };
        let mut dir_entries: Vec<fs::DirEntry> = rd.flatten().collect();
        dir_entries.sort_by_key(fs::DirEntry::file_name);

        for entry in dir_entries {
            if Instant::now() >= deadline {
                truncated = true;
                break;
            }
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            // Never follow symlinks outside workspace or into cycles.
            if ft.is_symlink() {
                continue;
            }
            let file_name_os = entry.file_name();
            let Some(name) = file_name_os.to_str() else {
                continue;
            };
            if name.is_empty() || name == "." || name == ".." || name == ".DS_Store" {
                continue;
            }
            if SKIPPED_DIR_NAMES.contains(&name) {
                continue;
            }
            let rel = if rel_prefix.is_empty() {
                name.to_string()
            } else {
                format!("{rel_prefix}/{name}")
            };
            if ft.is_dir() {
                if depth < max_depth {
                    queue.push_back((entry.path(), rel, depth + 1));
                }
            } else if ft.is_file() {
                if raw_paths.len() >= cap {
                    truncated = true;
                    break;
                }
                raw_paths.push(rel);
            }
        }
        if truncated {
            break;
        }
    }

    let mut ws = build_indexed_workspace_from_paths(raw_paths, cap, "walk");
    if truncated {
        ws.truncated = true;
    }
    ws
}

async fn collect_local_git_ls_files(root: &str, cap: usize) -> Option<IndexedWorkspace> {
    let mut child = tokio::process::Command::new("git")
        .args(["-C", root, "ls-files", "-co", "--exclude-standard", "-z"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .ok()?;

    let mut stdout = child.stdout.take()?;
    let mut buf = Vec::with_capacity(64 * 1024);
    let mut limited = (&mut stdout).take(MAX_LISTING_STDOUT_BYTES);
    if limited.read_to_end(&mut buf).await.is_err() {
        let _ = child.kill().await;
        return None;
    }
    let hit_byte_cap = buf.len() as u64 >= MAX_LISTING_STDOUT_BYTES;
    if hit_byte_cap {
        let _ = child.kill().await;
        let _ = child.wait().await;
    } else {
        let status = child.wait().await.ok()?;
        if !status.success() {
            return None;
        }
    }

    let mut raw_paths = Vec::new();
    let mut truncated = hit_byte_cap;
    for chunk in buf.split(|&b| b == 0) {
        if chunk.is_empty() {
            continue;
        }
        if let Ok(s) = std::str::from_utf8(chunk) {
            if raw_paths.len() >= cap {
                truncated = true;
                break;
            }
            raw_paths.push(s.to_string());
        }
    }
    let mut ws = build_indexed_workspace_from_paths(raw_paths, cap, "git");
    if truncated {
        ws.truncated = true;
    }
    Some(ws)
}

async fn index_local_workspace(root: String) -> IndexedWorkspace {
    let root_path = PathBuf::from(&root);
    let is_dir = tokio::fs::metadata(&root_path)
        .await
        .is_ok_and(|m| m.is_dir());
    if !is_dir {
        return IndexedWorkspace {
            entries: Vec::new(),
            truncated: false,
            source: "none".to_string(),
        };
    }

    if let Ok(Some(git_ws)) = tokio::time::timeout(
        INNER_EXEC_TIMEOUT,
        collect_local_git_ls_files(&root, MAX_INDEXED_PATHS),
    )
    .await
    {
        return git_ws;
    }

    let deadline = Instant::now() + Duration::from_millis(3_500);
    tokio::task::spawn_blocking(move || {
        shallow_walk_workspace(&root_path, MAX_WALK_DEPTH, MAX_INDEXED_PATHS, deadline)
    })
    .await
    .unwrap_or_else(|_| IndexedWorkspace {
        entries: Vec::new(),
        truncated: false,
        source: "none".to_string(),
    })
}

fn sanitize_ssh_sock_name(id: &str) -> String {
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

pub(crate) fn build_remote_files_script(root: &str, cap: usize) -> String {
    let quoted_root = ssh_universal_quote(root);
    let line_cap = cap.saturating_add(1);
    format!(
        concat!(
            "{bootstrap}\n",
            "ROOT={quoted_root}\n",
            "if [ ! -d \"$ROOT\" ]; then\n",
            "  printf '__SF_SRC__:none\\n'\n",
            "  exit 0\n",
            "fi\n",
            "cd \"$ROOT\" || exit 0\n",
            "if command -v git >/dev/null 2>&1 && git rev-parse --is-inside-work-tree >/dev/null 2>&1; then\n",
            "  printf '__SF_SRC__:remote_git\\n'\n",
            "  git ls-files -co --exclude-standard 2>/dev/null | head -n {line_cap}\n",
            "else\n",
            "  printf '__SF_SRC__:remote_walk\\n'\n",
            "  find . -maxdepth {depth} \\\n",
            "    \\( -name .git -o -name node_modules -o -name target -o -name .venv -o -name venv -o -name __pycache__ -o -name dist -o -name build -o -name .next -o -name .turbo -o -name .cache -o -name .idea -o -name vendor -o -name coverage \\) -prune \\\n",
            "    -o -type f -print 2>/dev/null | sed 's|^\\./||' | head -n {line_cap}\n",
            "fi\n",
        ),
        bootstrap = REMOTE_SHELL_ENV_BOOTSTRAP,
        quoted_root = quoted_root,
        line_cap = line_cap,
        depth = MAX_WALK_DEPTH,
    )
}

pub(crate) fn parse_remote_files_output(stdout: &str, cap: usize) -> IndexedWorkspace {
    let mut lines = stdout.lines();
    let first = lines.next().unwrap_or("").trim();
    match first.strip_prefix("__SF_SRC__:") {
        Some("remote_git") => build_indexed_workspace_from_paths(lines, cap, "remote_git"),
        Some("remote_walk") => build_indexed_workspace_from_paths(lines, cap, "remote_walk"),
        Some("none") => IndexedWorkspace {
            entries: Vec::new(),
            truncated: false,
            source: "none".to_string(),
        },
        Some(_) => build_indexed_workspace_from_paths(lines, cap, "remote_walk"),
        None => build_indexed_workspace_from_paths(
            std::iter::once(first).chain(lines),
            cap,
            "remote_walk",
        ),
    }
}

async fn index_remote_ssh_workspace(core: &Core, host_id: &str, root: String) -> IndexedWorkspace {
    let hid = HostId::new(host_id);
    let circuit_offline =
        core.inner.remote_nodes.get(&hid).is_some_and(|p| {
            p.circuit_status() == HostStatus::Offline && p.next_retry_ms().is_some()
        });
    if circuit_offline {
        return IndexedWorkspace {
            entries: Vec::new(),
            truncated: false,
            source: "none".to_string(),
        };
    }

    let Some(node_cfg) = core
        .inner
        .cfg
        .nodes
        .iter()
        .find(|n| {
            n.enabled
                && n.id.trim() == host_id
                && (!n.ssh_target.trim().is_empty()
                    || (n.kind == NodeKindConfig::Bridge && !n.exec_cmd.is_empty()))
        })
        .cloned()
    else {
        return IndexedWorkspace {
            entries: Vec::new(),
            truncated: false,
            source: "none".to_string(),
        };
    };

    let script = build_remote_files_script(&root, MAX_INDEXED_PATHS);
    let join_res = if node_cfg.kind == NodeKindConfig::Bridge && !node_cfg.exec_cmd.is_empty() {
        let provider = node_cfg
            .normalized_bridge_provider()
            .unwrap_or("custom")
            .to_string();
        let bridge_exec = crate::bridge_node::BridgeExec::new(
            &provider,
            node_cfg.exec_cmd.clone(),
            node_cfg.effective_connect_timeout_secs().min(3),
        );
        tokio::time::timeout(
            OUTER_EXEC_TIMEOUT,
            tokio::task::spawn_blocking(move || {
                bridge_exec.run_shell_bytes(&script, None, INNER_EXEC_TIMEOUT)
            }),
        )
        .await
    } else {
        let control_path = core
            .inner
            .state_dir
            .join("ssh-cm")
            .join(format!("cm-{}.sock", sanitize_ssh_sock_name(host_id)));
        let ssh_exec = SshExec::new(node_cfg.ssh_target.trim(), control_path)
            .with_ssh_bin(node_cfg.ssh_bin_override())
            .with_connect_timeout_secs(node_cfg.effective_connect_timeout_secs().min(3))
            .with_compression(node_cfg.compression)
            .with_extra_args(node_cfg.ssh_args.clone())
            .with_timeout(INNER_EXEC_TIMEOUT);
        tokio::time::timeout(
            OUTER_EXEC_TIMEOUT,
            tokio::task::spawn_blocking(move || {
                ssh_exec.run_idempotent_shell_bytes(&script, None, INNER_EXEC_TIMEOUT)
            }),
        )
        .await
    };

    let Ok(Ok(Ok(out))) = join_res else {
        return IndexedWorkspace {
            entries: Vec::new(),
            truncated: false,
            source: "none".to_string(),
        };
    };
    if !out.success() && out.stdout.is_empty() {
        return IndexedWorkspace {
            entries: Vec::new(),
            truncated: false,
            source: "none".to_string(),
        };
    }
    let stdout_capped = &out.stdout[..out.stdout.len().min(MAX_LISTING_STDOUT_BYTES as usize)];
    let text = String::from_utf8_lossy(stdout_capped);
    parse_remote_files_output(&text, MAX_INDEXED_PATHS)
}

fn resolve_session_workspace_root(session: &SessionRecord) -> Option<String> {
    session
        .git_root
        .as_deref()
        .and_then(validate_workspace_root)
        .or_else(|| session.cwd.as_deref().and_then(validate_workspace_root))
}

impl Core {
    /// List and rank workspace files for `@file` autocomplete (`GET /api/sessions/{id}/files`).
    pub async fn session_workspace_files(
        &self,
        sid: &SessionId,
        raw_query: &str,
        limit: usize,
    ) -> Result<WorkspaceFilesResponse, ApiError> {
        self.session_workspace_files_with_cache(
            sid,
            raw_query,
            limit,
            global_workspace_files_cache(),
        )
        .await
    }

    pub(crate) async fn session_workspace_files_with_cache(
        &self,
        sid: &SessionId,
        raw_query: &str,
        limit: usize,
        cache: &'static Mutex<WorkspaceFilesCache>,
    ) -> Result<WorkspaceFilesResponse, ApiError> {
        let session = {
            let st = lock(&self.inner.state);
            st.sessions
                .get(sid)
                .cloned()
                .ok_or_else(|| ApiError::not_found(format!("session {sid}")))?
        };

        let host_id = session.effective_host_id().to_string();
        let is_remote = !session.is_local_host();
        let clean_query = normalize_file_query(raw_query);

        let Some(root) = resolve_session_workspace_root(&session) else {
            return Ok(WorkspaceFilesResponse {
                session_id: sid.clone(),
                host_id,
                is_remote,
                root: None,
                query: clean_query,
                total_indexed: 0,
                truncated: false,
                source: "none".to_string(),
                items: Vec::new(),
            });
        };

        let core_id = Arc::as_ptr(&self.inner) as usize;
        let cache_key = RootCacheKey {
            core_id,
            host_id: host_id.clone(),
            root: root.clone(),
        };
        let now_ms = id::now_ms();
        let cached = lock(cache).get_fresh(&cache_key, now_ms);

        let indexed = if let Some(hit) = cached {
            hit
        } else {
            let built = if is_remote {
                index_remote_ssh_workspace(self, &host_id, root.clone()).await
            } else {
                tokio::time::timeout(OUTER_EXEC_TIMEOUT, index_local_workspace(root.clone()))
                    .await
                    .unwrap_or_else(|_| IndexedWorkspace {
                        entries: Vec::new(),
                        truncated: false,
                        source: "none".to_string(),
                    })
            };
            let arc = Arc::new(built);
            if arc.source != "none" {
                lock(cache).insert(cache_key, Arc::clone(&arc), id::now_ms());
            }
            arc
        };

        let items = rank_workspace_files(&indexed.entries, &clean_query, limit);
        Ok(WorkspaceFilesResponse {
            session_id: sid.clone(),
            host_id,
            is_remote,
            root: Some(root),
            query: clean_query,
            total_indexed: indexed.entries.len(),
            truncated: indexed.truncated,
            source: indexed.source.clone(),
            items,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use starfane_proto::{AgentKind, Confidence, PaneResolution, SessionState};
    use std::process::Command;

    fn test_core(root: &Path) -> Core {
        let mut cfg = crate::config::StarfaneConfig::default();
        cfg.paths.tmux = "/usr/bin/false".into();
        cfg.zellij.enabled = false;
        Core::new(&crate::DaemonConfig {
            state_dir: root.join("state"),
            socket: root.join("state/starfaned.sock"),
            config: cfg,
            web_dir: None,
            foreground: true,
        })
        .unwrap()
    }

    fn dummy_session(id: &str, cwd: Option<&str>, git_root: Option<&str>) -> SessionRecord {
        SessionRecord {
            session_id: SessionId::new(id),
            agent: AgentKind::Claude,
            custom_agent: None,
            pane: None,
            pane_resolution: PaneResolution::Unknown,
            cwd: cwd.map(String::from),
            git_root: git_root.map(String::from),
            model: None,
            effort: None,
            state: SessionState::Idle,
            state_since_ms: 1,
            last_event_id: None,
            last_event_ms: 1,
            last_message: None,
            last_error: None,
            parent_session_id: None,
            is_subagent: false,
            subagent_count: 0,
            active_subagents: 0,
            stage: None,
            unread_inbox: 0,
            confidence: Confidence::Exact,
            tmux_target: None,
            tmux_label: Some("demo".into()),
            discovered_only: false,
            transcript_path: None,
            metrics: None,
            host_id: None,
            host_display_name: None,
            mux_kind: Some("tmux".into()),
            resume_id: None,
            suspended_at_ms: None,
            recovery: None,
        }
    }

    #[test]
    fn root_and_relative_path_validation_blocks_traversal_and_control_chars() {
        assert_eq!(validate_workspace_root("/"), None);
        assert_eq!(validate_workspace_root("relative/dir"), None);
        assert_eq!(validate_workspace_root("/Users/demo/../etc"), None);
        assert_eq!(validate_workspace_root("/Users/demo\n/bad"), None);
        assert_eq!(
            validate_workspace_root("/Users/demo/project/"),
            Some("/Users/demo/project".into())
        );

        assert_eq!(sanitize_relative_file_path("../secret.txt"), None);
        assert_eq!(sanitize_relative_file_path("/etc/passwd"), None);
        assert_eq!(sanitize_relative_file_path("src/../Cargo.toml"), None);
        assert_eq!(
            sanitize_relative_file_path("node_modules/pkg/index.js"),
            None
        );
        assert_eq!(
            sanitize_relative_file_path("./web/js/workspace.js"),
            Some("web/js/workspace.js".into())
        );
    }

    #[test]
    fn ranking_strictly_orders_filename_prefix_over_path_substring_over_fuzzy() {
        let ws = build_indexed_workspace_from_paths(
            [
                "docs/workspace_guide.md",
                "crates/workspace/mod.rs",
                "web/js/workspace.js",
                "web/js/ws_shell_helper.js",
            ],
            100,
            "git",
        );

        // Query `"work"`:
        // - `web/js/workspace.js` & `docs/workspace_guide.md` have filename prefix `work*`
        // - `crates/workspace/mod.rs` has path substring `workspace` (filename is `mod.rs`)
        let ranked = rank_workspace_files(&ws.entries, "work", 10);
        assert_eq!(ranked[0].path, "web/js/workspace.js");
        assert_eq!(ranked[0].match_kind, "prefix");
        assert_eq!(ranked[1].path, "docs/workspace_guide.md");
        assert_eq!(ranked[1].match_kind, "prefix");
        assert_eq!(ranked[2].path, "crates/workspace/mod.rs");
        assert_eq!(ranked[2].match_kind, "substring");

        // Fuzzy subsequence `"wjw"` matches `web/js/workspace.js` and `web/js/ws_shell_helper.js`.
        let fuzzy = rank_workspace_files(&ws.entries, "@wjw", 10);
        assert!(!fuzzy.is_empty());
        assert_eq!(fuzzy[0].match_kind, "fuzzy");
        assert!(fuzzy.iter().any(|it| it.path == "web/js/workspace.js"));
    }

    #[test]
    fn ttl_cache_serves_fresh_and_evicts_expired() {
        let mut cache = WorkspaceFilesCache::new(2, 15_000);
        let k1 = RootCacheKey {
            core_id: 1,
            host_id: "local".into(),
            root: "/w/a".into(),
        };
        let data = Arc::new(build_indexed_workspace_from_paths(
            ["Cargo.toml"],
            10,
            "git",
        ));
        cache.insert(k1.clone(), Arc::clone(&data), 1_000);
        assert!(cache.get_fresh(&k1, 15_999).is_some());
        assert!(cache.get_fresh(&k1, 16_000).is_none());
    }

    #[tokio::test]
    async fn local_workspace_files_supports_git_ls_files_and_non_git_shallow_walk() {
        let base = std::env::temp_dir().join(format!("starfane-wfiles-{}", id::new_id("T")));
        let git_dir = base.join("git-proj");
        let walk_dir = base.join("plain-proj");
        fs::create_dir_all(git_dir.join("src")).unwrap();
        fs::create_dir_all(git_dir.join("target/debug")).unwrap();
        fs::write(git_dir.join(".gitignore"), "target/\nignored.log\n").unwrap();
        fs::write(git_dir.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
        fs::write(git_dir.join("src/lib.rs"), "pub fn hi() {}\n").unwrap();
        fs::write(git_dir.join("ignored.log"), "secret\n").unwrap();
        fs::write(git_dir.join("target/debug/bin"), "bin").unwrap();

        let git_ok = Command::new("git")
            .args(["-C", git_dir.to_str().unwrap(), "init", "-q"])
            .status()
            .is_ok_and(|s| s.success());

        // Non-git directory with skipped `node_modules` and depth > 4 file
        fs::create_dir_all(walk_dir.join("web/js")).unwrap();
        fs::create_dir_all(walk_dir.join("node_modules/pkg")).unwrap();
        fs::create_dir_all(walk_dir.join("a/b/c/d/e")).unwrap();
        fs::write(walk_dir.join("README.md"), "# hi\n").unwrap();
        fs::write(walk_dir.join("web/js/app.js"), "console.log(1)\n").unwrap();
        fs::write(walk_dir.join("node_modules/pkg/index.js"), "skip\n").unwrap();
        fs::write(walk_dir.join("a/b/c/d/e/too_deep.txt"), "deep\n").unwrap();

        let core = test_core(&base);
        {
            let mut st = lock(&core.inner.state);
            st.sessions.insert(
                SessionId::new("s-git"),
                dummy_session(
                    "s-git",
                    Some(git_dir.to_str().unwrap()),
                    Some(git_dir.to_str().unwrap()),
                ),
            );
            st.sessions.insert(
                SessionId::new("s-walk"),
                dummy_session("s-walk", Some(walk_dir.to_str().unwrap()), None),
            );
        }

        if git_ok {
            let g_res = core
                .session_workspace_files(&SessionId::new("s-git"), "Cargo", 20)
                .await
                .unwrap();
            assert_eq!(g_res.source, "git");
            assert_eq!(g_res.items[0].path, "Cargo.toml");
            let all_git = core
                .session_workspace_files(&SessionId::new("s-git"), "", 50)
                .await
                .unwrap();
            assert!(!all_git.items.iter().any(|i| i.path.contains("ignored.log")));
            assert!(!all_git.items.iter().any(|i| i.path.starts_with("target/")));
        }

        let w_res = core
            .session_workspace_files(&SessionId::new("s-walk"), "", 50)
            .await
            .unwrap();
        assert_eq!(w_res.source, "walk");
        assert!(w_res.items.iter().any(|i| i.path == "README.md"));
        assert!(w_res.items.iter().any(|i| i.path == "web/js/app.js"));
        assert!(!w_res.items.iter().any(|i| i.path.contains("node_modules")));
        assert!(!w_res.items.iter().any(|i| i.path.contains("too_deep.txt")));

        let parsed_remote = parse_remote_files_output(
            "__SF_SRC__:remote_git\nCargo.toml\nsrc/main.rs\n../escape.rs\n",
            20,
        );
        assert_eq!(parsed_remote.source, "remote_git");
        assert_eq!(parsed_remote.entries.len(), 2);

        let _ = fs::remove_dir_all(&base);
    }
}
