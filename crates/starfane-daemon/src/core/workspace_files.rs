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
use starfane_proto::{
    id, ApiError, ErrorCode, HostId, HostKind, SessionFileItem, SessionFilesResponse,
    SessionGrepMatch, SessionId, SessionRecord,
};
use starfane_tmux::{ssh_universal_quote, REMOTE_SHELL_ENV_BOOTSTRAP};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::io::Read;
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
/// Maximum grep pattern length accepted by `session_files`.
const MAX_GREP_PATTERN_CHARS: usize = 512;
/// Maximum UTF-8 bytes kept per grep match line.
const MAX_GREP_LINE_BYTES: usize = 512;
/// Maximum local file size scanned during in-process literal grep fallback (`2 MiB`).
const MAX_LOCAL_GREP_FILE_BYTES: u64 = 2 * 1024 * 1024;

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

pub type WorkspaceFileItem = SessionFileItem;
pub type WorkspaceFilesResponse = SessionFilesResponse;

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
    in_flight: HashMap<RootCacheKey, tokio::sync::watch::Receiver<Option<Arc<IndexedWorkspace>>>>,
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
            in_flight: HashMap::new(),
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
    if super::local_files::is_sensitive_rel_str(stripped) {
        return None;
    }
    Some(parts.join("/"))
}

/// Validate an optional relative `path_prefix` inside a workspace root for listing or grep.
pub(crate) fn validate_workspace_path_prefix(raw: &str) -> Result<Option<String>, ApiError> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() || trimmed == "." || trimmed == "./" {
        return Ok(None);
    }
    let stripped = trimmed.strip_prefix("./").unwrap_or(trimmed);
    if stripped.is_empty() || stripped == "." {
        return Ok(None);
    }
    if stripped.starts_with('/')
        || stripped.starts_with('~')
        || stripped.starts_with('-')
        || stripped.starts_with('\\')
        || stripped.chars().any(|c| c == '\0' || c.is_control())
    {
        return Err(ApiError::bad_request(
            "path_prefix must be a clean relative path inside the workspace",
        ));
    }
    if super::local_files::is_sensitive_rel_str(stripped) {
        return Err(ApiError::new(
            ErrorCode::GateRejected,
            "path_prefix targets a sensitive credential or config path",
        ));
    }
    let mut parts = Vec::new();
    for seg in stripped.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." || seg.contains('\\') {
            return Err(ApiError::bad_request(
                "path_prefix cannot contain '..' or empty/invalid segments",
            ));
        }
        if SKIPPED_DIR_NAMES.contains(&seg) {
            return Err(ApiError::new(
                ErrorCode::GateRejected,
                format!("path_prefix segment '{seg}' is excluded"),
            ));
        }
        parts.push(seg);
    }
    if parts.is_empty() {
        Ok(None)
    } else {
        Ok(Some(parts.join("/")))
    }
}

