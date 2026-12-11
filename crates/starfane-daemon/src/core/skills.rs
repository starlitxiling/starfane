//! Cross-host Skills asset inventory, diff preview, safe backup-before-overwrite sync,
//! and user-selectable sync policy (`manual` on-demand vs opt-in `auto` periodic sync).

use super::git_diff::build_remote_exec_for_host;
use super::{lock, Core};
use crate::store::write_private;
use serde::{Deserialize, Serialize};
use starfane_proto::{id, ApiError, ErrorCode, HostSkillsSummary, HostStatus, LOCAL_HOST_ID};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant, UNIX_EPOCH};

const SKILLS_INVENTORY_TTL: Duration = Duration::from_secs(60);
const SKILL_REMOTE_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_SKILL_FILES: usize = 128;
const MAX_SKILL_TOTAL_BYTES: usize = 2 * 1024 * 1024;
const MAX_DIFF_TEXT_BYTES: usize = 64 * 1024;
const MAX_DIFF_PREVIEW_LINES: usize = 240;

pub(crate) const SKILL_ROOT_SPECS: &[(&str, &str)] = &[
    ("agents", ".agents/skills"),
    ("claude", ".claude/skills"),
    ("codex", ".codex/skills"),
    ("agy", ".gemini/antigravity/skills"),
    ("agy", ".gemini/antigravity-cli/skills"),
    ("agy", ".gemini/config/skills"),
];

pub fn resolve_target_root_rel(
    raw: Option<&str>,
) -> Result<(&'static str, &'static str), ApiError> {
    match raw
        .map(str::trim)
        .unwrap_or("agents")
        .to_ascii_lowercase()
        .as_str()
    {
        "" | "agents" => Ok(("agents", ".agents/skills")),
        "claude" => Ok(("claude", ".claude/skills")),
        "codex" => Ok(("codex", ".codex/skills")),
        "agy" => Ok(("agy", ".gemini/antigravity-cli/skills")),
        other => Err(ApiError::bad_request(format!(
            "unsupported target_root {other:?}; expected agents, claude, codex, or agy"
        ))),
    }
}

pub fn validate_skill_name(raw: &str) -> Result<&str, ApiError> {
    let s = raw.trim();
    if s.is_empty()
        || s.len() > 128
        || s.starts_with('.')
        || s.contains("..")
        || !s
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        return Err(ApiError::bad_request(format!(
            "invalid skill name {raw:?}; expected ASCII [A-Za-z0-9._-] without leading dot"
        )));
    }
    Ok(s)
}