/// Validate an optional `grep` search pattern (rejecting NUL/newlines/oversized patterns).
pub(crate) fn validate_grep_pattern(raw: &str) -> Result<Option<String>, ApiError> {
    if raw.is_empty() {
        return Ok(None);
    }
    if raw.contains(['\0', '\r', '\n']) {
        return Err(ApiError::bad_request(
            "grep pattern cannot contain NUL or newline characters",
        ));
    }
    if raw.chars().count() > MAX_GREP_PATTERN_CHARS {
        return Err(ApiError::bad_request(format!(
            "grep pattern exceeds {MAX_GREP_PATTERN_CHARS} chars"
        )));
    }
    Ok(Some(raw.to_string()))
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
    entries.sort_by(|a, b| {
        a.depth
            .cmp(&b.depth)
            .then_with(|| a.path.len().cmp(&b.path.len()))
            .then_with(|| a.path.cmp(&b.path))
    });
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
        return entries
            .iter()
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

async fn collect_local_git_ls_files(
    root: &str,
    path_prefix: Option<&str>,
    cap: usize,
) -> Option<IndexedWorkspace> {
    let mut cmd = tokio::process::Command::new("git");
    cmd.env("GIT_TERMINAL_PROMPT", "0").args([
        "-c",
        "core.fsmonitor=false",
        "--no-optional-locks",
        "-c",
        "core.quotePath=false",
        "-C",
        root,
        "ls-files",
        "-co",
        "--exclude-standard",
        "-z",
    ]);
    if let Some(p) = path_prefix {
        cmd.args(["--", p]);
    }
    let mut child = cmd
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

pub(crate) async fn index_local_workspace(
    root: String,
    path_prefix: Option<String>,
) -> IndexedWorkspace {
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
        collect_local_git_ls_files(&root, path_prefix.as_deref(), MAX_INDEXED_PATHS),
    )
    .await
    {
        return git_ws;
    }

    let deadline = Instant::now() + Duration::from_millis(3_500);
    tokio::task::spawn_blocking(move || {
        let walk_root = match path_prefix.as_deref() {
            Some(p) => {
                let candidate = root_path.join(p);
                if candidate.is_file() {
                    if let Some(clean) = sanitize_relative_file_path(p) {
                        return build_indexed_workspace_from_paths(
                            [clean],
                            MAX_INDEXED_PATHS,
                            "walk",
                        );
                    }
                }
                if !candidate.is_dir() {
                    return IndexedWorkspace {
                        entries: Vec::new(),
                        truncated: false,
                        source: "walk".to_string(),
                    };
                }
                let ws =
                    shallow_walk_workspace(&candidate, MAX_WALK_DEPTH, MAX_INDEXED_PATHS, deadline);
                let prefixed: Vec<String> = ws
                    .entries
                    .into_iter()
                    .map(|e| format!("{p}/{}", e.path))
                    .collect();
                let mut out =
                    build_indexed_workspace_from_paths(prefixed, MAX_INDEXED_PATHS, "walk");
                out.truncated = ws.truncated;
                return out;
            }
            None => root_path,
        };
        shallow_walk_workspace(&walk_root, MAX_WALK_DEPTH, MAX_INDEXED_PATHS, deadline)
    })
    .await
    .unwrap_or_else(|_| IndexedWorkspace {
        entries: Vec::new(),
        truncated: false,
        source: "none".to_string(),
    })
}

fn truncate_grep_text(s: &str, max_bytes: usize) -> String {
    let clean = s.trim_end_matches(['\r', '\n']);
    if clean.len() <= max_bytes {
        return clean.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !clean.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &clean[..end])
}

pub(crate) fn parse_grep_lines(
    raw: &str,
    limit: usize,
    base_prefix: Option<&str>,
) -> (Vec<SessionGrepMatch>, bool) {
    let eff_limit = limit.clamp(1, MAX_WORKSPACE_FILES_LIMIT);
    let mut matches = Vec::new();
    let mut truncated = false;
    for line in raw.lines() {
        let Some((raw_path, rest)) = line.split_once(':') else {
            continue;
        };
        let Some((line_str, text)) = rest.split_once(':') else {
            continue;
        };
        let Ok(lineno) = line_str.trim().parse::<usize>() else {
            continue;
        };
        if lineno == 0 {
            continue;
        }
        let stripped = raw_path.strip_prefix("./").unwrap_or(raw_path);
        let joined = match base_prefix {
            Some(p) if !stripped.starts_with(p) => format!("{p}/{stripped}"),
            _ => stripped.to_string(),
        };
        let Some(clean_path) = sanitize_relative_file_path(&joined) else {
            continue;
        };
        if matches.len() >= eff_limit {
            truncated = true;
            break;
        }
        matches.push(SessionGrepMatch {
            path: clean_path,
            line: lineno,
            text: truncate_grep_text(text, MAX_GREP_LINE_BYTES),
        });
    }
    (matches, truncated)
}

async fn run_capped_search_cmd(
    mut cmd: tokio::process::Command,
    max_bytes: u64,
    max_lines: Option<usize>,
) -> Result<(Option<i32>, String, String), ApiError> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| ApiError::internal(format!("spawn search command: {e}")))?;

    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| ApiError::internal("missing stdout pipe"))?;
    let mut stderr = child
        .stderr
        .take()
        .ok_or_else(|| ApiError::internal("missing stderr pipe"))?;

    let err_task = tokio::spawn(async move {
        let mut eb = Vec::new();
        let res = (&mut stderr).take(8 * 1024).read_to_end(&mut eb).await;
        res.map(|_| eb)
    });

    let mut out_buf = Vec::with_capacity(32 * 1024);
    let mut tmp = [0u8; 8 * 1024];
    let mut line_count = 0usize;
    let mut hit_cap = false;
    loop {
        let n = match stdout.read(&mut tmp).await {
            Ok(n) => n,
            Err(_) => {
                let _ = child.kill().await;
                let _ = err_task.await;
                return Err(ApiError::internal("failed reading search output"));
            }
        };
        if n == 0 {
            break;
        }
        let prev_len = out_buf.len();
        out_buf.extend_from_slice(&tmp[..n]);
        if let Some(ml) = max_lines {
            for (i, &b) in tmp[..n].iter().enumerate() {
                if b == b'\n' {
                    line_count += 1;
                    if line_count >= ml {
                        out_buf.truncate(prev_len + i + 1);
                        hit_cap = true;
                        break;
                    }
                }
            }
            if hit_cap {
                break;
            }
        }
        if out_buf.len() as u64 >= max_bytes {
            out_buf.truncate(max_bytes as usize);
            hit_cap = true;
            break;
        }
    }
    drop(stdout);

    let code = if hit_cap {
        let _ = child.kill().await;
        let _ = child.wait().await;
        Some(0)
    } else {
        child
            .wait()
            .await
            .map_err(|e| ApiError::internal(format!("wait search command: {e}")))?
            .code()
    };
    let err_buf = match err_task.await {
        Ok(Ok(eb)) => eb,
        _ => {
            return Err(ApiError::internal("failed reading search output"));
        }
    };
    Ok((
        code,
        String::from_utf8_lossy(&out_buf).into_owned(),
        String::from_utf8_lossy(&err_buf).trim().to_string(),
    ))
}

fn grep_local_walk_literal(
    root: &Path,
    pattern: &str,
    path_prefix: Option<&str>,
    limit: usize,
) -> (Vec<SessionGrepMatch>, bool) {
    let eff_limit = limit.clamp(1, MAX_WORKSPACE_FILES_LIMIT);
    let deadline = Instant::now() + Duration::from_millis(3_500);
    let ws = match path_prefix {
        Some(p) => {
            let cand = root.join(p);
            if cand.is_file() {
                if let Some(clean) = sanitize_relative_file_path(p) {
                    build_indexed_workspace_from_paths([clean], MAX_INDEXED_PATHS, "walk")
                } else {
                    IndexedWorkspace {
                        entries: Vec::new(),
                        truncated: false,
                        source: "walk".to_string(),
                    }
                }
            } else if cand.is_dir() {
                let inner =
                    shallow_walk_workspace(&cand, MAX_WALK_DEPTH, MAX_INDEXED_PATHS, deadline);
                let paths: Vec<String> = inner
                    .entries
                    .into_iter()
                    .map(|e| format!("{p}/{}", e.path))
                    .collect();
                build_indexed_workspace_from_paths(paths, MAX_INDEXED_PATHS, "walk")
            } else {
                IndexedWorkspace {
                    entries: Vec::new(),
                    truncated: false,
                    source: "walk".to_string(),
                }
            }
        }
        None => shallow_walk_workspace(root, MAX_WALK_DEPTH, MAX_INDEXED_PATHS, deadline),
    };

    let mut matches = Vec::new();
    let mut truncated = false;
    let Ok(canon_root) = fs::canonicalize(root) else {
        return (matches, false);
    };

    for entry in ws.entries {
        if Instant::now() >= deadline {
            truncated = true;
            break;
        }
        let full = canon_root.join(&entry.path);
        let Ok(canon_file) = fs::canonicalize(&full) else {
            continue;
        };
        if !canon_file.starts_with(&canon_root)
            || super::local_files::is_sensitive_path(&canon_file)
        {
            continue;
        }
        let Ok((mut file, meta)) = super::local_files::open_regular_file_nofollow(&canon_file)
        else {
            continue;
        };
        if meta.len() > MAX_LOCAL_GREP_FILE_BYTES {
            continue;
        }
        let mut buf = Vec::new();
        if file.read_to_end(&mut buf).is_err() || buf.contains(&0) {
            continue;
        }
        let Ok(text) = std::str::from_utf8(&buf) else {
            continue;
        };
        for (idx, line) in text.lines().enumerate() {
            if line.contains(pattern) {
                if matches.len() >= eff_limit {
                    truncated = true;
                    return (matches, truncated);
                }
                matches.push(SessionGrepMatch {
                    path: entry.path.clone(),
                    line: idx + 1,
                    text: truncate_grep_text(line, MAX_GREP_LINE_BYTES),
                });
            }
        }
    }
    (matches, truncated)
}