fn validate_rel_file_path(raw: &str) -> Result<PathBuf, ApiError> {
    let p = Path::new(raw);
    if p.is_absolute() || raw.is_empty() || raw.contains('\0') {
        return Err(ApiError::bad_request(format!(
            "invalid relative file path {raw:?}"
        )));
    }
    let mut clean = PathBuf::new();
    for comp in p.components() {
        match comp {
            Component::Normal(seg) => {
                let s = seg.to_string_lossy();
                if s == ".git" || s == "node_modules" || s == "__pycache__" {
                    return Err(ApiError::bad_request(format!(
                        "disallowed path segment {s:?}"
                    )));
                }
                clean.push(seg);
            }
            _ => {
                return Err(ApiError::bad_request(format!(
                    "disallowed path component in {raw:?}"
                )));
            }
        }
    }
    if clean.as_os_str().is_empty() {
        return Err(ApiError::bad_request("empty relative file path"));
    }
    Ok(clean)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HostSkillInstance {
    pub host_id: String,
    pub name: String,
    pub description: String,
    pub content_hash: String,
    pub file_count: usize,
    pub total_bytes: u64,
    pub mtime_ms: u64,
    pub roots: Vec<String>,
    pub primary_path: String,
    pub is_symlink: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkillHostStatus {
    pub host_id: String,
    pub display_name: String,
    pub kind: String,
    pub online: bool,
    pub supported: bool,
    pub skill_count: usize,
    pub scanned_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkillMatrixRow {
    pub name: String,
    pub description: String,
    /// `"synced"` | `"diff"` | `"partial"` | `"single_host"`
    pub status: String,
    pub host_count: usize,
    pub instances: BTreeMap<String, HostSkillInstance>,
    pub auto_sync_enabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkillInventoryResponse {
    pub generated_ms: u64,
    pub hosts: Vec<SkillHostStatus>,
    pub skills: Vec<SkillMatrixRow>,
    pub policy: SkillSyncPolicy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkillSyncMode {
    #[default]
    Manual,
    Auto,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillAutoSyncRule {
    /// Specific skill name or `"*"` for all skills present on `source_host`.
    pub skill_name: String,
    pub source_host: String,
    pub target_hosts: Vec<String>,
    #[serde(default = "default_agents_root")]
    pub target_root: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

fn default_agents_root() -> String {
    "agents".to_string()
}

fn default_true() -> bool {
    true
}

fn default_interval_secs() -> u64 {
    300
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SkillSyncPolicy {
    pub mode: SkillSyncMode,
    #[serde(default = "default_interval_secs")]
    pub interval_secs: u64,
    #[serde(default)]
    pub rules: Vec<SkillAutoSyncRule>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_auto_sync_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_auto_sync_summary: Option<String>,
}

impl Default for SkillSyncPolicy {
    fn default() -> Self {
        Self {
            mode: SkillSyncMode::Manual,
            interval_secs: default_interval_secs(),
            rules: Vec::new(),
            last_auto_sync_ms: None,
            last_auto_sync_summary: None,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct SkillDiffRequest {
    pub skill_name: String,
    pub source_host: String,
    pub target_host: String,
    #[serde(default)]
    pub target_root: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SkillFileDiffItem {
    pub path: String,
    /// `"added"` | `"modified"` | `"deleted"` | `"unchanged"`
    pub status: String,
    pub source_bytes: Option<usize>,
    pub target_bytes: Option<usize>,
    pub binary: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diff_preview: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SkillDiffResponse {
    pub skill_name: String,
    pub source_host: String,
    pub target_host: String,
    pub target_root: String,
    pub identical: bool,
    pub target_exists: bool,
    pub source_mtime_ms: u64,
    pub target_mtime_ms: Option<u64>,
    pub target_is_newer: bool,
    pub added_count: usize,
    pub modified_count: usize,
    pub deleted_count: usize,
    pub unchanged_count: usize,
    pub files: Vec<SkillFileDiffItem>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SkillSyncRequest {
    pub skill_name: String,
    pub source_host: String,
    pub target_hosts: Vec<String>,
    #[serde(default)]
    pub target_root: Option<String>,
    #[serde(default)]
    pub dry_run: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct SkillSyncHostOutcome {
    pub host_id: String,
    pub ok: bool,
    pub files_written: usize,
    pub total_bytes: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backup_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SkillSyncResponse {
    pub skill_name: String,
    pub source_host: String,
    pub target_root: String,
    pub dry_run: bool,
    pub results: Vec<SkillSyncHostOutcome>,
}

#[derive(Debug, Clone)]
struct SkillFileBlob {
    rel_path: String,
    bytes: Vec<u8>,
    executable: bool,
    mtime_ms: u64,
}

#[derive(Debug, Clone)]
struct SkillBundle {
    files: BTreeMap<String, SkillFileBlob>,
    latest_mtime_ms: u64,
}

#[derive(Debug, Default)]
pub(crate) struct SkillsCache {
    pub hosts: HashMap<String, (Instant, SkillHostStatus, HashMap<String, HostSkillInstance>)>,
}

impl SkillsCache {
    pub fn summaries(&self) -> HashMap<String, HostSkillsSummary> {
        let mut out = HashMap::new();
        for (hid, (_, status, skills)) in &self.hosts {
            let mut names: Vec<String> = skills.keys().cloned().collect();
            names.sort();
            out.insert(
                hid.clone(),
                HostSkillsSummary {
                    count: names.len(),
                    names,
                    scanned_ms: status.scanned_ms,
                },
            );
        }
        out
    }
}

// ---------------------------------------------------------------------------
// Deterministic FNV-1a 64-bit hash + SKILL.md frontmatter parser
// ---------------------------------------------------------------------------

fn fnv1a_update(h: &mut u64, bytes: &[u8]) {
    for &b in bytes {
        *h ^= b as u64;
        *h = h.wrapping_mul(0x0000_0100_0000_01B3);
    }
}

fn extract_skill_description(skill_md: &str) -> String {
    let trimmed = skill_md.trim_start();
    if let Some(rest) = trimmed
        .strip_prefix("---\n")
        .or_else(|| trimmed.strip_prefix("---\r\n"))
    {
        if let Some(end_idx) = rest.find("\n---").or_else(|| rest.find("\r\n---")) {
            let fm = &rest[..end_idx];
            for line in fm.lines() {
                if let Some(v) = line.trim().strip_prefix("description:") {
                    let clean = v.trim().trim_matches('"').trim_matches('\'').trim();
                    if !clean.is_empty() && clean != "|" && clean != ">" {
                        return truncate_chars(clean, 220);
                    }
                }
            }
        }
    }
    for line in skill_md.lines() {
        let t = line.trim();
        if t.is_empty() || t == "---" || t.starts_with('#') {
            continue;
        }
        return truncate_chars(t, 220);
    }
    String::new()
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

fn mtime_ms_of(meta: &fs::Metadata) -> u64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn collect_skill_dir_files(
    skill_dir: &Path,
    prefix: &Path,
    out: &mut BTreeMap<String, SkillFileBlob>,
    total_bytes: &mut usize,
) -> Result<(), ApiError> {
    let rd = fs::read_dir(skill_dir)
        .map_err(|e| ApiError::internal(format!("read skill dir {}: {e}", skill_dir.display())))?;
    let mut entries: Vec<_> = rd.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if matches!(
            name_str.as_ref(),
            ".git" | "node_modules" | "__pycache__" | ".DS_Store"
        ) {
            continue;
        }
        let path = entry.path();
        let sym_meta = match fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(_) => continue,
        };
        if sym_meta.file_type().is_symlink() {
            continue;
        }
        let rel = if prefix.as_os_str().is_empty() {
            PathBuf::from(&name)
        } else {
            prefix.join(&name)
        };
        if sym_meta.is_dir() {
            collect_skill_dir_files(&path, &rel, out, total_bytes)?;
        } else if sym_meta.is_file() {
            if out.len() >= MAX_SKILL_FILES {
                return Err(ApiError::bad_request(format!(
                    "skill exceeds max file count ({MAX_SKILL_FILES})"
                )));
            }
            let bytes = fs::read(&path).map_err(|e| {
                ApiError::internal(format!("read skill file {}: {e}", path.display()))
            })?;
            *total_bytes = total_bytes.saturating_add(bytes.len());
            if *total_bytes > MAX_SKILL_TOTAL_BYTES {
                return Err(ApiError::bad_request(format!(
                    "skill exceeds max transfer size ({} KiB)",
                    MAX_SKILL_TOTAL_BYTES / 1024
                )));
            }
            #[cfg(unix)]
            let executable = {
                use std::os::unix::fs::PermissionsExt;
                (sym_meta.permissions().mode() & 0o111) != 0
            };
            #[cfg(not(unix))]
            let executable = false;
            let rel_str = rel.to_string_lossy().replace('\\', "/");
            out.insert(
                rel_str.clone(),
                SkillFileBlob {
                    rel_path: rel_str,
                    bytes,
                    executable,
                    mtime_ms: mtime_ms_of(&sym_meta),
                },
            );
        }
    }
    Ok(())
}

fn hash_skill_files(files: &BTreeMap<String, SkillFileBlob>) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for (rel, blob) in files {
        fnv1a_update(&mut h, rel.as_bytes());
        fnv1a_update(&mut h, &[0u8]);
        fnv1a_update(&mut h, &blob.bytes);
        fnv1a_update(&mut h, &[0xffu8]);
    }
    format!("{h:016x}")
}

/// Read-only scan of all canonical skill roots inside `home_dir`.
pub fn scan_local_skills_in_home(
    host_id: &str,
    home_dir: &Path,
) -> HashMap<String, HostSkillInstance> {
    let mut by_name: HashMap<String, HostSkillInstance> = HashMap::new();
    for &(root_label, rel_dir) in SKILL_ROOT_SPECS {
        let dir = home_dir.join(rel_dir);
        let Ok(rd) = fs::read_dir(&dir) else {
            continue;
        };
        let mut entries: Vec<_> = rd.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let raw_name = entry.file_name().to_string_lossy().into_owned();
            let Ok(clean_name) = validate_skill_name(&raw_name) else {
                continue;
            };
            let skill_path = entry.path();
            let skill_md_path = skill_path.join("SKILL.md");
            if !skill_md_path.is_file() {
                continue;
            }
            let is_symlink = fs::symlink_metadata(&skill_path)
                .map(|m| m.file_type().is_symlink())
                .unwrap_or(false);
            let mut files = BTreeMap::new();
            let mut total_bytes = 0usize;
            if collect_skill_dir_files(&skill_path, Path::new(""), &mut files, &mut total_bytes)
                .is_err()
            {
                continue;
            }
            if files.is_empty() {
                continue;
            }
            let content_hash = hash_skill_files(&files);
            let latest_mtime_ms = files.values().map(|f| f.mtime_ms).max().unwrap_or(0);
            let desc = files
                .get("SKILL.md")
                .map(|b| extract_skill_description(&String::from_utf8_lossy(&b.bytes)))
                .unwrap_or_default();
            let primary_path = skill_path.display().to_string();

            by_name
                .entry(clean_name.to_string())
                .and_modify(|inst| {
                    if !inst.roots.iter().any(|r| r == root_label) {
                        inst.roots.push(root_label.to_string());
                    }
                    if inst.description.is_empty() && !desc.is_empty() {
                        inst.description = desc.clone();
                    }
                    if latest_mtime_ms > inst.mtime_ms {
                        inst.mtime_ms = latest_mtime_ms;
                    }
                })
                .or_insert_with(|| HostSkillInstance {
                    host_id: host_id.to_string(),
                    name: clean_name.to_string(),
                    description: desc,
                    content_hash,
                    file_count: files.len(),
                    total_bytes: total_bytes as u64,
                    mtime_ms: latest_mtime_ms,
                    roots: vec![root_label.to_string()],
                    primary_path,
                    is_symlink,
                });
        }
    }
    by_name
}

fn find_local_skill_dir(
    home_dir: &Path,
    skill_name: &str,
    preferred_root: Option<&str>,
) -> Option<PathBuf> {
    if let Some(pref) = preferred_root {
        if let Ok((_, rel)) = resolve_target_root_rel(Some(pref)) {
            let p = home_dir.join(rel).join(skill_name);
            if p.join("SKILL.md").is_file() {
                return Some(p);
            }
        }
    }
    for &(_, rel_dir) in SKILL_ROOT_SPECS {
        let p = home_dir.join(rel_dir).join(skill_name);
        if p.join("SKILL.md").is_file() {
            return Some(p);
        }
    }
    None
}

fn read_local_skill_bundle(
    home_dir: &Path,
    skill_name: &str,
    preferred_root: Option<&str>,
) -> Result<Option<SkillBundle>, ApiError> {
    let Some(dir) = find_local_skill_dir(home_dir, skill_name, preferred_root) else {
        return Ok(None);
    };
    let mut files = BTreeMap::new();
    let mut total_bytes = 0usize;
    collect_skill_dir_files(&dir, Path::new(""), &mut files, &mut total_bytes)?;
    let latest_mtime_ms = files.values().map(|f| f.mtime_ms).max().unwrap_or(0);
    Ok(Some(SkillBundle {
        files,
        latest_mtime_ms,
    }))
}

fn copy_dir_recursive_for_backup(src: &Path, dst: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if matches!(name_str.as_ref(), ".git" | "node_modules" | "__pycache__") {
            continue;
        }
        let sp = entry.path();
        let dp = dst.join(&name);
        let meta = fs::symlink_metadata(&sp)?;
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            copy_dir_recursive_for_backup(&sp, &dp)?;
        } else if meta.is_file() {
            fs::copy(&sp, &dp)?;
        }
    }
    Ok(())
}

/// Write a validated skill bundle into `<home>/<target_root_rel>/<skill_name>` with automatic
/// timestamped backup when an existing skill directory would be overwritten.
fn write_local_skill_bundle(
    home_dir: &Path,
    skill_name: &str,
    target_root_rel: &str,
    bundle: &SkillBundle,
    dry_run: bool,
) -> Result<SkillSyncHostOutcome, ApiError> {
    validate_skill_name(skill_name)?;
    let target_dir = home_dir.join(target_root_rel).join(skill_name);
    let total_bytes: usize = bundle.files.values().map(|b| b.bytes.len()).sum();
    if dry_run {
        return Ok(SkillSyncHostOutcome {
            host_id: LOCAL_HOST_ID.to_string(),
            ok: true,
            files_written: bundle.files.len(),
            total_bytes,
            target_path: Some(target_dir.display().to_string()),
            backup_path: None,
            error: None,
        });
    }

    let mut backup_path = None;
    if target_dir.exists() {
        let bak_dir = home_dir
            .join(".local/state/starfane/skill-backups")
            .join(format!("{skill_name}-{}", id::now_ms()));
        copy_dir_recursive_for_backup(&target_dir, &bak_dir).map_err(|e| {
            ApiError::internal(format!(
                "backup existing skill to {}: {e}",
                bak_dir.display()
            ))
        })?;
        backup_path = Some(bak_dir.display().to_string());
        if fs::symlink_metadata(&target_dir)
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false)
        {
            fs::remove_file(&target_dir)
                .map_err(|e| ApiError::internal(format!("remove existing skill symlink: {e}")))?;
        } else {
            fs::remove_dir_all(&target_dir)
                .map_err(|e| ApiError::internal(format!("replace existing skill dir: {e}")))?;
        }
    }

    fs::create_dir_all(&target_dir).map_err(|e| {
        ApiError::internal(format!("create skill dir {}: {e}", target_dir.display()))
    })?;
    for (rel, blob) in &bundle.files {
        let clean_rel = validate_rel_file_path(rel)?;
        let out_path = target_dir.join(&clean_rel);
        if let Some(parent) = out_path.parent() {
            fs::create_dir_all(parent).map_err(|e| {
                ApiError::internal(format!("create skill parent {}: {e}", parent.display()))
            })?;
        }
        fs::write(&out_path, &blob.bytes).map_err(|e| {
            ApiError::internal(format!("write skill file {}: {e}", out_path.display()))
        })?;
        #[cfg(unix)]
        if blob.executable {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&out_path, fs::Permissions::from_mode(0o755));
        }
    }

    Ok(SkillSyncHostOutcome {
        host_id: LOCAL_HOST_ID.to_string(),
        ok: true,
        files_written: bundle.files.len(),
        total_bytes,
        target_path: Some(target_dir.display().to_string()),
        backup_path,
        error: None,
    })
}

// ---------------------------------------------------------------------------
// Remote SSH / Bridge Python3 helpers (read-only scan, read bundle, atomic backup+write)
// ---------------------------------------------------------------------------

const REMOTE_SCAN_SKILLS_PY: &str = r##"
import os, json, re

ROOTS = [
    ("agents", ".agents/skills"),
    ("claude", ".claude/skills"),
    ("codex", ".codex/skills"),
    ("agy", ".gemini/antigravity/skills"),
    ("agy", ".gemini/antigravity-cli/skills"),
    ("agy", ".gemini/config/skills"),
]
SKIP_NAMES = {".git", "node_modules", "__pycache__", ".DS_Store"}
NAME_RE = re.compile(r"^[A-Za-z0-9][A-Za-z0-9._-]{0,127}$")
MAX_FILES = 128
MAX_BYTES = 2 * 1024 * 1024
FNV_OFFSET = 0xcbf29ce484222325
FNV_PRIME = 0x100000001b3
MASK64 = 0xffffffffffffffff

def fnv_update(h, data):
    for b in data:
        h = ((h ^ b) * FNV_PRIME) & MASK64
    return h

def extract_desc(text):
    t = text.lstrip()
    if t.startswith("---\n") or t.startswith("---\r\n"):
        rest = t.split("\n", 1)[1]
        idx = rest.find("\n---")
        if idx != -1:
            for line in rest[:idx].splitlines():
                s = line.strip()
                if s.startswith("description:"):
                    v = s[len("description:"):].strip().strip('"').strip("'").strip()
                    if v and v not in ("|", ">"):
                        return v[:220]
    for line in text.splitlines():
        s = line.strip()
        if not s or s == "---" or s.startswith("#"):
            continue
        return s[:220]
    return ""

home = os.path.expanduser("~")
by_name = {}
for root_label, rel_dir in ROOTS:
    base = os.path.join(home, rel_dir)
    if not os.path.isdir(base):
        continue
    try:
        names = sorted(os.listdir(base))
    except OSError:
        continue
    for name in names:
        if not NAME_RE.match(name) or ".." in name:
            continue
        sdir = os.path.join(base, name)
        smd = os.path.join(sdir, "SKILL.md")
        if not os.path.isfile(smd):
            continue
        is_sym = os.path.islink(sdir)
        files = []
        total_bytes = 0
        latest_mtime = 0
        ok = True
        for cur, dirs, fnames in os.walk(sdir, followlinks=False):
            dirs[:] = sorted(d for d in dirs if d not in SKIP_NAMES and not os.path.islink(os.path.join(cur, d)))
            for fn in sorted(fnames):
                if fn in SKIP_NAMES:
                    continue
                fp = os.path.join(cur, fn)
                if os.path.islink(fp):
                    continue
                try:
                    st = os.stat(fp)
                    with open(fp, "rb") as f:
                        data = f.read()
                except OSError:
                    continue
                total_bytes += len(data)
                if len(files) >= MAX_FILES or total_bytes > MAX_BYTES:
                    ok = False
                    break
                rel = os.path.relpath(fp, sdir).replace("\\", "/")
                mt = int(st.st_mtime * 1000)
                if mt > latest_mtime:
                    latest_mtime = mt
                files.append((rel, data))
            if not ok:
                break
        if not ok or not files:
            continue
        files.sort(key=lambda x: x[0])
        h = FNV_OFFSET
        desc = ""
        for rel, data in files:
            h = fnv_update(h, rel.encode("utf-8"))
            h = fnv_update(h, b"\x00")
            h = fnv_update(h, data)
            h = fnv_update(h, b"\xff")
            if rel == "SKILL.md":
                desc = extract_desc(data.decode("utf-8", errors="replace"))
        digest = f"{h:016x}"
        if name in by_name:
            inst = by_name[name]
            if root_label not in inst["roots"]:
                inst["roots"].append(root_label)
            if not inst["description"] and desc:
                inst["description"] = desc
            if latest_mtime > inst["mtime_ms"]:
                inst["mtime_ms"] = latest_mtime
        else:
            by_name[name] = {
                "name": name,
                "description": desc,
                "content_hash": digest,
                "file_count": len(files),
                "total_bytes": total_bytes,
                "mtime_ms": latest_mtime,
                "roots": [root_label],
                "primary_path": sdir,
                "is_symlink": is_sym,
            }

print(json.dumps(list(by_name.values()), ensure_ascii=False))
"##;

const REMOTE_READ_SKILL_BUNDLE_PY: &str = r#"
import os, sys, json, base64

req = json.loads(sys.stdin.read())
skill_name = req["skill_name"]
pref_rel = req.get("preferred_root_rel")
ROOTS = [".agents/skills", ".claude/skills", ".codex/skills", ".gemini/antigravity/skills", ".gemini/antigravity-cli/skills", ".gemini/config/skills"]
if pref_rel and pref_rel in ROOTS:
    ROOTS = [pref_rel] + [r for r in ROOTS if r != pref_rel]
SKIP_NAMES = {".git", "node_modules", "__pycache__", ".DS_Store"}
home = os.path.expanduser("~")
sdir = None
for r in ROOTS:
    cand = os.path.join(home, r, skill_name)
    if os.path.isfile(os.path.join(cand, "SKILL.md")):
        sdir = cand
        break
if not sdir:
    print(json.dumps({"found": False}))
    sys.exit(0)

files = []
total_bytes = 0
latest_mtime = 0
for cur, dirs, fnames in os.walk(sdir, followlinks=False):
    dirs[:] = sorted(d for d in dirs if d not in SKIP_NAMES and not os.path.islink(os.path.join(cur, d)))
    for fn in sorted(fnames):
        if fn in SKIP_NAMES:
            continue
        fp = os.path.join(cur, fn)
        if os.path.islink(fp):
            continue
        st = os.stat(fp)
        with open(fp, "rb") as f:
            data = f.read()
        total_bytes += len(data)
        if len(files) >= 128 or total_bytes > 2 * 1024 * 1024:
            print(json.dumps({"error": "skill exceeds transfer limit"}))
            sys.exit(1)
        rel = os.path.relpath(fp, sdir).replace("\\", "/")
        mt = int(st.st_mtime * 1000)
        if mt > latest_mtime:
            latest_mtime = mt
        files.append({
            "rel_path": rel,
            "b64": base64.b64encode(data).decode("ascii"),
            "executable": bool(st.st_mode & 0o111),
            "mtime_ms": mt,
        })
print(json.dumps({"found": True, "latest_mtime_ms": latest_mtime, "files": files}, ensure_ascii=False))
"#;

const REMOTE_WRITE_SKILL_BUNDLE_PY: &str = r#"
import os, sys, json, base64, shutil, time

req = json.loads(sys.stdin.read())
skill_name = req["skill_name"]
target_root_rel = req["target_root_rel"]
dry_run = bool(req.get("dry_run", False))
files = req["files"]
home = os.path.expanduser("~")
target_dir = os.path.join(home, target_root_rel, skill_name)

total_bytes = sum(len(base64.b64decode(f["b64"])) for f in files)
if dry_run:
    print(json.dumps({"ok": True, "files_written": len(files), "total_bytes": total_bytes, "target_path": target_dir}))
    sys.exit(0)

backup_path = None
if os.path.lexists(target_dir):
    bak_dir = os.path.join(home, ".local/state/starfane/skill-backups", f"{skill_name}-{int(time.time() * 1000)}")
    if os.path.islink(target_dir):
        os.unlink(target_dir)
    else:
        os.makedirs(os.path.dirname(bak_dir), exist_ok=True)
        shutil.copytree(target_dir, bak_dir, symlinks=False, ignore=shutil.ignore_patterns(".git", "node_modules", "__pycache__"))
        backup_path = bak_dir
        shutil.rmtree(target_dir)

os.makedirs(target_dir, exist_ok=True)
for item in files:
    rel = item["rel_path"]
    if not rel or rel.startswith("/") or ".." in rel.split("/"):
        raise ValueError(f"invalid rel_path: {rel}")
    out_p = os.path.join(target_dir, rel)
    os.makedirs(os.path.dirname(out_p), exist_ok=True)
    data = base64.b64decode(item["b64"])
    with open(out_p, "wb") as f:
        f.write(data)
    if item.get("executable"):
        os.chmod(out_p, 0o755)

print(json.dumps({
    "ok": True,
    "files_written": len(files),
    "total_bytes": total_bytes,
    "target_path": target_dir,
    "backup_path": backup_path,
}, ensure_ascii=False))
"#;

async fn run_remote_python_json(
    core: &Core,
    host_id: &str,
    py_script: &str,
    stdin_payload: Option<&[u8]>,
) -> Result<serde_json::Value, ApiError> {
    let py_q = starfane_tmux::ssh_universal_quote(py_script);
    let script = format!(
        "{}\nif command -v python3 >/dev/null 2>&1; then\n  python3 -c {py_q}\nelse\n  python -c {py_q}\nfi\n",
        starfane_tmux::REMOTE_SHELL_ENV_BOOTSTRAP
    );
    let (remote_exec, _) = build_remote_exec_for_host(core, host_id, SKILL_REMOTE_TIMEOUT)?;
    let stdin_owned = stdin_payload.map(|b| b.to_vec());
    let out = tokio::task::spawn_blocking(move || {
        remote_exec.run_shell_bytes(&script, stdin_owned.as_deref(), SKILL_REMOTE_TIMEOUT)
    })
    .await
    .map_err(|e| ApiError::internal(format!("remote skills task join: {e}")))?
    .map_err(|e| {
        ApiError::new(
            ErrorCode::Unavailable,
            format!("remote skills exec on {host_id}: {e}"),
        )
    })?;

    if !out.success() {
        let stderr = out.stderr.trim();
        let stdout = String::from_utf8_lossy(&out.stdout);
        return Err(ApiError::new(
            ErrorCode::Unavailable,
            format!(
                "remote skills script failed on {host_id} (exit {:?}): {}",
                out.exit_code,
                if !stderr.is_empty() {
                    stderr
                } else {
                    stdout.trim()
                }
            ),
        ));
    }
    serde_json::from_slice(&out.stdout)
        .map_err(|e| ApiError::internal(format!("parse remote skills JSON from {host_id}: {e}")))
}

fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((n >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(n & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn build_line_diff_preview(src_text: &str, dst_text: &str) -> String {
    let s_lines: Vec<&str> = src_text.lines().collect();
    let d_lines: Vec<&str> = dst_text.lines().collect();
    let mut out = Vec::new();
    let max_len = s_lines.len().max(d_lines.len());
    let mut shown = 0usize;
    for i in 0..max_len {
        let a = d_lines.get(i).copied();
        let b = s_lines.get(i).copied();
        if a == b {
            continue;
        }
        if shown == 0 {
            out.push(format!("@@ line {} @@", i + 1));
        }
        if let Some(old_line) = a {
            out.push(format!("- {old_line}"));
            shown += 1;
        }
        if let Some(new_line) = b {
            out.push(format!("+ {new_line}"));
            shown += 1;
        }
        if shown >= MAX_DIFF_PREVIEW_LINES {
            out.push("... (diff truncated)".to_string());
            break;
        }
    }
    out.join("\n")
}

fn is_probably_binary(bytes: &[u8]) -> bool {
    bytes.iter().take(4096).any(|&b| b == 0) || std::str::from_utf8(bytes).is_err()
}

fn compute_skill_diff(
    skill_name: &str,
    source_host: &str,
    target_host: &str,
    target_root: &str,
    source: &SkillBundle,
    target: Option<&SkillBundle>,
) -> SkillDiffResponse {
    let mut all_paths = BTreeSet::new();
    for k in source.files.keys() {
        all_paths.insert(k.clone());
    }
    if let Some(t) = target {
        for k in t.files.keys() {
            all_paths.insert(k.clone());
        }
    }
    let mut files = Vec::new();
    let mut added_count = 0usize;
    let mut modified_count = 0usize;
    let mut deleted_count = 0usize;
    let mut unchanged_count = 0usize;

    for rel in all_paths {
        let s_opt = source.files.get(&rel);
        let t_opt = target.and_then(|t| t.files.get(&rel));
        match (s_opt, t_opt) {
            (Some(sb), None) => {
                added_count += 1;
                let bin = is_probably_binary(&sb.bytes);
                let preview = if !bin && sb.bytes.len() <= MAX_DIFF_TEXT_BYTES {
                    let txt = String::from_utf8_lossy(&sb.bytes);
                    let lines: Vec<String> =
                        txt.lines().take(80).map(|l| format!("+ {l}")).collect();
                    Some(lines.join("\n"))
                } else {
                    None
                };
                files.push(SkillFileDiffItem {
                    path: rel,
                    status: "added".into(),
                    source_bytes: Some(sb.bytes.len()),
                    target_bytes: None,
                    binary: bin,
                    diff_preview: preview,
                });
            }
            (None, Some(tb)) => {
                deleted_count += 1;
                files.push(SkillFileDiffItem {
                    path: rel,
                    status: "deleted".into(),
                    source_bytes: None,
                    target_bytes: Some(tb.bytes.len()),
                    binary: is_probably_binary(&tb.bytes),
                    diff_preview: None,
                });
            }
            (Some(sb), Some(tb)) => {
                if sb.bytes == tb.bytes {
                    unchanged_count += 1;
                    files.push(SkillFileDiffItem {
                        path: rel,
                        status: "unchanged".into(),
                        source_bytes: Some(sb.bytes.len()),
                        target_bytes: Some(tb.bytes.len()),
                        binary: false,
                        diff_preview: None,
                    });
                } else {
                    modified_count += 1;
                    let bin = is_probably_binary(&sb.bytes) || is_probably_binary(&tb.bytes);
                    let preview = if !bin
                        && sb.bytes.len() <= MAX_DIFF_TEXT_BYTES
                        && tb.bytes.len() <= MAX_DIFF_TEXT_BYTES
                    {
                        Some(build_line_diff_preview(
                            &String::from_utf8_lossy(&sb.bytes),
                            &String::from_utf8_lossy(&tb.bytes),
                        ))
                    } else {
                        None
                    };
                    files.push(SkillFileDiffItem {
                        path: rel,
                        status: "modified".into(),
                        source_bytes: Some(sb.bytes.len()),
                        target_bytes: Some(tb.bytes.len()),
                        binary: bin,
                        diff_preview: preview,
                    });
                }
            }
            (None, None) => {}
        }
    }

    let target_mtime_ms = target.map(|t| t.latest_mtime_ms);
    let target_is_newer = target_mtime_ms.is_some_and(|tm| tm > source.latest_mtime_ms);
    SkillDiffResponse {
        skill_name: skill_name.to_string(),
        source_host: source_host.to_string(),
        target_host: target_host.to_string(),
        target_root: target_root.to_string(),
        identical: added_count == 0 && modified_count == 0 && deleted_count == 0,
        target_exists: target.is_some(),
        source_mtime_ms: source.latest_mtime_ms,
        target_mtime_ms,
        target_is_newer,
        added_count,
        modified_count,
        deleted_count,
        unchanged_count,
        files,
    }
}

// ---------------------------------------------------------------------------
// Core methods: Inventory, Diff, Sync, Policy Persistence & Auto-Sync Runner
// ---------------------------------------------------------------------------

impl Core {
    fn skills_policy_path(&self) -> PathBuf {
        self.inner.state_dir.join("skills_policy.json")
    }

    pub fn load_skills_policy(&self) -> SkillSyncPolicy {
        let path = self.skills_policy_path();
        match fs::read_to_string(&path) {
            Ok(raw) => serde_json::from_str(&raw).unwrap_or_default(),
            Err(_) => SkillSyncPolicy::default(),
        }
    }

    pub fn save_skills_policy(
        &self,
        mut policy: SkillSyncPolicy,
    ) -> Result<SkillSyncPolicy, ApiError> {
        policy.interval_secs = policy.interval_secs.clamp(60, 86_400);
        for rule in &mut policy.rules {
            rule.skill_name = rule.skill_name.trim().to_string();
            if rule.skill_name != "*" {
                validate_skill_name(&rule.skill_name)?;
            }
            rule.source_host = rule.source_host.trim().to_string();
            if rule.source_host.is_empty() {
                return Err(ApiError::bad_request(
                    "auto-sync rule source_host cannot be empty",
                ));
            }
            rule.target_hosts = rule
                .target_hosts
                .iter()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty() && s != &rule.source_host)
                .collect();
            let (norm_root, _) = resolve_target_root_rel(Some(&rule.target_root))?;
            rule.target_root = norm_root.to_string();
        }
        let bytes = serde_json::to_vec_pretty(&policy)
            .map_err(|e| ApiError::internal(format!("serialize skills policy: {e}")))?;
        write_private(&self.skills_policy_path(), &bytes)
            .map_err(|e| ApiError::internal(format!("write skills policy: {e}")))?;
        self.audit(
            "web",
            serde_json::json!({
                "action": "update_skills_policy",
                "mode": policy.mode,
                "interval_secs": policy.interval_secs,
                "rules": policy.rules.len(),
            }),
        );
        Ok(policy)
    }

    pub(crate) fn cached_host_skills_summaries(&self) -> HashMap<String, HostSkillsSummary> {
        lock(&self.inner.skills_cache).summaries()
    }

    async fn scan_single_host_skills(
        &self,
        host_rec: &starfane_proto::HostRecord,
        force_refresh: bool,
    ) -> (SkillHostStatus, HashMap<String, HostSkillInstance>) {
        let hid = host_rec.id.as_str().to_string();
        let kind_str = match host_rec.kind {
            starfane_proto::HostKind::Local => "local",
            starfane_proto::HostKind::Ssh => "ssh",
            starfane_proto::HostKind::Peer => "peer",
        }
        .to_string();
        let online = hid == LOCAL_HOST_ID || host_rec.status == HostStatus::Online;
        let supported = hid == LOCAL_HOST_ID
            || host_rec.has_ssh_target
            || self.node_config_for(&hid).is_some_and(|n| {
                n.kind == crate::config::NodeKindConfig::Bridge && !n.exec_cmd.is_empty()
            });

        if !force_refresh {
            let guard = lock(&self.inner.skills_cache);
            if let Some((at, st, map)) = guard.hosts.get(&hid) {
                if at.elapsed() < SKILLS_INVENTORY_TTL {
                    return (st.clone(), map.clone());
                }
            }
        }

        if !supported {
            let st = SkillHostStatus {
                host_id: hid,
                display_name: host_rec.display_name.clone(),
                kind: kind_str,
                online,
                supported: false,
                skill_count: 0,
                scanned_ms: None,
                error: Some("该 Peer 节点未配置 ssh_target，暂不支持直接扫描 Skills".to_string()),
            };
            return (st, HashMap::new());
        }
        if !online {
            let st = SkillHostStatus {
                host_id: hid,
                display_name: host_rec.display_name.clone(),
                kind: kind_str,
                online: false,
                supported: true,
                skill_count: 0,
                scanned_ms: None,
                error: Some("主机当前离线".to_string()),
            };
            return (st, HashMap::new());
        }

        let now = id::now_ms();
        let scan_res: Result<HashMap<String, HostSkillInstance>, String> = if hid == LOCAL_HOST_ID {
            let home_opt = std::env::var_os("HOME").map(PathBuf::from);
            match home_opt {
                Some(home) => tokio::task::spawn_blocking(move || {
                    scan_local_skills_in_home(LOCAL_HOST_ID, &home)
                })
                .await
                .map_err(|e| e.to_string()),
                None => Err("HOME environment variable is not set".to_string()),
            }
        } else {
            match run_remote_python_json(self, &hid, REMOTE_SCAN_SKILLS_PY, None).await {
                Ok(val) => {
                    let mut map = HashMap::new();
                    if let Some(arr) = val.as_array() {
                        for item in arr {
                            let Some(name) = item.get("name").and_then(|v| v.as_str()) else {
                                continue;
                            };
                            if validate_skill_name(name).is_err() {
                                continue;
                            }
                            let inst = HostSkillInstance {
                                host_id: hid.clone(),
                                name: name.to_string(),
                                description: item
                                    .get("description")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("")
                                    .to_string(),
                                content_hash: item
                                    .get("content_hash")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("")
                                    .to_string(),
                                file_count: item
                                    .get("file_count")
                                    .and_then(|v| v.as_u64())
                                    .unwrap_or(0)
                                    as usize,
                                total_bytes: item
                                    .get("total_bytes")
                                    .and_then(|v| v.as_u64())
                                    .unwrap_or(0),
                                mtime_ms: item
                                    .get("mtime_ms")
                                    .and_then(|v| v.as_u64())
                                    .unwrap_or(0),
                                roots: item
                                    .get("roots")
                                    .and_then(|v| v.as_array())
                                    .map(|a| {
                                        a.iter()
                                            .filter_map(|x| x.as_str().map(str::to_string))
                                            .collect()
                                    })
                                    .unwrap_or_default(),
                                primary_path: item
                                    .get("primary_path")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("")
                                    .to_string(),
                                is_symlink: item
                                    .get("is_symlink")
                                    .and_then(|v| v.as_bool())
                                    .unwrap_or(false),
                            };
                            map.insert(inst.name.clone(), inst);
                        }
                    }
                    Ok(map)
                }
                Err(e) => Err(e.message),
            }
        };

        match scan_res {
            Ok(map) => {
                let st = SkillHostStatus {
                    host_id: hid.clone(),
                    display_name: host_rec.display_name.clone(),
                    kind: kind_str,
                    online: true,
                    supported: true,
                    skill_count: map.len(),
                    scanned_ms: Some(now),
                    error: None,
                };
                lock(&self.inner.skills_cache)
                    .hosts
                    .insert(hid, (Instant::now(), st.clone(), map.clone()));
                (st, map)
            }
            Err(err) => {
                let st = SkillHostStatus {
                    host_id: hid,
                    display_name: host_rec.display_name.clone(),
                    kind: kind_str,
                    online,
                    supported: true,
                    skill_count: 0,
                    scanned_ms: Some(now),
                    error: Some(err),
                };
                (st, HashMap::new())
            }
        }
    }

    pub async fn skills_inventory(&self, force_refresh: bool) -> SkillInventoryResponse {
        let mut hosts_list = self.hosts();
        hosts_list.sort_by(|a, b| {
            let a_loc = a.id.as_str() == LOCAL_HOST_ID;
            let b_loc = b.id.as_str() == LOCAL_HOST_ID;
            b_loc
                .cmp(&a_loc)
                .then_with(|| a.id.as_str().cmp(b.id.as_str()))
        });

        let mut join_set = tokio::task::JoinSet::new();
        for (idx, hrec) in hosts_list.into_iter().enumerate() {
            let core = self.clone();
            join_set.spawn(async move {
                let res = core.scan_single_host_skills(&hrec, force_refresh).await;
                (idx, res)
            });
        }
        let mut scanned: Vec<(usize, SkillHostStatus, HashMap<String, HostSkillInstance>)> =
            Vec::new();
        while let Some(Ok((idx, (st, map)))) = join_set.join_next().await {
            scanned.push((idx, st, map));
        }
        scanned.sort_by_key(|(idx, _, _)| *idx);

        let policy = self.load_skills_policy();
        let active_supported_hosts = scanned
            .iter()
            .filter(|(_, st, _)| st.online && st.supported && st.error.is_none())
            .count();

        let mut host_statuses = Vec::with_capacity(scanned.len());
        let mut matrix: BTreeMap<String, BTreeMap<String, HostSkillInstance>> = BTreeMap::new();
        for (_, st, map) in scanned {
            let hid = st.host_id.clone();
            host_statuses.push(st);
            for (name, inst) in map {
                matrix.entry(name).or_default().insert(hid.clone(), inst);
            }
        }

        let mut rows = Vec::with_capacity(matrix.len());
        for (name, instances) in matrix {
            let description = instances
                .get(LOCAL_HOST_ID)
                .map(|i| i.description.clone())
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    instances
                        .values()
                        .find(|i| !i.description.is_empty())
                        .map(|i| i.description.clone())
                })
                .unwrap_or_default();
            let distinct_hashes: BTreeSet<&str> = instances
                .values()
                .map(|i| i.content_hash.as_str())
                .collect();
            let status = if active_supported_hosts <= 1 {
                "single_host"
            } else if distinct_hashes.len() > 1 {
                "diff"
            } else if instances.len() < active_supported_hosts {
                "partial"
            } else {
                "synced"
            }
            .to_string();
            let auto_sync_enabled = policy
                .rules
                .iter()
                .any(|r| r.enabled && (r.skill_name == "*" || r.skill_name == name));
            rows.push(SkillMatrixRow {
                name,
                description,
                status,
                host_count: instances.len(),
                instances,
                auto_sync_enabled,
            });
        }
        // Sort: diff first, then partial, then synced/single_host, then name.
        rows.sort_by(|a, b| {
            let rank = |s: &str| match s {
                "diff" => 0,
                "partial" => 1,
                "synced" => 2,
                _ => 3,
            };
            rank(&a.status)
                .cmp(&rank(&b.status))
                .then_with(|| a.name.cmp(&b.name))
        });

        SkillInventoryResponse {
            generated_ms: id::now_ms(),
            hosts: host_statuses,
            skills: rows,
            policy,
        }
    }

    async fn read_skill_bundle_from_host(
        &self,
        host_id: &str,
        skill_name: &str,
        preferred_root: Option<&str>,
    ) -> Result<Option<SkillBundle>, ApiError> {
        let trimmed = host_id.trim();
        if trimmed == LOCAL_HOST_ID {
            let home = std::env::var_os("HOME")
                .map(PathBuf::from)
                .ok_or_else(|| ApiError::internal("HOME environment variable is not set"))?;
            let sn = skill_name.to_string();
            let pref = preferred_root.map(str::to_string);
            return tokio::task::spawn_blocking(move || {
                read_local_skill_bundle(&home, &sn, pref.as_deref())
            })
            .await
            .map_err(|e| ApiError::internal(format!("read local skill join: {e}")))?;
        }

        let pref_rel = preferred_root
            .and_then(|r| resolve_target_root_rel(Some(r)).ok())
            .map(|(_, rel)| rel);
        let req_bytes = serde_json::to_vec(&serde_json::json!({
            "skill_name": skill_name,
            "preferred_root_rel": pref_rel,
        }))
        .map_err(|e| ApiError::internal(e.to_string()))?;
        let val =
            run_remote_python_json(self, trimmed, REMOTE_READ_SKILL_BUNDLE_PY, Some(&req_bytes))
                .await?;
        if !val.get("found").and_then(|v| v.as_bool()).unwrap_or(false) {
            return Ok(None);
        }
        let mut files = BTreeMap::new();
        let latest_mtime_ms = val
            .get("latest_mtime_ms")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        if let Some(arr) = val.get("files").and_then(|v| v.as_array()) {
            for item in arr {
                let Some(rel) = item.get("rel_path").and_then(|v| v.as_str()) else {
                    continue;
                };
                validate_rel_file_path(rel)?;
                let b64 = item.get("b64").and_then(|v| v.as_str()).unwrap_or("");
                let bytes = super::uploads::decode_base64(b64).map_err(|_| {
                    ApiError::internal(format!("invalid base64 for remote skill file {rel}"))
                })?;
                let executable = item
                    .get("executable")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let mtime_ms = item.get("mtime_ms").and_then(|v| v.as_u64()).unwrap_or(0);
                files.insert(
                    rel.to_string(),
                    SkillFileBlob {
                        rel_path: rel.to_string(),
                        bytes,
                        executable,
                        mtime_ms,
                    },
                );
            }
        }
        Ok(Some(SkillBundle {
            files,
            latest_mtime_ms,
        }))
    }

    pub async fn diff_skill(&self, req: SkillDiffRequest) -> Result<SkillDiffResponse, ApiError> {
        let skill_name = validate_skill_name(&req.skill_name)?.to_string();
        let src_host = req.source_host.trim().to_string();
        let dst_host = req.target_host.trim().to_string();
        if src_host.is_empty() || dst_host.is_empty() {
            return Err(ApiError::bad_request(
                "source_host and target_host are required",
            ));
        }
        let (target_root_label, _) = resolve_target_root_rel(req.target_root.as_deref())?;
        let source = self
            .read_skill_bundle_from_host(&src_host, &skill_name, None)
            .await?
            .ok_or_else(|| {
                ApiError::not_found(format!("skill {skill_name:?} not found on host {src_host}"))
            })?;
        let target = self
            .read_skill_bundle_from_host(&dst_host, &skill_name, Some(target_root_label))
            .await?;
        Ok(compute_skill_diff(
            &skill_name,
            &src_host,
            &dst_host,
            target_root_label,
            &source,
            target.as_ref(),
        ))
    }

    pub async fn sync_skill(&self, req: SkillSyncRequest) -> Result<SkillSyncResponse, ApiError> {
        let skill_name = validate_skill_name(&req.skill_name)?.to_string();
        let src_host = req.source_host.trim().to_string();
        if src_host.is_empty() {
            return Err(ApiError::bad_request("source_host is required"));
        }
        let targets: Vec<String> = req
            .target_hosts
            .iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty() && s != &src_host)
            .collect();
        if targets.is_empty() {
            return Err(ApiError::bad_request(
                "target_hosts must include at least one host different from source_host",
            ));
        }
        let (target_root_label, target_root_rel) =
            resolve_target_root_rel(req.target_root.as_deref())?;
        let bundle = self
            .read_skill_bundle_from_host(&src_host, &skill_name, None)
            .await?
            .ok_or_else(|| {
                ApiError::not_found(format!("skill {skill_name:?} not found on host {src_host}"))
            })?;

        let mut results = Vec::with_capacity(targets.len());
        for dst_host in targets {
            let outcome = if dst_host == LOCAL_HOST_ID {
                let home = std::env::var_os("HOME")
                    .map(PathBuf::from)
                    .ok_or_else(|| ApiError::internal("HOME environment variable is not set"))?;
                let sn = skill_name.clone();
                let rel = target_root_rel.to_string();
                let b_clone = bundle.clone();
                let dry = req.dry_run;
                match tokio::task::spawn_blocking(move || {
                    write_local_skill_bundle(&home, &sn, &rel, &b_clone, dry)
                })
                .await
                {
                    Ok(Ok(o)) => o,
                    Ok(Err(e)) => SkillSyncHostOutcome {
                        host_id: dst_host.clone(),
                        ok: false,
                        files_written: 0,
                        total_bytes: 0,
                        target_path: None,
                        backup_path: None,
                        error: Some(e.message),
                    },
                    Err(e) => SkillSyncHostOutcome {
                        host_id: dst_host.clone(),
                        ok: false,
                        files_written: 0,
                        total_bytes: 0,
                        target_path: None,
                        backup_path: None,
                        error: Some(e.to_string()),
                    },
                }
            } else {
                let wire_files: Vec<serde_json::Value> = bundle
                    .files
                    .values()
                    .map(|f| {
                        serde_json::json!({
                            "rel_path": f.rel_path,
                            "b64": encode_base64(&f.bytes),
                            "executable": f.executable,
                        })
                    })
                    .collect();
                let payload = serde_json::to_vec(&serde_json::json!({
                    "skill_name": skill_name,
                    "target_root_rel": target_root_rel,
                    "dry_run": req.dry_run,
                    "files": wire_files,
                }))
                .map_err(|e| ApiError::internal(e.to_string()))?;
                match run_remote_python_json(
                    self,
                    &dst_host,
                    REMOTE_WRITE_SKILL_BUNDLE_PY,
                    Some(&payload),
                )
                .await
                {
                    Ok(val) => SkillSyncHostOutcome {
                        host_id: dst_host.clone(),
                        ok: val.get("ok").and_then(|v| v.as_bool()).unwrap_or(true),
                        files_written: val
                            .get("files_written")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(0) as usize,
                        total_bytes: val.get("total_bytes").and_then(|v| v.as_u64()).unwrap_or(0)
                            as usize,
                        target_path: val
                            .get("target_path")
                            .and_then(|v| v.as_str())
                            .map(str::to_string),
                        backup_path: val
                            .get("backup_path")
                            .and_then(|v| v.as_str())
                            .map(str::to_string),
                        error: None,
                    },
                    Err(e) => SkillSyncHostOutcome {
                        host_id: dst_host.clone(),
                        ok: false,
                        files_written: 0,
                        total_bytes: 0,
                        target_path: None,
                        backup_path: None,
                        error: Some(e.message),
                    },
                }
            };
            if outcome.ok && !req.dry_run {
                lock(&self.inner.skills_cache).hosts.remove(&dst_host);
            }
            results.push(outcome);
        }

        if !req.dry_run {
            self.audit(
                "web",
                serde_json::json!({
                    "action": "sync_skill",
                    "skill_name": skill_name,
                    "source_host": src_host,
                    "target_root": target_root_label,
                    "ok_count": results.iter().filter(|r| r.ok).count(),
                    "total_targets": results.len(),
                }),
            );
        }

        Ok(SkillSyncResponse {
            skill_name,
            source_host: src_host,
            target_root: target_root_label.to_string(),
            dry_run: req.dry_run,
            results,
        })
    }

    /// Background tick for opt-in Auto-Sync mode. No-op when `mode == Manual`.
    /// Never overwrites a newer target skill (strict `source_mtime_ms > target_mtime_ms` guard).
    pub(crate) async fn run_skills_auto_sync_tick(&self) {
        let mut policy = self.load_skills_policy();
        if policy.mode != SkillSyncMode::Auto || !policy.rules.iter().any(|r| r.enabled) {
            return;
        }
        let now = id::now_ms();
        if let Some(last) = policy.last_auto_sync_ms {
            if now.saturating_sub(last) < policy.interval_secs.saturating_mul(1000) {
                return;
            }
        }
        let inv = self.skills_inventory(true).await;
        let mut synced_ops = 0usize;
        let mut skipped_newer = 0usize;
        let mut errors = 0usize;

        for rule in &policy.rules {
            if !rule.enabled || rule.target_hosts.is_empty() {
                continue;
            }
            let matching_rows: Vec<&SkillMatrixRow> = inv
                .skills
                .iter()
                .filter(|row| {
                    (rule.skill_name == "*" || rule.skill_name == row.name)
                        && row.instances.contains_key(&rule.source_host)
                })
                .collect();
            for row in matching_rows {
                let Some(src_inst) = row.instances.get(&rule.source_host) else {
                    continue;
                };
                let mut due_targets = Vec::new();
                for th in &rule.target_hosts {
                    let host_online = inv
                        .hosts
                        .iter()
                        .any(|h| h.host_id == *th && h.online && h.supported && h.error.is_none());
                    if !host_online {
                        continue;
                    }
                    match row.instances.get(th) {
                        None => due_targets.push(th.clone()),
                        Some(dst_inst) if dst_inst.content_hash != src_inst.content_hash => {
                            if src_inst.mtime_ms > dst_inst.mtime_ms {
                                due_targets.push(th.clone());
                            } else {
                                skipped_newer += 1;
                            }
                        }
                        Some(_) => {}
                    }
                }
                if due_targets.is_empty() {
                    continue;
                }
                match self
                    .sync_skill(SkillSyncRequest {
                        skill_name: row.name.clone(),
                        source_host: rule.source_host.clone(),
                        target_hosts: due_targets,
                        target_root: Some(rule.target_root.clone()),
                        dry_run: false,
                    })
                    .await
                {
                    Ok(res) => {
                        for r in res.results {
                            if r.ok {
                                synced_ops += 1;
                            } else {
                                errors += 1;
                            }
                        }
                    }
                    Err(_) => {
                        errors += 1;
                    }
                }
            }
        }

        policy.last_auto_sync_ms = Some(id::now_ms());
        policy.last_auto_sync_summary = Some(format!(
            "synced={synced_ops}, skipped_newer={skipped_newer}, errors={errors}"
        ));
        if let Ok(bytes) = serde_json::to_vec_pretty(&policy) {
            let _ = write_private(&self.skills_policy_path(), &bytes);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_home(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("starfane_skills_{tag}_{}", id::new_id("T")));
        fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn scans_local_skills_across_roots_computes_diff_and_backs_up_on_overwrite() {
        let home_a = temp_home("a");
        let home_b = temp_home("b");

        let skill_a = home_a.join(".agents/skills/my-skill");
        fs::create_dir_all(skill_a.join("scripts")).unwrap();
        fs::write(
            skill_a.join("SKILL.md"),
            "---\nname: my-skill\ndescription: Cross-host skill demo\n---\n# Body v2\n",
        )
        .unwrap();
        fs::write(skill_a.join("scripts/run.sh"), "#!/bin/sh\necho v2\n").unwrap();

        let skill_b = home_b.join(".agents/skills/my-skill");
        fs::create_dir_all(&skill_b).unwrap();
        fs::write(
            skill_b.join("SKILL.md"),
            "---\nname: my-skill\ndescription: Old version\n---\n# Body v1\n",
        )
        .unwrap();

        let map_a = scan_local_skills_in_home("local", &home_a);
        assert_eq!(map_a.len(), 1);
        let inst_a = map_a.get("my-skill").unwrap();
        assert_eq!(inst_a.description, "Cross-host skill demo");
        assert_eq!(inst_a.file_count, 2);
        assert_eq!(inst_a.roots, vec!["agents"]);

        let bundle_a = read_local_skill_bundle(&home_a, "my-skill", None)
            .unwrap()
            .unwrap();
        let bundle_b = read_local_skill_bundle(&home_b, "my-skill", None)
            .unwrap()
            .unwrap();

        let diff = compute_skill_diff(
            "my-skill",
            "local",
            "mac-xiling",
            "agents",
            &bundle_a,
            Some(&bundle_b),
        );
        assert!(!diff.identical);
        assert_eq!(diff.added_count, 1);
        assert_eq!(diff.modified_count, 1);

        let out = write_local_skill_bundle(&home_b, "my-skill", ".agents/skills", &bundle_a, false)
            .unwrap();
        assert!(out.ok);
        assert_eq!(out.files_written, 2);
        assert!(out.backup_path.is_some());
        assert!(Path::new(out.backup_path.as_deref().unwrap())
            .join("SKILL.md")
            .is_file());

        let bundle_b_after = read_local_skill_bundle(&home_b, "my-skill", None)
            .unwrap()
            .unwrap();
        let diff_after = compute_skill_diff(
            "my-skill",
            "local",
            "mac-xiling",
            "agents",
            &bundle_a,
            Some(&bundle_b_after),
        );
        assert!(diff_after.identical);

        let _ = fs::remove_dir_all(&home_a);
        let _ = fs::remove_dir_all(&home_b);
    }

    #[test]
    fn validates_skill_names_and_rejects_traversal() {
        assert!(validate_skill_name("nature-writing").is_ok());
        assert!(validate_skill_name("../escape").is_err());
        assert!(validate_skill_name(".hidden").is_err());
        assert!(validate_skill_name("a/b").is_err());
    }
}