async fn grep_local_workspace(
    root: &str,
    pattern: &str,
    regex: bool,
    path_prefix: Option<&str>,
    limit: usize,
) -> Result<(Vec<SessionGrepMatch>, bool), ApiError> {
    let eff_limit = limit.clamp(1, MAX_WORKSPACE_FILES_LIMIT);
    let root_path = Path::new(root);
    if !root_path.is_dir() {
        return Ok((Vec::new(), false));
    }
    if let Some(p) = path_prefix {
        let target = root_path.join(p);
        if !target.exists() {
            return Ok((Vec::new(), false));
        }
    }

    let is_git = tokio::time::timeout(Duration::from_secs(2), async {
        let out = tokio::process::Command::new("git")
            .env("GIT_TERMINAL_PROMPT", "0")
            .args([
                "-c",
                "core.fsmonitor=false",
                "--no-optional-locks",
                "-C",
                root,
                "rev-parse",
                "--is-inside-work-tree",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .output()
            .await
            .ok()?;
        Some(out.status.success())
    })
    .await
    .ok()
    .flatten()
    .unwrap_or(false);

    if is_git {
        let mut cmd = tokio::process::Command::new("git");
        cmd.env("GIT_TERMINAL_PROMPT", "0").args([
            "-c",
            "core.fsmonitor=false",
            "--no-optional-locks",
            "-c",
            "core.quotePath=false",
            "-C",
            root,
            "grep",
            "-n",
            "-I",
            "--no-color",
        ]);
        if regex {
            cmd.arg("-E");
        } else {
            cmd.arg("-F");
        }
        cmd.arg("-e").arg(pattern).arg("--");
        cmd.arg(path_prefix.unwrap_or("."));
        let (code, stdout, stderr) = tokio::time::timeout(
            INNER_EXEC_TIMEOUT,
            run_capped_search_cmd(
                cmd,
                MAX_LISTING_STDOUT_BYTES,
                Some(eff_limit.saturating_add(1)),
            ),
        )
        .await
        .map_err(|_| ApiError::new(ErrorCode::Unavailable, "workspace git grep timed out"))??;

        return match code {
            Some(0) => Ok(parse_grep_lines(&stdout, eff_limit, None)),
            Some(1) => Ok((Vec::new(), false)),
            _ => Err(ApiError::bad_request(if stderr.is_empty() {
                "git grep failed".to_string()
            } else {
                format!("git grep failed: {stderr}")
            })),
        };
    }

    // Non-git directory: try `rg` first (`--no-follow` + `-e <pattern> -- <path>`).
    let mut rg_cmd = tokio::process::Command::new("rg");
    rg_cmd.current_dir(root).args([
        "--no-heading",
        "--with-filename",
        "--line-number",
        "--color=never",
        "--no-follow",
    ]);
    if !regex {
        rg_cmd.arg("-F");
    }
    for dir in SKIPPED_DIR_NAMES {
        rg_cmd.arg("--glob").arg(format!("!{dir}"));
    }
    rg_cmd.arg("-e").arg(pattern).arg("--");
    rg_cmd.arg(path_prefix.unwrap_or("."));

    if let Ok(res) = tokio::time::timeout(
        INNER_EXEC_TIMEOUT,
        run_capped_search_cmd(
            rg_cmd,
            MAX_LISTING_STDOUT_BYTES,
            Some(eff_limit.saturating_add(1)),
        ),
    )
    .await
    {
        match res {
            Ok((Some(0), stdout, _)) => return Ok(parse_grep_lines(&stdout, eff_limit, None)),
            Ok((Some(1), _, _)) => return Ok((Vec::new(), false)),
            Ok((_, _, stderr)) => {
                return Err(ApiError::bad_request(if stderr.is_empty() {
                    "grep failed".to_string()
                } else {
                    format!("grep failed: {stderr}")
                }));
            }
            Err(_) => {
                // `rg` not installed; fall through to safe walk/grep fallback.
            }
        }
    }

    if !regex {
        let root_owned = PathBuf::from(root);
        let pat_owned = pattern.to_string();
        let pref_owned = path_prefix.map(str::to_string);
        return tokio::task::spawn_blocking(move || {
            grep_local_walk_literal(&root_owned, &pat_owned, pref_owned.as_deref(), eff_limit)
        })
        .await
        .map_err(|e| ApiError::internal(format!("local grep join: {e}")));
    }

    // Regex fallback via `find -type f -exec grep -HnIE -e <pattern> {} +` (never follows symlinks).
    let target_arg = path_prefix.unwrap_or(".");
    let mut find_cmd = tokio::process::Command::new("find");
    find_cmd
        .current_dir(root)
        .arg(target_arg)
        .arg("-maxdepth")
        .arg(MAX_WALK_DEPTH.to_string())
        .args([
            "(",
            "-name",
            ".git",
            "-o",
            "-name",
            "node_modules",
            "-o",
            "-name",
            "target",
            "-o",
            "-name",
            ".venv",
            "-o",
            "-name",
            "venv",
            "-o",
            "-name",
            "__pycache__",
            "-o",
            "-name",
            "dist",
            "-o",
            "-name",
            "build",
            ")",
            "-prune",
            "-o",
            "-type",
            "f",
            "-exec",
            "grep",
            "-HnIE",
            "-e",
            pattern,
            "{}",
            "+",
        ]);
    let (code, stdout, stderr) = tokio::time::timeout(
        INNER_EXEC_TIMEOUT,
        run_capped_search_cmd(
            find_cmd,
            MAX_LISTING_STDOUT_BYTES,
            Some(eff_limit.saturating_add(1)),
        ),
    )
    .await
    .map_err(|_| ApiError::new(ErrorCode::Unavailable, "workspace grep timed out"))??;
    match code {
        Some(0) | Some(1) => Ok(parse_grep_lines(&stdout, eff_limit, None)),
        _ => Err(ApiError::bad_request(if stderr.is_empty() {
            "grep failed".to_string()
        } else {
            format!("grep failed: {stderr}")
        })),
    }
}

pub(crate) fn build_remote_files_script(root: &str, cap: usize) -> String {
    build_remote_files_script_with_prefix(root, None, cap)
}

pub(crate) fn build_remote_files_script_with_prefix(
    root: &str,
    path_prefix: Option<&str>,
    cap: usize,
) -> String {
    let quoted_root = ssh_universal_quote(root);
    let quoted_prefix = ssh_universal_quote(path_prefix.unwrap_or(""));
    let line_cap = cap.saturating_add(1);
    format!(
        concat!(
            "{bootstrap}\n",
            "GIT_TERMINAL_PROMPT=0; export GIT_TERMINAL_PROMPT\n",
            "ROOT={quoted_root}\n",
            "PREF={quoted_prefix}\n",
            "if [ ! -d \"$ROOT\" ]; then\n",
            "  printf '__SF_SRC__:none\\n'\n",
            "  exit 0\n",
            "fi\n",
            "cd \"$ROOT\" || exit 0\n",
            "if command -v git >/dev/null 2>&1 && git -c core.fsmonitor=false --no-optional-locks rev-parse --is-inside-work-tree >/dev/null 2>&1; then\n",
            "  printf '__SF_SRC__:remote_git\\n'\n",
            "  if [ -n \"$PREF\" ]; then\n",
            "    git -c core.fsmonitor=false --no-optional-locks -c core.quotePath=false ls-files -co --exclude-standard -- \"$PREF\" 2>/dev/null | head -n {line_cap}\n",
            "  else\n",
            "    git -c core.fsmonitor=false --no-optional-locks -c core.quotePath=false ls-files -co --exclude-standard 2>/dev/null | head -n {line_cap}\n",
            "  fi\n",
            "else\n",
            "  printf '__SF_SRC__:remote_walk\\n'\n",
            "  TARGET=\".\"\n",
            "  if [ -n \"$PREF\" ]; then\n",
            "    if [ ! -e \"$PREF\" ]; then exit 0; fi\n",
            "    TARGET=\"$PREF\"\n",
            "  fi\n",
            "  find \"$TARGET\" -maxdepth {depth} \\\n",
            "    \\( -name .git -o -name node_modules -o -name target -o -name .venv -o -name venv -o -name __pycache__ -o -name dist -o -name build -o -name .next -o -name .turbo -o -name .cache -o -name .idea -o -name vendor -o -name coverage \\) -prune \\\n",
            "    -o -type f -print 2>/dev/null | sed 's|^\\./||' | head -n {line_cap}\n",
            "fi\n",
        ),
        bootstrap = REMOTE_SHELL_ENV_BOOTSTRAP,
        quoted_root = quoted_root,
        quoted_prefix = quoted_prefix,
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

pub(crate) fn build_remote_grep_script(
    root: &str,
    pattern: &str,
    regex: bool,
    path_prefix: Option<&str>,
    limit: usize,
    deny_home_root: bool,
) -> String {
    let quoted_root = ssh_universal_quote(root);
    let quoted_pat = ssh_universal_quote(pattern);
    let quoted_target = ssh_universal_quote(path_prefix.unwrap_or("."));
    let line_cap = limit.clamp(1, MAX_WORKSPACE_FILES_LIMIT).saturating_add(1);
    let git_fixed = if regex { " -E" } else { " -F" };
    let rg_fixed = if regex { "" } else { " -F" };
    let grep_mode = if regex { "-HnIE" } else { "-HnIF" };
    let home_guard = if deny_home_root { "1" } else { "0" };
    format!(
        concat!(
            "{bootstrap}\n",
            "GIT_TERMINAL_PROMPT=0; export GIT_TERMINAL_PROMPT\n",
            "ROOT={quoted_root}\n",
            "PAT={quoted_pat}\n",
            "TARGET={quoted_target}\n",
            "if [ ! -d \"$ROOT\" ]; then\n",
            "  printf '__SF_GREP_NONE__\\n'\n",
            "  exit 0\n",
            "fi\n",
            "if [ \"{home_guard}\" = \"1\" ] && [ -n \"${{HOME:-}}\" ]; then\n",
            "  _cr=$(cd -P -- \"$ROOT\" 2>/dev/null && pwd -P)\n",
            "  _ch=$(cd -P -- \"$HOME\" 2>/dev/null && pwd -P)\n",
            "  if [ -n \"$_cr\" ] && [ \"$_cr\" = \"$_ch\" ]; then\n",
            "    printf '__SF_ERR__:gate_rejected:refusing workspace-wide grep in home directory without a git repository; specify path_prefix\\n'\n",
            "    exit 0\n",
            "  fi\n",
            "fi\n",
            "cd \"$ROOT\" || exit 0\n",
            "if [ ! -e \"$TARGET\" ]; then\n",
            "  printf '__SF_GREP_OK__\\n'\n",
            "  exit 0\n",
            "fi\n",
            "ERRF=$(mktemp \"${{TMPDIR:-/tmp}}/sf-grep-err.XXXXXX\" 2>/dev/null || printf '/tmp/sf-grep-err.$$')\n",
            "if command -v git >/dev/null 2>&1 && git -c core.fsmonitor=false --no-optional-locks rev-parse --is-inside-work-tree >/dev/null 2>&1; then\n",
            "  printf '__SF_GREP_OK__\\n'\n",
            "  git -c core.fsmonitor=false --no-optional-locks -c core.quotePath=false grep -n -I --no-color{git_fixed} -e \"$PAT\" -- \"$TARGET\" 2>\"$ERRF\" | head -n {line_cap}\n",
            "elif command -v rg >/dev/null 2>&1; then\n",
            "  printf '__SF_GREP_OK__\\n'\n",
            "  rg --no-heading --with-filename --line-number --color=never --no-follow{rg_fixed} --glob '!.git' --glob '!node_modules' --glob '!target' --glob '!.venv' --glob '!venv' --glob '!__pycache__' --glob '!dist' --glob '!build' -e \"$PAT\" -- \"$TARGET\" 2>\"$ERRF\" | head -n {line_cap}\n",
            "else\n",
            "  printf '__SF_GREP_OK__\\n'\n",
            "  find \"$TARGET\" -maxdepth {depth} \\\n",
            "    \\( -name .git -o -name node_modules -o -name target -o -name .venv -o -name venv -o -name __pycache__ -o -name dist -o -name build -o -name .next -o -name .turbo -o -name .cache -o -name .idea -o -name vendor -o -name coverage \\) -prune \\\n",
            "    -o -type f -exec grep {grep_mode} -e \"$PAT\" {{}} + 2>\"$ERRF\" | sed 's|^\\./||' | head -n {line_cap}\n",
            "fi\n",
            "if [ -s \"$ERRF\" ]; then\n",
            "  _msg=$(head -n 1 \"$ERRF\" | tr '\\r\\n' '  ')\n",
            "  printf '__SF_GREP_WARN__:%s\\n' \"$_msg\"\n",
            "fi\n",
            "rm -f \"$ERRF\" 2>/dev/null || true\n",
        ),
        bootstrap = REMOTE_SHELL_ENV_BOOTSTRAP,
        quoted_root = quoted_root,
        quoted_pat = quoted_pat,
        quoted_target = quoted_target,
        home_guard = home_guard,
        git_fixed = git_fixed,
        rg_fixed = rg_fixed,
        grep_mode = grep_mode,
        line_cap = line_cap,
        depth = MAX_WALK_DEPTH,
    )
}

/// Parse stdout of `build_remote_grep_script`. Returns `(matches, truncated, is_none)`.
pub(crate) fn parse_remote_grep_output(
    stdout: &str,
    limit: usize,
) -> Result<(Vec<SessionGrepMatch>, bool, bool), ApiError> {
    let mut lines = stdout.lines();
    let first = lines.next().unwrap_or("").trim();
    if first == "__SF_GREP_NONE__" {
        return Ok((Vec::new(), false, true));
    }
    if let Some(rest) = first.strip_prefix("__SF_ERR__:") {
        let (code, msg) = rest.split_once(':').unwrap_or(("bad_request", rest));
        return Err(match code {
            "gate_rejected" => ApiError::new(ErrorCode::GateRejected, msg),
            "unavailable" => ApiError::new(ErrorCode::Unavailable, msg),
            _ => ApiError::bad_request(msg),
        });
    }
    let body_lines: Vec<&str> = if first == "__SF_GREP_OK__" {
        lines.collect()
    } else {
        std::iter::once(first).chain(lines).collect()
    };
    let mut warn: Option<&str> = None;
    let mut match_buf = String::new();
    for line in body_lines {
        if let Some(err) = line.strip_prefix("__SF_ERR__:") {
            let (code, msg) = err.split_once(':').unwrap_or(("bad_request", err));
            return Err(match code {
                "gate_rejected" => ApiError::new(ErrorCode::GateRejected, msg),
                "unavailable" => ApiError::new(ErrorCode::Unavailable, msg),
                _ => ApiError::bad_request(msg),
            });
        }
        if let Some(w) = line.strip_prefix("__SF_GREP_WARN__:") {
            warn = Some(w.trim());
            continue;
        }
        match_buf.push_str(line);
        match_buf.push('\n');
    }
    let (matches, truncated) = parse_grep_lines(&match_buf, limit, None);
    if matches.is_empty() {
        if let Some(w) = warn.filter(|s| !s.is_empty()) {
            return Err(ApiError::bad_request(format!("grep failed: {w}")));
        }
    }
    Ok((matches, truncated, false))
}

pub(crate) fn resolve_session_workspace_root(session: &SessionRecord) -> Option<String> {
    session
        .git_root
        .as_deref()
        .and_then(validate_workspace_root)
        .or_else(|| session.cwd.as_deref().and_then(validate_workspace_root))
}

fn empty_files_response(
    sid: &SessionId,
    host_id: String,
    is_remote: bool,
    query: String,
    grep: Option<String>,
) -> SessionFilesResponse {
    SessionFilesResponse {
        session_id: sid.clone(),
        host_id,
        is_remote,
        root: None,
        query,
        grep,
        total_indexed: 0,
        truncated: false,
        source: "none".to_string(),
        items: Vec::new(),
        matches: Vec::new(),
    }
}

fn filter_entries_by_prefix(entries: &[IndexedFileEntry], prefix: &str) -> Vec<IndexedFileEntry> {
    let sub_prefix = format!("{prefix}/");
    entries
        .iter()
        .filter(|e| e.path == prefix || e.path.starts_with(&sub_prefix))
        .cloned()
        .collect()
}

impl Core {
    /// List and rank workspace files for `@file` autocomplete (`GET /api/sessions/{id}/files`).
    pub async fn session_workspace_files(
        &self,
        sid: &SessionId,
        raw_query: &str,
        limit: usize,
    ) -> Result<WorkspaceFilesResponse, ApiError> {
        let opt_limit = (limit > 0).then_some(limit);
        self.session_files_with_cache(
            sid,
            Some(raw_query),
            None,
            false,
            None,
            opt_limit,
            global_workspace_files_cache(),
        )
        .await
    }

    /// Search or list workspace files for `DaemonCommand::SessionFiles` & `GET /api/sessions/{id}/files`.
    pub async fn session_files(
        &self,
        sid: &SessionId,
        query: Option<&str>,
        grep: Option<&str>,
        regex: bool,
        path_prefix: Option<&str>,
        limit: Option<usize>,
    ) -> Result<SessionFilesResponse, ApiError> {
        self.session_files_with_cache(
            sid,
            query,
            grep,
            regex,
            path_prefix,
            limit,
            global_workspace_files_cache(),
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn session_files_with_cache(
        &self,
        sid: &SessionId,
        raw_query: Option<&str>,
        raw_grep: Option<&str>,
        regex: bool,
        raw_path_prefix: Option<&str>,
        limit: Option<usize>,
        cache: &'static Mutex<WorkspaceFilesCache>,
    ) -> Result<SessionFilesResponse, ApiError> {
        let session = {
            let st = lock(&self.inner.state);
            st.sessions
                .get(sid)
                .cloned()
                .ok_or_else(|| ApiError::not_found(format!("session {sid}")))?
        };

        let host_id = session.effective_host_id().to_string();
        let is_remote = !session.is_local_host();
        let clean_query = normalize_file_query(raw_query.unwrap_or(""));
        let clean_grep = match raw_grep {
            Some(g) => validate_grep_pattern(g)?,
            None => None,
        };
        let clean_prefix = match raw_path_prefix {
            Some(p) => validate_workspace_path_prefix(p)?,
            None => None,
        };
        let eff_limit = limit
            .unwrap_or(DEFAULT_WORKSPACE_FILES_LIMIT)
            .clamp(1, MAX_WORKSPACE_FILES_LIMIT);

        let Some(root) = resolve_session_workspace_root(&session) else {
            return Ok(empty_files_response(
                sid,
                host_id,
                is_remote,
                clean_query,
                clean_grep,
            ));
        };

        // Grep mode: never cached, enforces home-dir fallback guard & `-e <pattern> -- <path>`.
        if let Some(ref pattern) = clean_grep {
            if is_remote {
                let hid = HostId::new(&host_id);
                let provider =
                    self.inner.remote_nodes.get(&hid).cloned().ok_or_else(|| {
                        ApiError::not_found(format!("unknown remote host {host_id}"))
                    })?;
                return provider
                    .session_files(
                        &session,
                        raw_query,
                        Some(pattern.as_str()),
                        regex,
                        clean_prefix.as_deref(),
                        eff_limit,
                    )
                    .await;
            }

            if session.git_root.is_none() && clean_prefix.is_none() {
                if let (Ok(canon_root), Some(home)) =
                    (fs::canonicalize(&root), std::env::var_os("HOME"))
                {
                    if let Ok(canon_home) = fs::canonicalize(home) {
                        if canon_root == canon_home {
                            return Err(ApiError::new(
                                ErrorCode::GateRejected,
                                "refusing workspace-wide grep in home directory without a git repository; specify path_prefix",
                            ));
                        }
                    }
                }
            }

            let (matches, truncated) =
                grep_local_workspace(&root, pattern, regex, clean_prefix.as_deref(), eff_limit)
                    .await?;

            return Ok(SessionFilesResponse {
                session_id: sid.clone(),
                host_id,
                is_remote: false,
                root: Some(root),
                query: String::new(),
                grep: Some(pattern.clone()),
                total_indexed: matches.len(),
                truncated,
                source: "grep".to_string(),
                items: Vec::new(),
                matches,
            });
        }

        // File-listing mode:
        // - For `Peer` hosts, delegate directly through `NodeProvider::session_files`.
        // - For `Ssh`/`Bridge` hosts, use TTL cache backed by `NodeProvider::run_shell_cmd`
        //   (or `NodeProvider::session_files` when a custom/mock provider doesn't expose shell).
        if is_remote {
            let hid = HostId::new(&host_id);
            let Some(provider) = self.inner.remote_nodes.get(&hid).cloned() else {
                return Ok(empty_files_response(sid, host_id, true, clean_query, None));
            };

            if provider.kind() == HostKind::Peer {
                return provider
                    .session_files(
                        &session,
                        Some(clean_query.as_str()),
                        None,
                        false,
                        clean_prefix.as_deref(),
                        eff_limit,
                    )
                    .await;
            }

            let core_id = Arc::as_ptr(&self.inner) as usize;
            let cache_key = RootCacheKey {
                core_id,
                host_id: host_id.clone(),
                root: root.clone(),
            };
            let now_ms = id::now_ms();
            let cached = lock(cache)
                .get_fresh(&cache_key, now_ms)
                .filter(|hit| clean_prefix.is_none() || !hit.truncated);
            if clean_prefix.is_some() && cached.is_none() {
                return provider
                    .session_files(
                        &session,
                        Some(clean_query.as_str()),
                        None,
                        false,
                        clean_prefix.as_deref(),
                        eff_limit,
                    )
                    .await;
            }
            let indexed = if let Some(hit) = cached {
                hit
            } else {
                let mut wait_rx = None;
                let mut lead_tx = None;
                {
                    let mut c = lock(cache);
                    if let Some(hit) = c.get_fresh(&cache_key, id::now_ms()) {
                        return Ok(SessionFilesResponse {
                            session_id: sid.clone(),
                            host_id,
                            is_remote: true,
                            root: Some(root),
                            query: clean_query.clone(),
                            grep: None,
                            total_indexed: hit.entries.len(),
                            truncated: hit.truncated,
                            source: hit.source.clone(),
                            items: rank_workspace_files(&hit.entries, &clean_query, eff_limit),
                            matches: Vec::new(),
                        });
                    } else if let Some(rx) = c.in_flight.get(&cache_key).cloned() {
                        wait_rx = Some(rx);
                    } else {
                        let (tx, rx) = tokio::sync::watch::channel(None);
                        c.in_flight.insert(cache_key.clone(), rx);
                        lead_tx = Some(tx);
                    }
                }
                if let Some(mut rx) = wait_rx {
                    let waited = rx
                        .wait_for(|v| v.is_some())
                        .await
                        .ok()
                        .and_then(|v| v.clone());
                    if let Some(hit) = waited {
                        hit
                    } else {
                        Arc::new(IndexedWorkspace {
                            entries: Vec::new(),
                            truncated: false,
                            source: "none".to_string(),
                        })
                    }
                } else {
                    let tx = lead_tx.expect("lead_tx set");
                    struct InFlightGuard {
                        cache: &'static Mutex<WorkspaceFilesCache>,
                        key: RootCacheKey,
                        done: bool,
                    }
                    impl Drop for InFlightGuard {
                        fn drop(&mut self) {
                            if !self.done {
                                lock(self.cache).in_flight.remove(&self.key);
                            }
                        }
                    }
                    let mut guard = InFlightGuard {
                        cache,
                        key: cache_key.clone(),
                        done: false,
                    };
                    let script = build_remote_files_script(&root, MAX_INDEXED_PATHS);
                    let built = match tokio::time::timeout(
                        OUTER_EXEC_TIMEOUT,
                        provider.run_shell_cmd(&script, INNER_EXEC_TIMEOUT, false),
                    )
                    .await
                    {
                        Ok(Ok(Some(out))) => {
                            if !out.success() && out.stdout.is_empty() {
                                IndexedWorkspace {
                                    entries: Vec::new(),
                                    truncated: false,
                                    source: "none".to_string(),
                                }
                            } else {
                                let stdout_capped = &out.stdout
                                    [..out.stdout.len().min(MAX_LISTING_STDOUT_BYTES as usize)];
                                let text = String::from_utf8_lossy(stdout_capped);
                                parse_remote_files_output(&text, MAX_INDEXED_PATHS)
                            }
                        }
                        Ok(Ok(None)) => {
                            drop(guard);
                            let _ = tx.send(None);
                            // Mock / non-shell provider: delegate directly to `NodeProvider::session_files`.
                            return provider
                                .session_files(
                                    &session,
                                    Some(clean_query.as_str()),
                                    None,
                                    false,
                                    None,
                                    eff_limit,
                                )
                                .await;
                        }
                        _ => IndexedWorkspace {
                            entries: Vec::new(),
                            truncated: false,
                            source: "none".to_string(),
                        },
                    };
                    let arc = Arc::new(built);
                    {
                        let mut c = lock(cache);
                        c.in_flight.remove(&cache_key);
                        if arc.source != "none" {
                            c.insert(cache_key.clone(), Arc::clone(&arc), id::now_ms());
                        }
                    }
                    guard.done = true;
                    let _ = tx.send(Some(Arc::clone(&arc)));
                    arc
                }
            };

            let items = match clean_prefix.as_deref() {
                Some(prefix) => {
                    let filtered = filter_entries_by_prefix(&indexed.entries, prefix);
                    rank_workspace_files(&filtered, &clean_query, eff_limit)
                }
                None => rank_workspace_files(&indexed.entries, &clean_query, eff_limit),
            };
            return Ok(SessionFilesResponse {
                session_id: sid.clone(),
                host_id,
                is_remote: true,
                root: Some(root),
                query: clean_query,
                grep: None,
                total_indexed: indexed.entries.len(),
                truncated: indexed.truncated,
                source: indexed.source.clone(),
                items,
                matches: Vec::new(),
            });
        }

        // Local file listing: reuse non-truncated TTL root cache even when `path_prefix` is Some,
        // and coalesce concurrent cold index builds via Singleflight.
        let core_id = Arc::as_ptr(&self.inner) as usize;
        let cache_key = RootCacheKey {
            core_id,
            host_id: host_id.clone(),
            root: root.clone(),
        };
        let now_ms = id::now_ms();
        let cached = lock(cache)
            .get_fresh(&cache_key, now_ms)
            .filter(|hit| clean_prefix.is_none() || !hit.truncated);
        let indexed = if let Some(hit) = cached {
            hit
        } else if clean_prefix.is_some() {
            let built = tokio::time::timeout(
                OUTER_EXEC_TIMEOUT,
                index_local_workspace(root.clone(), clean_prefix.clone()),
            )
            .await
            .unwrap_or_else(|_| IndexedWorkspace {
                entries: Vec::new(),
                truncated: false,
                source: "none".to_string(),
            });
            Arc::new(built)
        } else {
            let mut wait_rx = None;
            let mut lead_tx = None;
            {
                let mut c = lock(cache);
                if let Some(hit) = c.get_fresh(&cache_key, id::now_ms()) {
                    let items = rank_workspace_files(&hit.entries, &clean_query, eff_limit);
                    return Ok(SessionFilesResponse {
                        session_id: sid.clone(),
                        host_id,
                        is_remote: false,
                        root: Some(root),
                        query: clean_query,
                        grep: None,
                        total_indexed: hit.entries.len(),
                        truncated: hit.truncated,
                        source: hit.source.clone(),
                        items,
                        matches: Vec::new(),
                    });
                } else if let Some(rx) = c.in_flight.get(&cache_key).cloned() {
                    wait_rx = Some(rx);
                } else {
                    let (tx, rx) = tokio::sync::watch::channel(None);
                    c.in_flight.insert(cache_key.clone(), rx);
                    lead_tx = Some(tx);
                }
            }
            if let Some(mut rx) = wait_rx {
                rx.wait_for(|v| v.is_some())
                    .await
                    .ok()
                    .and_then(|v| v.clone())
                    .unwrap_or_else(|| {
                        Arc::new(IndexedWorkspace {
                            entries: Vec::new(),
                            truncated: false,
                            source: "none".to_string(),
                        })
                    })
            } else {
                let tx = lead_tx.expect("lead_tx set");
                struct InFlightGuard {
                    cache: &'static Mutex<WorkspaceFilesCache>,
                    key: RootCacheKey,
                    done: bool,
                }
                impl Drop for InFlightGuard {
                    fn drop(&mut self) {
                        if !self.done {
                            lock(self.cache).in_flight.remove(&self.key);
                        }
                    }
                }
                let mut guard = InFlightGuard {
                    cache,
                    key: cache_key.clone(),
                    done: false,
                };
                let built = tokio::time::timeout(
                    OUTER_EXEC_TIMEOUT,
                    index_local_workspace(root.clone(), None),
                )
                .await
                .unwrap_or_else(|_| IndexedWorkspace {
                    entries: Vec::new(),
                    truncated: false,
                    source: "none".to_string(),
                });
                let arc = Arc::new(built);
                {
                    let mut c = lock(cache);
                    c.in_flight.remove(&cache_key);
                    if arc.source != "none" {
                        c.insert(cache_key.clone(), Arc::clone(&arc), id::now_ms());
                    }
                }
                guard.done = true;
                let _ = tx.send(Some(Arc::clone(&arc)));
                arc
            }
        };

        let items = match clean_prefix.as_deref() {
            Some(prefix) => {
                let filtered = filter_entries_by_prefix(&indexed.entries, prefix);
                rank_workspace_files(&filtered, &clean_query, eff_limit)
            }
            None => rank_workspace_files(&indexed.entries, &clean_query, eff_limit),
        };
        Ok(SessionFilesResponse {
            session_id: sid.clone(),
            host_id,
            is_remote: false,
            root: Some(root),
            query: clean_query,
            grep: None,
            total_indexed: indexed.entries.len(),
            truncated: indexed.truncated,
            source: indexed.source.clone(),
            items,
            matches: Vec::new(),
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
            service_tier: None,
            agy_orchestrator: None,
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

        // Grep mode: literal fixed-string, option-injection immunity (`-O=...`), path_prefix, regex.
        if git_ok {
            fs::write(
                git_dir.join("src/lib.rs"),
                "pub fn foo(x: i32) -> i32 { x + 1 }\n// literal -O=echo_pwn\n",
            )
            .unwrap();
            let _ = Command::new("git")
                .args([
                    "-C",
                    git_dir.to_str().unwrap(),
                    "add",
                    "Cargo.toml",
                    "src/lib.rs",
                ])
                .status();

            let lit = core
                .session_files(
                    &SessionId::new("s-git"),
                    None,
                    Some("fn foo("),
                    false,
                    Some("src"),
                    Some(20),
                )
                .await
                .unwrap();
            assert_eq!(lit.source, "grep");
            assert_eq!(lit.matches.len(), 1);
            assert_eq!(lit.matches[0].path, "src/lib.rs");
            assert_eq!(lit.matches[0].line, 1);

            // Option injection attempt is treated strictly as literal pattern via `-e`.
            let inj = core
                .session_files(
                    &SessionId::new("s-git"),
                    None,
                    Some("-O=echo_pwn"),
                    false,
                    None,
                    Some(20),
                )
                .await
                .unwrap();
            assert_eq!(inj.matches.len(), 1);
            assert_eq!(inj.matches[0].line, 2);

            // Regex mode.
            let rx = core
                .session_files(
                    &SessionId::new("s-git"),
                    None,
                    Some("fn foo\\([a-z]:"),
                    true,
                    None,
                    Some(20),
                )
                .await
                .unwrap();
            assert_eq!(rx.matches.len(), 1);
        }

        // Non-git literal grep fallback (`app.js`).
        let walk_grep = core
            .session_files(
                &SessionId::new("s-walk"),
                None,
                Some("console.log("),
                false,
                Some("web/js"),
                Some(20),
            )
            .await
            .unwrap();
        assert_eq!(walk_grep.source, "grep");
        assert_eq!(walk_grep.matches.len(), 1);
        assert_eq!(walk_grep.matches[0].path, "web/js/app.js");

        // Sensitive path_prefix rejected with GateRejected.
        let sens_err = core
            .session_files(
                &SessionId::new("s-walk"),
                None,
                Some("key"),
                false,
                Some(".ssh"),
                Some(20),
            )
            .await
            .unwrap_err();
        assert_eq!(sens_err.code, ErrorCode::GateRejected);

        // Home-dir fallback trap: workspace-wide grep rejected when cwd == $HOME & git_root == None.
        if let Some(home) = std::env::var_os("HOME") {
            let home_str = home.to_string_lossy().into_owned();
            if Path::new(&home_str).is_dir() {
                {
                    let mut st = lock(&core.inner.state);
                    st.sessions.insert(
                        SessionId::new("s-home"),
                        dummy_session("s-home", Some(&home_str), None),
                    );
                }
                let home_err = core
                    .session_files(
                        &SessionId::new("s-home"),
                        None,
                        Some("anything"),
                        false,
                        None,
                        Some(10),
                    )
                    .await
                    .unwrap_err();
                assert_eq!(home_err.code, ErrorCode::GateRejected);
            }
        }

        // Remote grep script embeds `-e` before `--`, `-c core.fsmonitor=false`, and parses cleanly.
        let rscript =
            build_remote_grep_script("/srv/repo", "-O=pwn", false, Some("src"), 20, false);
        assert!(rscript.contains("core.fsmonitor=false"));
        assert!(rscript.contains("-e \"$PAT\" -- \"$TARGET\""));
        let (rmatches, rtrunc, is_none) =
            parse_remote_grep_output("__SF_GREP_OK__\nsrc/main.rs:12:fn main()\n../bad:1:x\n", 10)
                .unwrap();
        assert!(!is_none);
        assert!(!rtrunc);
        assert_eq!(rmatches.len(), 1);
        assert_eq!(rmatches[0].path, "src/main.rs");

        let _ = fs::remove_dir_all(&base);
    }
}
