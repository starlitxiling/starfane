//! Safe local file reference parsing, allowlist validation, installed app discovery,
//! whitelisted desktop open/reveal actions, and safe new-tab file/directory preview.

use super::{lock, Core};
use serde::Serialize;
use starfane_proto::{ApiError, ErrorCode, SessionFileReadResponse, SessionId, SessionRecord};
use std::fmt::Write as _;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

pub const MAX_PREVIEW_TEXT_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_DIRECT_MEDIA_BYTES: u64 = 64 * 1024 * 1024;
pub const MAX_REMOTE_TRANSFER_BYTES: u64 = 16 * 1024 * 1024;
pub const MAX_RANGE_SLICE_BYTES: u64 = 4 * 1024 * 1024;
pub const MAX_SESSION_FILE_READ_BYTES: usize = 131_072;
pub const MAX_SESSION_FILE_SCAN_BYTES: usize = 16 * 1024 * 1024;

pub(crate) const SENSITIVE_PATH_COMPONENTS: &[&str] = &[
    ".ssh",
    ".gnupg",
    ".aws",
    ".kube",
    ".docker",
    ".netrc",
    ".npmrc",
    ".git-credentials",
    "web.token",
    "starfane.toml",
];

pub(crate) const SENSITIVE_PATH_SEQUENCES: &[&[&str]] =
    &[&[".config", "starfane"], &[".local", "share", "starfane"]];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedLocalFileRef {
    pub path: PathBuf,
    pub line_start: Option<u32>,
    pub line_end: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LocalOpenOption {
    pub id: String,
    pub label: String,
    pub category: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LocalFileOptionsResponse {
    pub is_remote: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_display_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh_target: Option<String>,
    pub path: String,
    pub name: String,
    pub is_dir: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line_start: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line_end: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub view_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub download_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vscode_remote_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor_remote_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub synced_local_path: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub synced_options: Vec<LocalOpenOption>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_note: Option<String>,
    #[serde(default)]
    pub options: Vec<LocalOpenOption>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileCategory {
    Dir,
    Image,
    Video,
    Audio,
    Pdf,
    Markdown,
    CodeOrText,
    Binary,
}

impl FileCategory {
    pub fn as_str(&self) -> &'static str {
        match self {
            FileCategory::Dir => "dir",
            FileCategory::Image => "image",
            FileCategory::Video => "video",
            FileCategory::Audio => "audio",
            FileCategory::Pdf => "pdf",
            FileCategory::Markdown => "markdown",
            FileCategory::CodeOrText => "text",
            FileCategory::Binary => "binary",
        }
    }

    pub fn supports_new_tab_preview(&self) -> bool {
        !matches!(self, FileCategory::Binary)
    }
}

/// Parse a local `file:///...#L10-L20` URL or an absolute POSIX path (`/...`) cleanly.
pub fn parse_local_file_ref(raw: &str) -> Result<ParsedLocalFileRef, ApiError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ApiError::bad_request("path is empty"));
    }
    if trimmed.chars().any(|c| c == '\0' || c.is_control()) {
        return Err(ApiError::bad_request("path contains control characters"));
    }

    let (without_frag, frag) = match trimmed.split_once('#') {
        Some((p, f)) => (p, Some(f)),
        None => (trimmed, None),
    };
    let (line_start, line_end) = parse_line_fragment(frag);

    let (raw_path_part, had_scheme) = if let Some(rest) = without_frag.strip_prefix("file://") {
        let rest = if let Some(local) = rest.strip_prefix("localhost/") {
            format!("/{local}")
        } else if rest.starts_with('/') {
            rest.to_string()
        } else {
            return Err(ApiError::bad_request(
                "only local file:/// paths are supported",
            ));
        };
        (rest, true)
    } else if without_frag.contains("://") {
        return Err(ApiError::bad_request("unsupported URL scheme"));
    } else {
        (without_frag.to_string(), false)
    };

    let without_query = raw_path_part
        .split_once('?')
        .map(|(p, _)| p)
        .unwrap_or(&raw_path_part);
    let decoded = if had_scheme || without_query.contains('%') {
        percent_decode_utf8(without_query)?
    } else {
        without_query.to_string()
    };

    if decoded.chars().any(|c| c == '\0' || c.is_control()) {
        return Err(ApiError::bad_request(
            "decoded path contains control characters",
        ));
    }
    if !decoded.starts_with('/') {
        return Err(ApiError::bad_request("path must be absolute"));
    }

    Ok(ParsedLocalFileRef {
        path: PathBuf::from(decoded),
        line_start,
        line_end,
    })
}

fn parse_line_fragment(frag: Option<&str>) -> (Option<u32>, Option<u32>) {
    let Some(f) = frag.map(str::trim).filter(|s| !s.is_empty()) else {
        return (None, None);
    };
    let f = f
        .strip_prefix('L')
        .or_else(|| f.strip_prefix('l'))
        .unwrap_or(f);
    if let Some((a, b)) = f.split_once('-') {
        let b_clean = b
            .strip_prefix('L')
            .or_else(|| b.strip_prefix('l'))
            .unwrap_or(b);
        let start = a.parse::<u32>().ok().filter(|&n| n > 0);
        let end = b_clean.parse::<u32>().ok().filter(|&n| n > 0);
        match (start, end) {
            (Some(s), Some(e)) => (Some(s.min(e)), Some(s.max(e))),
            (Some(s), None) => (Some(s), None),
            _ => (None, None),
        }
    } else {
        let start = f.parse::<u32>().ok().filter(|&n| n > 0);
        (start, start)
    }
}

fn percent_decode_utf8(input: &str) -> Result<String, ApiError> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return Err(ApiError::bad_request("invalid percent-encoding in path"));
            }
            let hi = hex_val(bytes[i + 1])
                .ok_or_else(|| ApiError::bad_request("invalid percent-encoding in path"))?;
            let lo = hex_val(bytes[i + 2])
                .ok_or_else(|| ApiError::bad_request("invalid percent-encoding in path"))?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| ApiError::bad_request("path is not valid UTF-8"))
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Resolve and boundary-check a local path against allowed workspace/user roots.
static STATIC_ALLOWED_LOCAL_ROOTS: std::sync::LazyLock<Vec<PathBuf>> =
    std::sync::LazyLock::new(|| {
        let mut roots: Vec<PathBuf> = Vec::new();
        let mut push_root = |p: &Path| {
            if let Ok(c) = std::fs::canonicalize(p) {
                if !roots.iter().any(|existing| existing == &c) {
                    roots.push(c);
                }
            }
        };
        if let Some(home) = std::env::var_os("HOME") {
            push_root(Path::new(&home));
        }
        push_root(&std::env::temp_dir());
        push_root(Path::new("/tmp"));
        push_root(Path::new("/private/tmp"));
        push_root(Path::new("/Volumes"));
        roots
    });

pub fn resolve_allowed_local_path(
    raw: &str,
    session: Option<&SessionRecord>,
    extra_roots: &[PathBuf],
) -> Result<(PathBuf, Option<u32>, Option<u32>), ApiError> {
    let parsed = parse_local_file_ref(raw)?;
    let canon = std::fs::canonicalize(&parsed.path).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => {
            ApiError::not_found(format!("local path not found: {}", parsed.path.display()))
        }
        std::io::ErrorKind::PermissionDenied => ApiError::new(
            ErrorCode::GateRejected,
            format!("permission denied: {}", parsed.path.display()),
        ),
        _ => ApiError::internal(format!("resolve path {}: {e}", parsed.path.display())),
    })?;

    let mut is_allowed = STATIC_ALLOWED_LOCAL_ROOTS
        .iter()
        .any(|root| canon.starts_with(root));
    if !is_allowed {
        let check_root =
            |p: &Path| -> bool { std::fs::canonicalize(p).is_ok_and(|c| canon.starts_with(&c)) };
        if let Some(s) = session {
            if let Some(ref cwd) = s.cwd {
                is_allowed |= check_root(Path::new(cwd));
            }
            if !is_allowed {
                if let Some(ref root) = s.git_root {
                    is_allowed |= check_root(Path::new(root));
                }
            }
        }
        if !is_allowed {
            is_allowed = extra_roots.iter().any(|root| check_root(root));
        }
    }

    if !is_allowed {
        return Err(ApiError::new(
            ErrorCode::GateRejected,
            format!(
                "path {} is outside allowed user/workspace directories",
                canon.display()
            ),
        ));
    }

    Ok((canon, parsed.line_start, parsed.line_end))
}

/// Check if a list of normalized lowercase path segments hits any entry in the hard denylist.
fn segments_hit_sensitive_denylist(segments: &[String]) -> bool {
    if segments
        .iter()
        .any(|s| SENSITIVE_PATH_COMPONENTS.contains(&s.as_str()))
    {
        return true;
    }
    for seq in SENSITIVE_PATH_SEQUENCES {
        if seq.len() <= segments.len()
            && segments
                .windows(seq.len())
                .any(|w| w.iter().zip(seq.iter()).all(|(a, b)| a == b))
        {
            return true;
        }
    }
    false
}

/// Returns true if any component (or subpath sequence) of `path` matches the hard denylist.
pub(crate) fn is_sensitive_path(path: &Path) -> bool {
    let mut segs: Vec<String> = Vec::new();
    for comp in path.components() {
        if let Component::Normal(os) = comp {
            let s = os.to_string_lossy().to_ascii_lowercase();
            if !s.is_empty() {
                segs.push(s);
            }
        }
    }
    segments_hit_sensitive_denylist(&segs)
}

/// Returns true if a relative/raw string path hits the hard sensitive denylist.
pub(crate) fn is_sensitive_rel_str(raw: &str) -> bool {
    let segs: Vec<String> = raw
        .split(['/', '\\'])
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != ".")
        .map(str::to_ascii_lowercase)
        .collect();
    segments_hit_sensitive_denylist(&segs)
}

/// Parse an MCP `read_session_file` path (relative or absolute inside workspace) plus optional `#L10-L20`.
pub(crate) fn parse_session_file_path_and_fragment(
    raw: &str,
) -> Result<(String, Option<usize>, Option<usize>), ApiError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ApiError::bad_request("path is empty"));
    }
    if trimmed.chars().any(|c| c == '\0' || c.is_control()) {
        return Err(ApiError::bad_request("path contains control characters"));
    }
    if trimmed.contains("://") {
        return Err(ApiError::bad_request(
            "URLs are not allowed; pass a path inside the session workspace",
        ));
    }
    if trimmed.starts_with('~') {
        return Err(ApiError::new(
            ErrorCode::GateRejected,
            "tilde expansion is not allowed; pass a path inside the session workspace",
        ));
    }

    let (path_part, frag_s, frag_e) = if let Some((left, frag)) = trimmed.split_once('#') {
        let parsed = parse_line_fragment(Some(frag));
        if let (Some(s), e) = parsed {
            (left, Some(s as usize), e.map(|v| v as usize))
        } else if !frag.trim().is_empty()
            && (frag.trim().starts_with(['L', 'l'])
                || frag.trim().chars().all(|c| c.is_ascii_digit() || c == '-'))
        {
            return Err(ApiError::bad_request("invalid line range fragment"));
        } else {
            (trimmed, None, None)
        }
    } else {
        (trimmed, None, None)
    };

    let clean = path_part.trim();
    if clean.is_empty() {
        return Err(ApiError::bad_request("path is empty"));
    }
    Ok((clean.to_string(), frag_s, frag_e))
}

/// Resolve canonical strict workspace roots (`git_root` and/or `cwd`) for a local session.
/// Never falls back to `$HOME`, `/tmp`, `/private/tmp`, or `/Volumes`.
pub(crate) fn resolve_strict_session_workspace_roots(
    session: &SessionRecord,
) -> Result<(PathBuf, Option<PathBuf>), ApiError> {
    let mut roots: Vec<PathBuf> = Vec::new();
    for raw_opt in [session.git_root.as_deref(), session.cwd.as_deref()] {
        let Some(raw) = raw_opt.and_then(super::workspace_files::validate_workspace_root) else {
            continue;
        };
        if let Ok(canon) = std::fs::canonicalize(&raw) {
            if canon != Path::new("/") && !roots.iter().any(|r| r == &canon) {
                roots.push(canon);
            }
        }
    }
    let Some(primary) = roots.first().cloned() else {
        return Err(ApiError::new(
            ErrorCode::GateRejected,
            "session has no valid local workspace root (git_root/cwd)",
        ));
    };
    let alt = roots.get(1).cloned();
    Ok((primary, alt))
}

/// Strictly resolve `raw_path` inside canonical `session.git_root` or `session.cwd`
/// while enforcing the sensitive-path denylist both before and after `canonicalize`.
pub(crate) fn resolve_strict_session_file_path(
    raw_path: &str,
    session: &SessionRecord,
) -> Result<(PathBuf, Option<usize>, Option<usize>), ApiError> {
    let (clean_path, frag_s, frag_e) = parse_session_file_path_and_fragment(raw_path)?;
    if is_sensitive_rel_str(&clean_path) || is_sensitive_path(Path::new(&clean_path)) {
        return Err(ApiError::new(
            ErrorCode::GateRejected,
            "access to sensitive credential or config path is denied",
        ));
    }

    let (primary_root, alt_root) = resolve_strict_session_workspace_roots(session)?;
    let candidate = if clean_path.starts_with('/') {
        PathBuf::from(&clean_path)
    } else {
        let p1 = primary_root.join(&clean_path);
        if std::fs::symlink_metadata(&p1).is_ok() {
            p1
        } else if let Some(ref alt) = alt_root {
            let p2 = alt.join(&clean_path);
            if std::fs::symlink_metadata(&p2).is_ok() {
                p2
            } else {
                p1
            }
        } else {
            p1
        }
    };

    if is_sensitive_path(&candidate) {
        return Err(ApiError::new(
            ErrorCode::GateRejected,
            "access to sensitive credential or config path is denied",
        ));
    }

    let canon = std::fs::canonicalize(&candidate).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => {
            ApiError::not_found(format!("session file not found: {clean_path}"))
        }
        std::io::ErrorKind::PermissionDenied => ApiError::new(
            ErrorCode::GateRejected,
            format!("permission denied: {clean_path}"),
        ),
        _ => ApiError::internal(format!("resolve session file {clean_path}: {e}")),
    })?;

    let within = canon.starts_with(&primary_root)
        || alt_root.as_ref().is_some_and(|alt| canon.starts_with(alt));
    if !within {
        return Err(ApiError::new(
            ErrorCode::GateRejected,
            format!("path {} is outside session workspace root", canon.display()),
        ));
    }

    if is_sensitive_path(&canon) {
        return Err(ApiError::new(
            ErrorCode::GateRejected,
            "access to sensitive credential or config path is denied",
        ));
    }

    Ok((canon, frag_s, frag_e))
}

#[cfg(unix)]
fn unix_nofollow_nonblock_flags() -> i32 {
    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    ))]
    {
        0x0100 | 0x0004
    }
    #[cfg(all(
        target_os = "linux",
        any(
            target_arch = "aarch64",
            target_arch = "arm",
            target_arch = "powerpc",
            target_arch = "powerpc64"
        )
    ))]
    {
        0o100_000 | 0o4_000
    }
    #[cfg(all(
        target_os = "linux",
        not(any(
            target_arch = "aarch64",
            target_arch = "arm",
            target_arch = "powerpc",
            target_arch = "powerpc64"
        ))
    ))]
    {
        0o400_000 | 0o4_000
    }
    #[cfg(not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly",
        target_os = "linux"
    )))]
    {
        0
    }
}

/// Stat before open (`meta.is_file()`), open with `O_NOFOLLOW | O_NONBLOCK`, and re-verify `fstat`
/// `dev`/`ino` so FIFOs, device nodes, and symlink swaps cannot hang or escape.
pub(crate) fn open_regular_file_nofollow(
    canon: &Path,
) -> Result<(std::fs::File, std::fs::Metadata), ApiError> {
    let sym_meta = std::fs::symlink_metadata(canon).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => {
            ApiError::not_found(format!("file not found: {}", canon.display()))
        }
        std::io::ErrorKind::PermissionDenied => ApiError::new(
            ErrorCode::GateRejected,
            format!("permission denied: {}", canon.display()),
        ),
        _ => ApiError::internal(format!("stat {}: {e}", canon.display())),
    })?;
    if sym_meta.file_type().is_symlink() {
        return Err(ApiError::new(
            ErrorCode::GateRejected,
            "refusing symlink after canonicalization",
        ));
    }
    if sym_meta.is_dir() {
        return Err(ApiError::bad_request(
            "path is a directory; use session_files to list files",
        ));
    }
    if !sym_meta.is_file() {
        return Err(ApiError::bad_request(
            "refusing special file (FIFO, socket, or device node)",
        ));
    }

    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(unix_nofollow_nonblock_flags());
    }
    let file = opts.open(canon).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => {
            ApiError::not_found(format!("file not found: {}", canon.display()))
        }
        std::io::ErrorKind::PermissionDenied => ApiError::new(
            ErrorCode::GateRejected,
            format!("permission denied: {}", canon.display()),
        ),
        _ => ApiError::new(
            ErrorCode::GateRejected,
            format!("open {}: {e}", canon.display()),
        ),
    })?;

    let fmeta = file
        .metadata()
        .map_err(|e| ApiError::internal(format!("fstat {}: {e}", canon.display())))?;
    if !fmeta.is_file() {
        return Err(ApiError::bad_request(
            "refusing special file (FIFO, socket, or device node)",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if fmeta.dev() != sym_meta.dev() || fmeta.ino() != sym_meta.ino() {
            return Err(ApiError::new(
                ErrorCode::GateRejected,
                "file changed concurrently during open",
            ));
        }
    }

    Ok((file, fmeta))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SlicedFileLines {
    pub line_start: usize,
    pub line_end: usize,
    pub total_lines: Option<usize>,
    pub truncated: bool,
    pub content: String,
}

/// Stream `reader` up to `max_scan_bytes`, reject binary NUL bytes, and slice `[line_start..=line_end]`
/// at the source while capping `content` to `<= max_bytes` on a UTF-8 char boundary.
pub(crate) fn slice_reader_lines<R: Read>(
    mut reader: R,
    total_bytes: u64,
    line_start: Option<usize>,
    line_end: Option<usize>,
    max_bytes: usize,
    max_scan_bytes: usize,
) -> Result<SlicedFileLines, ApiError> {
    let eff_start = line_start.unwrap_or(1).max(1);
    if let Some(le) = line_end {
        if le < eff_start {
            return Err(ApiError::bad_request("line_end must be >= line_start"));
        }
    }
    let eff_max_bytes = max_bytes.clamp(1, MAX_SESSION_FILE_READ_BYTES);
    let scan_cap = max_scan_bytes.max(1);

    if total_bytes == 0 {
        return Ok(SlicedFileLines {
            line_start: eff_start,
            line_end: eff_start.saturating_sub(1),
            total_lines: Some(0),
            truncated: false,
            content: String::new(),
        });
    }

    let mut chunk = [0u8; 64 * 1024];
    let mut scanned_bytes: usize = 0;
    let mut cur_line: usize = 1;
    let mut prev_ended_with_nl = false;
    let mut saw_any_byte = false;
    let mut selected_buf: Vec<u8> = Vec::new();
    let mut hit_byte_cap = false;
    let mut hit_scan_cap = false;
    let mut last_included_line: Option<usize> = None;
    let mut more_lines_in_range = false;

    loop {
        let remaining_scan = scan_cap.saturating_sub(scanned_bytes);
        if remaining_scan == 0 {
            hit_scan_cap = true;
            break;
        }
        let to_read = chunk.len().min(remaining_scan);
        let n = match reader.read(&mut chunk[..to_read]) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                return Err(ApiError::bad_request("non-regular file read would block"));
            }
            Err(e) => return Err(ApiError::internal(format!("read session file: {e}"))),
        };

        let slice = &chunk[..n];
        if slice.contains(&0) {
            return Err(ApiError::bad_request(
                "cannot read binary file containing NUL bytes",
            ));
        }

        scanned_bytes += n;
        let mut pos = 0usize;
        while pos < slice.len() {
            saw_any_byte = true;
            if prev_ended_with_nl {
                cur_line += 1;
                prev_ended_with_nl = false;
            }
            let rel_nl = slice[pos..].iter().position(|&b| b == b'\n');
            let seg_end = match rel_nl {
                Some(nl_idx) => {
                    prev_ended_with_nl = true;
                    pos + nl_idx + 1
                }
                None => slice.len(),
            };

            let in_range = cur_line >= eff_start && line_end.is_none_or(|le| cur_line <= le);
            if in_range {
                if hit_byte_cap {
                    more_lines_in_range = true;
                } else {
                    last_included_line = Some(cur_line);
                    let cap_with_slack = eff_max_bytes.saturating_add(4);
                    let rem = cap_with_slack.saturating_sub(selected_buf.len());
                    let seg = &slice[pos..seg_end];
                    if seg.len() <= rem {
                        selected_buf.extend_from_slice(seg);
                    } else {
                        selected_buf.extend_from_slice(&seg[..rem]);
                        hit_byte_cap = true;
                        more_lines_in_range = true;
                    }
                    if selected_buf.len() > eff_max_bytes {
                        hit_byte_cap = true;
                        more_lines_in_range = true;
                    }
                }
            }
            pos = seg_end;
        }

        // If we are already past `line_end` AND the file itself is larger than `scan_cap`,
        // we don't need to keep scanning just to count lines past the cap.
        if line_end.is_some_and(|le| cur_line > le || (cur_line == le && prev_ended_with_nl))
            && total_bytes > scan_cap as u64
        {
            hit_scan_cap = true;
            break;
        }
    }

    if !saw_any_byte {
        return Ok(SlicedFileLines {
            line_start: eff_start,
            line_end: eff_start.saturating_sub(1),
            total_lines: Some(0),
            truncated: false,
            content: String::new(),
        });
    }

    let total_lines = if hit_scan_cap || total_bytes > scanned_bytes as u64 {
        None
    } else {
        Some(cur_line)
    };

    if cur_line < eff_start && hit_scan_cap {
        return Err(ApiError::bad_request(format!(
            "line_start {eff_start} exceeds {} MiB scan limit",
            scan_cap / (1024 * 1024)
        )));
    }

    let (content, truncated) = if selected_buf.is_empty() {
        (String::new(), false)
    } else if hit_byte_cap || selected_buf.len() > eff_max_bytes {
        let cap = selected_buf.len().min(eff_max_bytes);
        let valid_len = match std::str::from_utf8(&selected_buf[..cap]) {
            Ok(_) => cap,
            Err(e) if e.error_len().is_none() => e.valid_up_to(),
            Err(_) => {
                return Err(ApiError::bad_request("file is not valid UTF-8 text"));
            }
        };
        let s = std::str::from_utf8(&selected_buf[..valid_len])
            .map_err(|_| ApiError::bad_request("file is not valid UTF-8 text"))?
            .to_string();
        (s, true)
    } else {
        let s = String::from_utf8(selected_buf)
            .map_err(|_| ApiError::bad_request("file is not valid UTF-8 text"))?;
        (s, more_lines_in_range)
    };

    let actual_end = last_included_line.unwrap_or_else(|| eff_start.saturating_sub(1));
    Ok(SlicedFileLines {
        line_start: eff_start,
        line_end: actual_end,
        total_lines,
        truncated,
        content,
    })
}

pub fn classify_path(path: &Path, is_dir: bool) -> (FileCategory, &'static str) {
    classify_path_with_sample(path, is_dir, None)
}

pub fn classify_path_with_sample(
    path: &Path,
    is_dir: bool,
    sample: Option<&[u8]>,
) -> (FileCategory, &'static str) {
    if is_dir {
        return (FileCategory::Dir, "text/html; charset=utf-8");
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    let sample_is_text = || match sample {
        Some(bytes) => bytes_look_like_utf8_text(bytes),
        None => looks_like_utf8_text(path),
    };
    match ext.as_str() {
        "png" => (FileCategory::Image, "image/png"),
        "jpg" | "jpeg" => (FileCategory::Image, "image/jpeg"),
        "gif" => (FileCategory::Image, "image/gif"),
        "webp" => (FileCategory::Image, "image/webp"),
        "bmp" => (FileCategory::Image, "image/bmp"),
        "ico" => (FileCategory::Image, "image/x-icon"),
        "mp4" | "m4v" => (FileCategory::Video, "video/mp4"),
        "mov" => (FileCategory::Video, "video/quicktime"),
        "webm" => (FileCategory::Video, "video/webm"),
        "mp3" => (FileCategory::Audio, "audio/mpeg"),
        "wav" => (FileCategory::Audio, "audio/wav"),
        "m4a" => (FileCategory::Audio, "audio/mp4"),
        "ogg" => (FileCategory::Audio, "audio/ogg"),
        "flac" => (FileCategory::Audio, "audio/flac"),
        "pdf" => (FileCategory::Pdf, "application/pdf"),
        "md" | "markdown" | "mdx" => (FileCategory::Markdown, "text/html; charset=utf-8"),
        "txt" | "log" | "rs" | "js" | "mjs" | "cjs" | "ts" | "tsx" | "jsx" | "py" | "go"
        | "java" | "kt" | "swift" | "c" | "cc" | "cpp" | "h" | "hpp" | "json" | "jsonl"
        | "toml" | "yaml" | "yml" | "xml" | "html" | "htm" | "svg" | "css" | "scss" | "sql"
        | "sh" | "bash" | "zsh" | "fish" | "env" | "ini" | "conf" | "cfg" | "csv" | "tsv"
        | "diff" | "patch" | "lock" | "gitignore" | "gitattributes" | "editorconfig" => {
            (FileCategory::CodeOrText, "text/html; charset=utf-8")
        }
        "" => {
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            if matches!(
                name.as_str(),
                "readme"
                    | "license"
                    | "changelog"
                    | "makefile"
                    | "dockerfile"
                    | ".gitignore"
                    | ".env"
                    | ".dockerignore"
            ) || sample_is_text()
            {
                (FileCategory::CodeOrText, "text/html; charset=utf-8")
            } else {
                (FileCategory::Binary, "application/octet-stream")
            }
        }
        _ => {
            if sample_is_text() {
                (FileCategory::CodeOrText, "text/html; charset=utf-8")
            } else {
                (FileCategory::Binary, "application/octet-stream")
            }
        }
    }
}

fn bytes_look_like_utf8_text(slice: &[u8]) -> bool {
    if slice.is_empty() {
        return true;
    }
    let head = &slice[..slice.len().min(2048)];
    if head.contains(&0) {
        return false;
    }
    std::str::from_utf8(head).is_ok()
}

fn looks_like_utf8_text(path: &Path) -> bool {
    let Ok(mut f) = std::fs::File::open(path) else {
        return false;
    };
    let mut buf = [0u8; 2048];
    let Ok(n) = f.read(&mut buf) else {
        return false;
    };
    bytes_look_like_utf8_text(&buf[..n])
}

struct AppCandidate {
    id: &'static str,
    label: &'static str,
    category: &'static str,
    bundles: &'static [&'static str],
    cli_name: Option<&'static str>,
}

const APP_WHITELIST: &[AppCandidate] = &[
    AppCandidate {
        id: "vscode",
        label: "Visual Studio Code",
        category: "editor",
        bundles: &[
            "/Applications/Visual Studio Code.app",
            "Visual Studio Code.app",
        ],
        cli_name: Some("code"),
    },
    AppCandidate {
        id: "cursor",
        label: "Cursor",
        category: "editor",
        bundles: &["/Applications/Cursor.app", "Cursor.app"],
        cli_name: Some("cursor"),
    },
    AppCandidate {
        id: "antigravity",
        label: "Antigravity",
        category: "editor",
        bundles: &["/Applications/Antigravity.app", "Antigravity.app"],
        cli_name: None,
    },
    AppCandidate {
        id: "zed",
        label: "Zed",
        category: "editor",
        bundles: &["/Applications/Zed.app", "Zed.app"],
        cli_name: Some("zed"),
    },
    AppCandidate {
        id: "xcode",
        label: "Xcode",
        category: "editor",
        bundles: &["/Applications/Xcode.app", "Xcode.app"],
        cli_name: None,
    },
    AppCandidate {
        id: "obsidian",
        label: "Obsidian",
        category: "doc",
        bundles: &["/Applications/Obsidian.app", "Obsidian.app"],
        cli_name: None,
    },
    AppCandidate {
        id: "typora",
        label: "Typora",
        category: "doc",
        bundles: &["/Applications/Typora.app", "Typora.app"],
        cli_name: None,
    },
    AppCandidate {
        id: "wps",
        label: "WPS Office",
        category: "doc",
        bundles: &["/Applications/wpsoffice.app", "wpsoffice.app"],
        cli_name: None,
    },
    AppCandidate {
        id: "preview",
        label: "Preview（预览）",
        category: "media",
        bundles: &[
            "/System/Applications/Preview.app",
            "/Applications/Preview.app",
        ],
        cli_name: None,
    },
    AppCandidate {
        id: "quicktime",
        label: "QuickTime Player",
        category: "media",
        bundles: &[
            "/System/Applications/QuickTime Player.app",
            "/Applications/QuickTime Player.app",
        ],
        cli_name: None,
    },
    AppCandidate {
        id: "iina",
        label: "IINA",
        category: "media",
        bundles: &["/Applications/IINA.app", "IINA.app"],
        cli_name: None,
    },
    AppCandidate {
        id: "vlc",
        label: "VLC",
        category: "media",
        bundles: &["/Applications/VLC.app", "VLC.app"],
        cli_name: None,
    },
    AppCandidate {
        id: "iterm",
        label: "iTerm",
        category: "terminal",
        bundles: &["/Applications/iTerm.app", "iTerm.app"],
        cli_name: None,
    },
    AppCandidate {
        id: "terminal",
        label: "Terminal",
        category: "terminal",
        bundles: &[
            "/System/Applications/Utilities/Terminal.app",
            "/Applications/Utilities/Terminal.app",
        ],
        cli_name: None,
    },
];

fn find_app_bundle(spec: &AppCandidate) -> Option<PathBuf> {
    let home_apps = std::env::var_os("HOME").map(|h| PathBuf::from(h).join("Applications"));
    for raw in spec.bundles {
        let p = Path::new(raw);
        if p.is_absolute() {
            if p.exists() {
                return Some(p.to_path_buf());
            }
        } else {
            let sys = Path::new("/Applications").join(raw);
            if sys.exists() {
                return Some(sys);
            }
            if let Some(ref ha) = home_apps {
                let user = ha.join(raw);
                if user.exists() {
                    return Some(user);
                }
            }
        }
    }
    None
}

fn app_relevant_for_category(app_id: &str, cat: FileCategory) -> bool {
    match cat {
        FileCategory::Dir => matches!(
            app_id,
            "vscode" | "cursor" | "antigravity" | "zed" | "iterm" | "terminal"
        ),
        FileCategory::Video | FileCategory::Audio => {
            matches!(app_id, "quicktime" | "iina" | "vlc")
        }
        FileCategory::Image | FileCategory::Pdf => {
            matches!(app_id, "preview" | "wps" | "vscode" | "cursor")
        }
        FileCategory::Markdown => matches!(
            app_id,
            "vscode" | "cursor" | "antigravity" | "obsidian" | "typora" | "zed"
        ),
        FileCategory::CodeOrText => matches!(
            app_id,
            "vscode" | "cursor" | "antigravity" | "zed" | "xcode" | "obsidian" | "typora"
        ),
        FileCategory::Binary => matches!(app_id, "wps" | "preview" | "quicktime" | "iina" | "vlc"),
    }
}

/// Enumerate safe desktop open options installed locally for `canon`.
pub fn detect_open_options(canon: &Path, is_dir: bool) -> (FileCategory, Vec<LocalOpenOption>) {
    let (cat, _) = classify_path(canon, is_dir);
    let mut opts = vec![
        LocalOpenOption {
            id: "default".to_string(),
            label: "系统默认应用".to_string(),
            category: "system".to_string(),
        },
        LocalOpenOption {
            id: "reveal".to_string(),
            label: if cfg!(target_os = "macos") {
                "在 Finder 中显示".to_string()
            } else {
                "在文件管理器中显示".to_string()
            },
            category: "system".to_string(),
        },
    ];

    if cfg!(target_os = "macos") {
        for spec in APP_WHITELIST {
            if !app_relevant_for_category(spec.id, cat) {
                continue;
            }
            if find_app_bundle(spec).is_some() {
                opts.push(LocalOpenOption {
                    id: spec.id.to_string(),
                    label: spec.label.to_string(),
                    category: spec.category.to_string(),
                });
            }
        }
    }

    (cat, opts)
}

/// Launch `canon` in a strictly whitelisted local application (never accepts arbitrary binary names).
pub fn open_local_path_with_app(
    canon: &Path,
    app_id: &str,
    line: Option<u32>,
) -> Result<(), ApiError> {
    let clean_id = app_id.trim();
    if !matches!(clean_id, "default" | "reveal") && !APP_WHITELIST.iter().any(|a| a.id == clean_id)
    {
        return Err(ApiError::bad_request(format!(
            "unsupported or non-whitelisted app id: {app_id:?}"
        )));
    }

    #[cfg(target_os = "macos")]
    {
        if clean_id == "default" {
            let status = Command::new("open")
                .arg("--")
                .arg(canon)
                .status()
                .map_err(|e| ApiError::internal(format!("open failed: {e}")))?;
            if !status.success() {
                return Err(ApiError::internal(format!(
                    "`open` exited with status {:?}",
                    status.code()
                )));
            }
            return Ok(());
        }
        if clean_id == "reveal" {
            let status = Command::new("open")
                .arg("-R")
                .arg("--")
                .arg(canon)
                .status()
                .map_err(|e| ApiError::internal(format!("open -R failed: {e}")))?;
            if !status.success() {
                return Err(ApiError::internal(format!(
                    "`open -R` exited with status {:?}",
                    status.code()
                )));
            }
            return Ok(());
        }

        let spec = APP_WHITELIST
            .iter()
            .find(|a| a.id == clean_id)
            .ok_or_else(|| ApiError::bad_request(format!("unknown app id: {clean_id}")))?;
        let bundle = find_app_bundle(spec)
            .ok_or_else(|| ApiError::not_found(format!("app not installed: {}", spec.label)))?;

        if let (Some(line_no), Some(cli)) = (line, spec.cli_name) {
            if matches!(cli, "code" | "cursor") {
                let target_with_line = format!("{}:{line_no}", canon.display());
                let embedded_cli = bundle
                    .join("Contents")
                    .join("Resources")
                    .join("app")
                    .join("bin")
                    .join(cli);
                let cli_prog = if embedded_cli.is_file() {
                    embedded_cli
                } else {
                    PathBuf::from(cli)
                };
                if let Ok(st) = Command::new(cli_prog)
                    .arg("-g")
                    .arg(&target_with_line)
                    .status()
                {
                    if st.success() {
                        return Ok(());
                    }
                }
            }
        }

        let status = Command::new("open")
            .arg("-a")
            .arg(&bundle)
            .arg("--")
            .arg(canon)
            .status()
            .map_err(|e| ApiError::internal(format!("open -a failed: {e}")))?;
        if !status.success() {
            return Err(ApiError::internal(format!(
                "`open -a {}` exited with status {:?}",
                spec.label,
                status.code()
            )));
        }
        Ok(())
    }

    #[cfg(not(target_os = "macos"))]
    {
        if !matches!(clean_id, "default" | "reveal") {
            if let Some(spec) = APP_WHITELIST.iter().find(|a| a.id == clean_id) {
                if let Some(cli) = spec.cli_name {
                    let mut cmd = Command::new(cli);
                    if let Some(line_no) = line.filter(|_| matches!(cli, "code" | "cursor")) {
                        cmd.arg("-g").arg(format!("{}:{line_no}", canon.display()));
                    } else {
                        cmd.arg(canon);
                    }
                    if let Ok(st) = cmd.status() {
                        if st.success() {
                            return Ok(());
                        }
                    }
                }
            }
        }
        let target = if clean_id == "reveal" {
            canon.parent().unwrap_or(canon)
        } else {
            canon
        };
        let status = Command::new("xdg-open")
            .arg(target)
            .status()
            .map_err(|e| ApiError::internal(format!("xdg-open failed: {e}")))?;
        if !status.success() {
            return Err(ApiError::internal(format!(
                "`xdg-open` exited with status {:?}",
                status.code()
            )));
        }
        Ok(())
    }
}

pub enum PreviewHttpPayload {
    Bytes {
        status: u16,
        content_type: &'static str,
        csp: Option<&'static str>,
        content_disposition: Option<String>,
        accept_ranges: bool,
        content_range: Option<String>,
        etag: Option<String>,
        body: Vec<u8>,
    },
    FileStream {
        status: u16,
        content_type: &'static str,
        csp: Option<&'static str>,
        content_disposition: Option<String>,
        accept_ranges: bool,
        content_range: Option<String>,
        etag: Option<String>,
        path: PathBuf,
        start: u64,
        length: u64,
    },
    RangeNotSatisfiable {
        total_len: u64,
    },
}

fn fnv1a_etag_feed(h: &mut u64, bytes: &[u8]) {
    for &b in bytes {
        *h ^= b as u64;
        *h = h.wrapping_mul(0x0100_0000_01b3);
    }
}

fn compute_local_file_etag(
    canon: &Path,
    meta: &std::fs::Metadata,
    line_start: Option<u32>,
    line_end: Option<u32>,
    download: bool,
    raw_inline: bool,
    session_id: Option<&str>,
) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    fnv1a_etag_feed(&mut h, canon.to_string_lossy().as_bytes());
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    fnv1a_etag_feed(&mut h, &mtime_ns.to_le_bytes());
    fnv1a_etag_feed(&mut h, &meta.len().to_le_bytes());
    fnv1a_etag_feed(&mut h, &line_start.unwrap_or(0).to_le_bytes());
    fnv1a_etag_feed(&mut h, &line_end.unwrap_or(0).to_le_bytes());
    fnv1a_etag_feed(&mut h, &[download as u8, raw_inline as u8]);
    if let Some(sid) = session_id {
        fnv1a_etag_feed(&mut h, sid.as_bytes());
    }
    format!("\"{h:016x}\"")
}

pub fn build_preview_response(
    canon: &Path,
    line_start: Option<u32>,
    line_end: Option<u32>,
    download: bool,
    raw_inline: bool,
    session_id: Option<&str>,
    range_header: Option<&str>,
) -> Result<PreviewHttpPayload, ApiError> {
    let meta = std::fs::metadata(canon)
        .map_err(|e| ApiError::internal(format!("stat {}: {e}", canon.display())))?;
    let local_etag = range_header.is_none().then(|| {
        compute_local_file_etag(
            canon, &meta, line_start, line_end, download, raw_inline, session_id,
        )
    });
    if meta.is_dir() {
        let html = render_directory_html(canon)?;
        return Ok(PreviewHttpPayload::Bytes {
            status: 200,
            content_type: "text/html; charset=utf-8",
            csp: Some("default-src 'none'; style-src 'unsafe-inline'; base-uri 'none'; frame-ancestors 'self'"),
            content_disposition: None,
            accept_ranges: false,
            content_range: None,
            etag: local_etag,
            body: html.into_bytes(),
        });
    }

    let (cat, mime) = classify_path(canon, false);
    let total_len = meta.len();
    let file_name = canon.file_name().and_then(|n| n.to_str()).unwrap_or("file");

    if download || cat == FileCategory::Binary {
        if let Some(rng) = range_header {
            return serve_ranged_raw(canon, total_len, rng, "application/octet-stream", None);
        }
        if total_len > MAX_DIRECT_MEDIA_BYTES {
            return Err(ApiError::new(
                ErrorCode::BadRequest,
                format!(
                    "文件较大（{} MiB），请通过「系统默认应用」或「在 Finder 中显示」直接打开",
                    total_len / (1024 * 1024)
                ),
            ));
        }
        let disp = format!(
            "attachment; filename=\"{}\"",
            sanitize_header_filename(file_name)
        );
        return Ok(PreviewHttpPayload::FileStream {
            status: 200,
            content_type: "application/octet-stream",
            csp: None,
            content_disposition: Some(disp),
            accept_ranges: true,
            content_range: None,
            etag: local_etag,
            path: canon.to_path_buf(),
            start: 0,
            length: total_len,
        });
    }

    if raw_inline && is_svg_path(canon) {
        if total_len > MAX_DIRECT_MEDIA_BYTES {
            return Err(ApiError::new(
                ErrorCode::BadRequest,
                format!(
                    "文件较大（{} MiB），请通过「系统默认应用」或「在 Finder 中显示」直接打开",
                    total_len / (1024 * 1024)
                ),
            ));
        }
        let bytes = std::fs::read(canon)
            .map_err(|e| ApiError::internal(format!("read {}: {e}", canon.display())))?;
        return Ok(PreviewHttpPayload::Bytes {
            status: 200,
            content_type: "image/svg+xml",
            csp: Some(RAW_SVG_CSP),
            content_disposition: None,
            accept_ranges: false,
            content_range: None,
            etag: local_etag,
            body: bytes,
        });
    }

    match cat {
        FileCategory::Image | FileCategory::Video | FileCategory::Audio | FileCategory::Pdf => {
            if let Some(rng) = range_header {
                return serve_ranged_raw(canon, total_len, rng, mime, None);
            }
            if total_len > MAX_DIRECT_MEDIA_BYTES {
                // Return first slice with 206 so media players immediately switch to Range requests.
                return serve_ranged_raw(canon, total_len, "bytes=0-", mime, None);
            }
            Ok(PreviewHttpPayload::FileStream {
                status: 200,
                content_type: mime,
                csp: None,
                content_disposition: None,
                accept_ranges: true,
                content_range: None,
                etag: local_etag,
                path: canon.to_path_buf(),
                start: 0,
                length: total_len,
            })
        }
        cat @ (FileCategory::Markdown | FileCategory::CodeOrText) => {
            let mut file = std::fs::File::open(canon)
                .map_err(|e| ApiError::internal(format!("open {}: {e}", canon.display())))?;
            let mut buf = Vec::with_capacity((total_len as usize).min(MAX_PREVIEW_TEXT_BYTES));
            let mut handle = (&mut file).take(MAX_PREVIEW_TEXT_BYTES as u64);
            handle
                .read_to_end(&mut buf)
                .map_err(|e| ApiError::internal(format!("read {}: {e}", canon.display())))?;
            let truncated = total_len > MAX_PREVIEW_TEXT_BYTES as u64;
            let text = String::from_utf8_lossy(&buf);
            Ok(build_text_or_markdown_preview(
                cat, canon, &text, line_start, line_end, truncated, session_id, None, local_etag,
            ))
        }
        FileCategory::Dir | FileCategory::Binary => unreachable!(),
    }
}

fn serve_ranged_raw(
    canon: &Path,
    total_len: u64,
    range_hdr: &str,
    mime: &'static str,
    disp: Option<String>,
) -> Result<PreviewHttpPayload, ApiError> {
    if total_len == 0 {
        return Ok(PreviewHttpPayload::RangeNotSatisfiable { total_len: 0 });
    }
    let Some((start, end)) = parse_http_range(range_hdr, total_len) else {
        return Ok(PreviewHttpPayload::RangeNotSatisfiable { total_len });
    };
    let len = (end - start + 1).min(MAX_RANGE_SLICE_BYTES);
    let actual_end = start + len - 1;
    Ok(PreviewHttpPayload::FileStream {
        status: 206,
        content_type: mime,
        csp: None,
        content_disposition: disp,
        accept_ranges: true,
        content_range: Some(format!("bytes {start}-{actual_end}/{total_len}")),
        etag: None,
        path: canon.to_path_buf(),
        start,
        length: len,
    })
}

pub fn parse_http_range(header_val: &str, total_len: u64) -> Option<(u64, u64)> {
    if total_len == 0 {
        return None;
    }
    let spec = header_val.trim().strip_prefix("bytes=")?;
    let first = spec.split(',').next()?.trim();
    let (a, b) = first.split_once('-')?;
    if a.is_empty() {
        let suffix: u64 = b.trim().parse().ok()?;
        if suffix == 0 {
            return None;
        }
        let start = total_len.saturating_sub(suffix);
        return Some((start, total_len - 1));
    }
    let start: u64 = a.trim().parse().ok()?;
    if start >= total_len {
        return None;
    }
    let end = if b.trim().is_empty() {
        start
            .saturating_add(MAX_RANGE_SLICE_BYTES - 1)
            .min(total_len - 1)
    } else {
        let parsed: u64 = b.trim().parse().ok()?;
        if parsed < start {
            return None;
        }
        parsed.min(total_len - 1)
    };
    Some((start, end))
}

fn sanitize_header_filename(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_control() || matches!(c, '"' | '\\' | '/' | '\r' | '\n') {
                '_'
            } else {
                c
            }
        })
        .collect()
}

fn push_html_escaped(out: &mut String, s: &str) {
    let bytes = s.as_bytes();
    let mut last = 0usize;
    for (i, &b) in bytes.iter().enumerate() {
        let rep = match b {
            b'&' => "&amp;",
            b'<' => "&lt;",
            b'>' => "&gt;",
            b'"' => "&quot;",
            b'\'' => "&#39;",
            _ => continue,
        };
        if i > last {
            out.push_str(&s[last..i]);
        }
        out.push_str(rep);
        last = i + 1;
    }
    if last < bytes.len() {
        out.push_str(&s[last..]);
    }
}

pub fn escape_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    push_html_escaped(&mut out, s);
    out
}

pub fn encode_uri_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for &b in s.as_bytes() {
        if matches!(
            b,
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/'
        ) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

const PREVIEW_STYLE: &str = "
:root{color-scheme:light dark;--bg:#ffffff;--bg2:#f6f7f9;--fg:#1c1e21;--muted:#68707c;--line:#e4e7ec;--hl:#fef3c7;--hl-b:#f59e0b;--link:#0f62fe}
@media (prefers-color-scheme:dark){:root{--bg:#13161b;--bg2:#1b2028;--fg:#e6edf3;--muted:#9aa4b2;--line:#2d3440;--hl:#3b2f13;--hl-b:#d97706;--link:#60a5fa}}
*{box-sizing:border-box}body{margin:0;background:var(--bg);color:var(--fg);font:14px/1.6 ui-sans-serif,system-ui,-apple-system,sans-serif}
.hdr{position:sticky;top:0;z-index:2;display:flex;flex-wrap:wrap;align-items:center;justify-content:space-between;gap:10px;padding:12px 18px;background:var(--bg2);border-bottom:1px solid var(--line)}
.title{font-weight:600;font-size:15px}.path{font:12px/1.4 ui-monospace,SFMono-Regular,Menlo,monospace;color:var(--muted);word-break:break-all}
.btn{display:inline-flex;align-items:center;gap:4px;padding:5px 10px;border-radius:6px;border:1px solid var(--line);background:var(--bg);color:var(--fg);text-decoration:none;font-size:12px}
.btn:hover{border-color:var(--link);color:var(--link)}
.note{padding:8px 18px;background:var(--bg2);border-bottom:1px solid var(--line);color:var(--muted);font-size:12px}
table{width:100%;border-collapse:collapse;font:12.5px/1.55 ui-monospace,SFMono-Regular,Menlo,monospace}
td{padding:0 12px;vertical-align:top}.ln{width:54px;text-align:right;color:var(--muted);user-select:none;border-right:1px solid var(--line);padding-right:10px}
.ln a{color:inherit;text-decoration:none}.code{white-space:pre-wrap;word-break:break-word;padding-left:14px}
tr.hl{background:var(--hl);box-shadow:inset 3px 0 0 var(--hl-b)}
.dir{list-style:none;margin:0;padding:8px 18px}.dir li{display:flex;justify-content:space-between;padding:7px 4px;border-bottom:1px solid var(--line);gap:12px}
.dir a{color:var(--link);text-decoration:none;font:13px/1.4 ui-monospace,SFMono-Regular,Menlo,monospace}.dir a:hover{text-decoration:underline}
";

const TEXT_PREVIEW_CSP: &str =
    "default-src 'none'; style-src 'unsafe-inline'; base-uri 'none'; frame-ancestors 'self'";
const MARKDOWN_PREVIEW_CSP: &str =
    "default-src 'none'; script-src 'self'; style-src 'self' 'unsafe-inline'; font-src 'self' data:; img-src 'self' data: https: http:; connect-src 'self'; base-uri 'none'; frame-ancestors 'self'";
const RAW_SVG_CSP: &str = "default-src 'none'; img-src data:; style-src 'unsafe-inline'; sandbox;";

fn is_svg_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("svg"))
}

fn escape_json_for_script_tag(raw_json: &str) -> String {
    let mut out: Option<String> = None;
    let mut last = 0usize;
    for (i, ch) in raw_json.char_indices() {
        let rep = match ch {
            '&' => "\\u0026",
            '<' => "\\u003c",
            '>' => "\\u003e",
            '\u{2028}' => "\\u2028",
            '\u{2029}' => "\\u2029",
            _ => continue,
        };
        let buf = out.get_or_insert_with(|| String::with_capacity(raw_json.len() + 16));
        if i > last {
            buf.push_str(&raw_json[last..i]);
        }
        buf.push_str(rep);
        last = i + ch.len_utf8();
    }
    match out {
        Some(mut buf) => {
            if last < raw_json.len() {
                buf.push_str(&raw_json[last..]);
            }
            buf
        }
        None => raw_json.to_string(),
    }
}

fn render_text_preview_rows(text: &str, line_start: Option<u32>, line_end: Option<u32>) -> String {
    let mut rows = String::with_capacity(text.len() + text.len() / 2 + 64);
    for (idx, line) in text.split('\n').enumerate() {
        let ln = (idx + 1) as u32;
        let is_hl = match (line_start, line_end) {
            (Some(s), Some(e)) => ln >= s && ln <= e,
            (Some(s), None) => ln == s,
            _ => false,
        };
        let clean_line = line.strip_suffix('\r').unwrap_or(line);
        let _ = write!(rows, "<tr id=\"L{ln}\"");
        if is_hl {
            rows.push_str(" class=\"hl\"");
        }
        let _ = write!(
            rows,
            "><td class=\"ln\"><a href=\"#L{ln}\">{ln}</a></td><td class=\"code\">"
        );
        push_html_escaped(&mut rows, clean_line);
        rows.push_str("</td></tr>\n");
    }
    rows
}

#[allow(clippy::too_many_arguments)]
fn build_text_or_markdown_preview(
    category: FileCategory,
    canon: &Path,
    text: &str,
    line_start: Option<u32>,
    line_end: Option<u32>,
    truncated: bool,
    session_id: Option<&str>,
    host_badge: Option<&str>,
    etag: Option<String>,
) -> PreviewHttpPayload {
    let (html, csp) = match category {
        FileCategory::Markdown => (
            render_markdown_preview_html(
                canon, text, line_start, line_end, truncated, session_id, host_badge,
            ),
            MARKDOWN_PREVIEW_CSP,
        ),
        _ => (
            render_text_preview_html(
                canon, text, line_start, line_end, truncated, session_id, host_badge,
            ),
            TEXT_PREVIEW_CSP,
        ),
    };
    PreviewHttpPayload::Bytes {
        status: 200,
        content_type: "text/html; charset=utf-8",
        csp: Some(csp),
        content_disposition: None,
        accept_ranges: false,
        content_range: None,
        etag,
        body: html.into_bytes(),
    }
}

fn render_markdown_preview_html(
    canon: &Path,
    text: &str,
    line_start: Option<u32>,
    line_end: Option<u32>,
    truncated: bool,
    session_id: Option<&str>,
    host_badge: Option<&str>,
) -> String {
    let name = canon
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file.md");
    let full_path = canon.display().to_string();
    let enc_path = encode_uri_component(&full_path);
    let sid_q = session_id
        .filter(|s| !s.is_empty())
        .map(|id| format!("&session_id={}", encode_uri_component(id)))
        .unwrap_or_default();
    let host_prefix = host_badge
        .filter(|h| !h.is_empty())
        .map(|h| format!("[{}] ", escape_html(h)))
        .unwrap_or_default();
    let rows = render_text_preview_rows(text, line_start, line_end);
    let note = if truncated {
        format!(
            "<div class=\"note\">仅预览前 {} MiB 内容；如需查看完整文件请点击右上角「下载原文」。</div>",
            MAX_PREVIEW_TEXT_BYTES / (1024 * 1024)
        )
    } else {
        String::new()
    };
    let line_pill = match (line_start, line_end) {
        (Some(s), Some(e)) if e > s => format!(
            "<button type=\"button\" id=\"btn-line-jump\" class=\"mdp-pill mdp-line-pill\" title=\"在源码视图定位高亮行\">L{s}-L{e}</button>"
        ),
        (Some(s), _) => format!(
            "<button type=\"button\" id=\"btn-line-jump\" class=\"mdp-pill mdp-line-pill\" title=\"在源码视图定位高亮行\">L{s}</button>"
        ),
        _ => String::new(),
    };
    let payload_json = serde_json::json!({
        "text": text,
        "filePath": full_path,
        "sessionId": session_id.unwrap_or(""),
        "lineStart": line_start,
        "lineEnd": line_end,
        "truncated": truncated,
        "hostBadge": host_badge.unwrap_or(""),
    })
    .to_string();
    let safe_payload = escape_json_for_script_tag(&payload_json);

    format!(
        "<!doctype html><html lang=\"zh-CN\" data-lang=\"zh\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1\"><meta name=\"theme-color\" content=\"#FAF9F6\"><title>{}</title><link rel=\"icon\" type=\"image/svg+xml\" href=\"/assets/logo.svg\"><script src=\"/assets/theme-init.js\"></script><link rel=\"stylesheet\" href=\"/assets/md-preview.css\"></head><body><header class=\"mdp-hdr\"><div class=\"mdp-meta\"><div class=\"mdp-title\">{}{}</div><div class=\"mdp-path\">{}</div></div><div class=\"mdp-acts\"><div class=\"mdp-seg\" role=\"tablist\" aria-label=\"显示模式\"><button type=\"button\" role=\"tab\" id=\"btn-mode-read\" class=\"on\">阅读</button><button type=\"button\" role=\"tab\" id=\"btn-mode-raw\">源码</button></div>{line_pill}<button type=\"button\" id=\"btn-toc\" class=\"mdp-pill\" hidden>目录</button><button type=\"button\" id=\"btn-copy-raw\" class=\"mdp-pill\">复制原文</button><button type=\"button\" id=\"btn-theme\" class=\"mdp-pill mdp-theme-btn\" aria-label=\"切换明暗主题\">☀</button><a class=\"mdp-pill\" href=\"/api/files/view?path={}&download=1{}\">⬇ 下载</a></div></header>{note}<main id=\"md-stage\" class=\"mdp-stage\"><div class=\"mdp-layout\"><aside id=\"mdp-toc\" class=\"mdp-toc\" hidden></aside><article class=\"mdp-card\"><div id=\"md-fm-slot\"></div><div id=\"md-body\" class=\"md-body mdp-doc\"></div></article></div></main><section id=\"raw-pane\" class=\"mdp-raw\" hidden><table class=\"raw-table\"><tbody>{rows}</tbody></table></section><script type=\"application/json\" id=\"md-payload\">{safe_payload}</script><script type=\"module\" src=\"/assets/js/md_preview.js\"></script></body></html>",
        escape_html(name),
        host_prefix,
        escape_html(name),
        escape_html(&full_path),
        escape_html(&enc_path),
        escape_html(&sid_q),
    )
}

fn render_text_preview_html(
    canon: &Path,
    text: &str,
    line_start: Option<u32>,
    line_end: Option<u32>,
    truncated: bool,
    session_id: Option<&str>,
    host_badge: Option<&str>,
) -> String {
    let name = canon.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    let full_path = canon.display().to_string();
    let enc_path = encode_uri_component(&full_path);
    let sid_q = session_id
        .filter(|s| !s.is_empty())
        .map(|id| format!("&session_id={}", encode_uri_component(id)))
        .unwrap_or_default();
    let host_prefix = host_badge
        .filter(|h| !h.is_empty())
        .map(|h| format!("[{}] ", escape_html(h)))
        .unwrap_or_default();
    let rows = render_text_preview_rows(text, line_start, line_end);
    let note = if truncated {
        format!(
            "<div class=\"note\">仅预览前 {} MiB 内容；如需查看完整文件请点击右上角「下载原文」。</div>",
            MAX_PREVIEW_TEXT_BYTES / (1024 * 1024)
        )
    } else {
        String::new()
    };
    format!(
        "<!doctype html><html lang=\"zh-CN\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1\"><title>{}</title><style>{PREVIEW_STYLE}</style></head><body><header class=\"hdr\"><div><div class=\"title\">{}{}</div><div class=\"path\">{}</div></div><a class=\"btn\" href=\"/api/files/view?path={}&download=1{}\">⬇ 下载原文</a></header>{note}<table><tbody>{rows}</tbody></table></body></html>",
        escape_html(name),
        host_prefix,
        escape_html(name),
        escape_html(&full_path),
        escape_html(&enc_path),
        escape_html(&sid_q),
    )
}

fn render_directory_html(canon: &Path) -> Result<String, ApiError> {
    let mut entries: Vec<(bool, String, String, u64)> = Vec::new();
    let rd = std::fs::read_dir(canon)
        .map_err(|e| ApiError::internal(format!("read_dir {}: {e}", canon.display())))?;
    for entry in rd.flatten().take(500) {
        let p = entry.path();
        let meta = entry.metadata().ok();
        let is_dir = meta.as_ref().is_some_and(|m| m.is_dir());
        let size = meta.as_ref().map(|m| m.len()).unwrap_or(0);
        let nm = entry.file_name().to_string_lossy().into_owned();
        entries.push((is_dir, nm, p.to_string_lossy().into_owned(), size));
    }
    entries.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    Ok(render_directory_entries_html(
        &canon.display().to_string(),
        &entries,
        None,
        None,
    ))
}

fn render_directory_entries_html(
    full_path: &str,
    entries: &[(bool, String, String, u64)],
    session_id: Option<&str>,
    host_badge: Option<&str>,
) -> String {
    let name = Path::new(full_path)
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| !n.is_empty())
        .unwrap_or("/");
    let sid_q = session_id
        .filter(|s| !s.is_empty())
        .map(|id| format!("&session_id={}", encode_uri_component(id)))
        .unwrap_or_default();
    let host_prefix = host_badge
        .filter(|h| !h.is_empty())
        .map(|h| format!("[{}] ", escape_html(h)))
        .unwrap_or_default();
    let mut items = String::new();
    for (is_dir, nm, p, size) in entries {
        let enc = encode_uri_component(p);
        let icon = if *is_dir { "📁" } else { "📄" };
        let label = if *is_dir {
            format!("{nm}/")
        } else {
            nm.clone()
        };
        let sz = if *is_dir {
            "目录".to_string()
        } else {
            format!("{size} B")
        };
        items.push_str(&format!(
            "<li><span>{icon} <a href=\"/api/files/view?path={}{}\">{}</a></span><span class=\"path\">{sz}</span></li>\n",
            escape_html(&enc),
            escape_html(&sid_q),
            escape_html(&label)
        ));
    }
    format!(
        "<!doctype html><html lang=\"zh-CN\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1\"><title>{}</title><style>{PREVIEW_STYLE}</style></head><body><header class=\"hdr\"><div><div class=\"title\">📁 {}{}</div><div class=\"path\">{}</div></div></header><ul class=\"dir\">{items}</ul></body></html>",
        escape_html(name),
        host_prefix,
        escape_html(name),
        escape_html(full_path),
    )
}

fn encode_ssh_remote_authority(ssh_target: &str) -> String {
    let mut out = String::with_capacity(ssh_target.len());
    for &b in ssh_target.trim().as_bytes() {
        if matches!(
            b,
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'@'
        ) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

pub fn build_remote_ide_urls(
    ssh_target: &str,
    remote_path: &str,
    is_dir: bool,
    line_start: Option<u32>,
) -> Option<(String, String)> {
    let trimmed = ssh_target.trim();
    if trimmed.is_empty() || !remote_path.starts_with('/') {
        return None;
    }
    let auth = encode_ssh_remote_authority(trimmed);
    let enc_path = encode_uri_component(remote_path);
    let loc_suffix = if !is_dir {
        line_start.map(|ls| format!(":{ls}:1")).unwrap_or_default()
    } else {
        String::new()
    };
    let vscode = format!("vscode://vscode-remote/ssh-remote+{auth}{enc_path}{loc_suffix}");
    let cursor = format!("cursor://vscode-remote/ssh-remote+{auth}{enc_path}{loc_suffix}");
    Some((vscode, cursor))
}

fn find_synced_local_candidate(
    syncs: &[crate::sync::ManagedSyncRecord],
    host_id: &str,
    ssh_target: Option<&str>,
    remote_path: &str,
) -> Option<(PathBuf, Vec<PathBuf>)> {
    let clean_remote = remote_path.trim_end_matches('/');
    if clean_remote.is_empty() {
        return None;
    }
    let mut extra_roots = Vec::new();
    let mut matched_candidate: Option<PathBuf> = None;
    for rec in syncs {
        let host_ok = rec.host_id.as_str() == host_id
            || ssh_target.is_some_and(|t| !t.is_empty() && rec.ssh_target.trim() == t.trim());
        if !host_ok {
            continue;
        }
        let r_root = rec.remote_path.trim().trim_end_matches('/');
        let l_root = rec.local_path.trim().trim_end_matches('/');
        if r_root.is_empty() || l_root.is_empty() {
            continue;
        }
        extra_roots.push(PathBuf::from(l_root));
        if matched_candidate.is_none() {
            if clean_remote == r_root {
                matched_candidate = Some(PathBuf::from(l_root));
            } else if let Some(rel) = clean_remote.strip_prefix(r_root) {
                if let Some(rel_clean) = rel.strip_prefix('/') {
                    matched_candidate = Some(Path::new(l_root).join(rel_clean));
                }
            }
        }
    }
    matched_candidate.map(|c| (c, extra_roots))
}

impl Core {
    fn session_for_file(&self, session_id: Option<&str>) -> Option<SessionRecord> {
        let trimmed = session_id.map(str::trim).filter(|s| !s.is_empty())?;
        lock(&self.inner.state)
            .sessions
            .get(&SessionId::new(trimmed))
            .cloned()
    }

    pub async fn local_file_options(
        &self,
        raw_path: &str,
        session_id: Option<&str>,
    ) -> Result<LocalFileOptionsResponse, ApiError> {
        let session = self.session_for_file(session_id);
        if let Some(ref s) = session {
            if !s.is_local_host() {
                return self.remote_file_options(s, raw_path).await;
            }
        }

        let raw_owned = raw_path.to_string();
        let sid_owned = session_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        tokio::task::spawn_blocking(move || {
            let (canon, line_start, line_end) =
                resolve_allowed_local_path(&raw_owned, session.as_ref(), &[])?;
            let is_dir = canon.is_dir();
            let (cat, options) = detect_open_options(&canon, is_dir);
            let path_str = canon.to_string_lossy().into_owned();
            let name = canon
                .file_name()
                .and_then(|n| n.to_str())
                .filter(|n| !n.is_empty())
                .unwrap_or(&path_str)
                .to_string();

            let enc_path = encode_uri_component(&path_str);
            let sid_q = sid_owned
                .as_deref()
                .map(|id| format!("&session_id={}", encode_uri_component(id)))
                .unwrap_or_default();
            let mut line_q = String::new();
            let mut frag = String::new();
            if let Some(ls) = line_start {
                line_q.push_str(&format!("&line={ls}"));
                if let Some(le) = line_end.filter(|&e| e != ls) {
                    line_q.push_str(&format!("&end={le}"));
                }
                frag = format!("#L{ls}");
            }

            let view_url = cat
                .supports_new_tab_preview()
                .then(|| format!("/api/files/view?path={enc_path}{line_q}{sid_q}{frag}"));
            let download_url =
                (!is_dir).then(|| format!("/api/files/view?path={enc_path}&download=1{sid_q}"));

            Ok(LocalFileOptionsResponse {
                is_remote: false,
                host_id: None,
                host_display_name: None,
                ssh_target: None,
                path: path_str,
                name,
                is_dir,
                line_start,
                line_end,
                preview_kind: Some(cat.as_str().to_string()),
                view_url,
                download_url,
                vscode_remote_url: None,
                cursor_remote_url: None,
                synced_local_path: None,
                synced_options: Vec::new(),
                remote_note: None,
                options,
            })
        })
        .await
        .map_err(|e| ApiError::internal(format!("file options task join: {e}")))?
    }

    pub async fn open_local_file(
        &self,
        raw_path: &str,
        app_id: &str,
        session_id: Option<&str>,
    ) -> Result<(), ApiError> {
        let session = self.session_for_file(session_id);
        let mut extra_roots: Vec<PathBuf> = Vec::new();
        let mut local_session_ctx = session.clone();
        if let Some(ref s) = session {
            if !s.is_local_host() {
                let hid_str = s.effective_host_id().to_string();
                let ssh_target = self.resolve_host_ssh_target(&hid_str);
                let syncs: Vec<_> = lock(&self.inner.state).syncs.values().cloned().collect();
                for rec in &syncs {
                    let host_ok = rec.host_id.as_str() == hid_str
                        || ssh_target
                            .as_deref()
                            .is_some_and(|t| !t.is_empty() && rec.ssh_target.trim() == t.trim());
                    if host_ok {
                        let l_root = rec.local_path.trim().trim_end_matches('/');
                        if !l_root.is_empty() {
                            extra_roots.push(PathBuf::from(l_root));
                        }
                    }
                }
                if extra_roots.is_empty() {
                    return Err(ApiError::bad_request(format!(
                        "session {} runs on remote host {}; local desktop open requires a synced local mirror",
                        s.session_id, hid_str
                    )));
                }
                local_session_ctx = None;
            }
        }
        let raw_owned = raw_path.to_string();
        let app_owned = app_id.to_string();
        tokio::task::spawn_blocking(move || {
            let (canon, line_start, _) =
                resolve_allowed_local_path(&raw_owned, local_session_ctx.as_ref(), &extra_roots)?;
            open_local_path_with_app(&canon, &app_owned, line_start)
        })
        .await
        .map_err(|e| ApiError::internal(format!("file open task join: {e}")))?
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn preview_local_file(
        &self,
        raw_path: &str,
        session_id: Option<&str>,
        line: Option<u32>,
        end: Option<u32>,
        download: bool,
        raw_inline: bool,
        range_header: Option<String>,
    ) -> Result<PreviewHttpPayload, ApiError> {
        let session = self.session_for_file(session_id);
        if let Some(ref s) = session {
            if !s.is_local_host() {
                return self
                    .preview_remote_file(
                        s,
                        raw_path,
                        line,
                        end,
                        download,
                        raw_inline,
                        range_header.as_deref(),
                    )
                    .await;
            }
        }
        let raw_owned = raw_path.to_string();
        let sid_owned = session_id.map(str::to_string);
        tokio::task::spawn_blocking(move || {
            let (canon, frag_s, frag_e) =
                resolve_allowed_local_path(&raw_owned, session.as_ref(), &[])?;
            let eff_s = line.or(frag_s);
            let eff_e = end.or(frag_e).or(eff_s);
            build_preview_response(
                &canon,
                eff_s,
                eff_e,
                download,
                raw_inline,
                sid_owned.as_deref(),
                range_header.as_deref(),
            )
        })
        .await
        .map_err(|e| ApiError::internal(format!("file preview task join: {e}")))?
    }

    /// Strict MCP workspace file reader (`read_session_file`) confined to `session.git_root` / `session.cwd`.
    pub async fn read_session_file(
        &self,
        sid: &SessionId,
        raw_path: &str,
        line_start: Option<usize>,
        line_end: Option<usize>,
        max_bytes: Option<usize>,
    ) -> Result<SessionFileReadResponse, ApiError> {
        let session = {
            let st = lock(&self.inner.state);
            st.sessions
                .get(sid)
                .cloned()
                .ok_or_else(|| ApiError::not_found(format!("session {sid}")))?
        };
        let eff_max_bytes = max_bytes
            .unwrap_or(MAX_SESSION_FILE_READ_BYTES)
            .clamp(1, MAX_SESSION_FILE_READ_BYTES);
        let host_id = session.effective_host_id().to_string();

        if session.is_local_host() {
            let sid_owned = sid.clone();
            let raw_owned = raw_path.to_string();
            return tokio::task::spawn_blocking(move || {
                let (canon, frag_s, frag_e) =
                    resolve_strict_session_file_path(&raw_owned, &session)?;
                let eff_start = line_start.or(frag_s);
                let eff_end = line_end.or(frag_e);
                let (file, fmeta) = open_regular_file_nofollow(&canon)?;
                let total_bytes = fmeta.len();
                let sliced = slice_reader_lines(
                    file,
                    total_bytes,
                    eff_start,
                    eff_end,
                    eff_max_bytes,
                    MAX_SESSION_FILE_SCAN_BYTES,
                )?;
                Ok(SessionFileReadResponse {
                    session_id: sid_owned,
                    host_id,
                    path: raw_owned,
                    canonical_path: canon.display().to_string(),
                    line_start: sliced.line_start,
                    line_end: sliced.line_end,
                    total_lines: sliced.total_lines,
                    total_bytes: Some(total_bytes),
                    truncated: sliced.truncated,
                    content: sliced.content,
                })
            })
            .await
            .map_err(|e| ApiError::internal(format!("session file read task join: {e}")))?;
        }

        let hid = starfane_proto::HostId::new(&host_id);
        let provider = self
            .inner
            .remote_nodes
            .get(&hid)
            .cloned()
            .ok_or_else(|| ApiError::not_found(format!("unknown remote host {host_id}")))?;
        provider
            .read_session_file(&session, raw_path, line_start, line_end, eff_max_bytes)
            .await
    }

    fn remote_extra_roots(s: &SessionRecord) -> Vec<String> {
        let mut roots = Vec::new();
        if let Some(ref cwd) = s.cwd {
            if !cwd.trim().is_empty() {
                roots.push(cwd.trim().to_string());
            }
        }
        if let Some(ref gr) = s.git_root {
            if !gr.trim().is_empty() && !roots.iter().any(|r| r == gr.trim()) {
                roots.push(gr.trim().to_string());
            }
        }
        roots
    }

    fn resolve_host_ssh_target(&self, host_id: &str) -> Option<String> {
        let hid = starfane_proto::HostId::new(host_id);
        if let Some(p) = self.inner.remote_nodes.get(&hid) {
            if let Some(t) = p.ssh_target_hint() {
                if !t.trim().is_empty() {
                    return Some(t.trim().to_string());
                }
            }
        }
        self.inner
            .cfg
            .nodes
            .iter()
            .find(|n| n.id == host_id && !n.ssh_target.trim().is_empty())
            .map(|n| n.ssh_target.trim().to_string())
    }

    async fn remote_file_options(
        &self,
        s: &SessionRecord,
        raw_path: &str,
    ) -> Result<LocalFileOptionsResponse, ApiError> {
        let parsed = parse_local_file_ref(raw_path)?;
        let raw_str = parsed.path.to_string_lossy().into_owned();
        let hid_str = s.effective_host_id().to_string();
        let hid = starfane_proto::HostId::new(&hid_str);
        let ssh_target = self.resolve_host_ssh_target(&hid_str);
        let roots = Self::remote_extra_roots(s);

        let mut eff_path = raw_str.clone();
        let mut is_dir = false;
        let mut preview_kind: Option<String> = None;
        let mut view_url: Option<String> = None;
        let mut download_url: Option<String> = None;
        let mut remote_note: Option<String> = None;

        if let Some(provider) = self.inner.remote_nodes.get(&hid).cloned() {
            match provider
                .read_remote_file(&raw_str, &roots, 0, 512, false)
                .await
            {
                Ok(stat) => {
                    if !stat.canonical_path.is_empty() {
                        eff_path = stat.canonical_path;
                    }
                    is_dir = stat.is_dir;
                    let (cat, _) =
                        classify_path_with_sample(Path::new(&eff_path), is_dir, Some(&stat.data));
                    preview_kind = Some(cat.as_str().to_string());

                    let enc_path = encode_uri_component(&eff_path);
                    let sid_q = format!(
                        "&session_id={}",
                        encode_uri_component(s.session_id.as_str())
                    );
                    let mut line_q = String::new();
                    let mut frag = String::new();
                    if let Some(ls) = parsed.line_start {
                        line_q.push_str(&format!("&line={ls}"));
                        if let Some(le) = parsed.line_end.filter(|&e| e != ls) {
                            line_q.push_str(&format!("&end={le}"));
                        }
                        frag = format!("#L{ls}");
                    }
                    if cat.supports_new_tab_preview() {
                        view_url = Some(format!(
                            "/api/files/view?path={enc_path}{line_q}{sid_q}{frag}"
                        ));
                    }
                    if !is_dir && stat.total_size <= MAX_REMOTE_TRANSFER_BYTES {
                        download_url =
                            Some(format!("/api/files/view?path={enc_path}&download=1{sid_q}"));
                    } else if !is_dir {
                        remote_note = Some(format!(
                            "远端文件较大（{} MiB），建议通过 Remote-SSH 或复制 scp 命令下载",
                            stat.total_size / (1024 * 1024)
                        ));
                    }
                }
                Err(e) if e.code == ErrorCode::GateRejected => {
                    return Err(e);
                }
                Err(e) if e.code == ErrorCode::NotFound => {
                    remote_note = Some(
                        "远端路径当前不存在或尚未落盘，仍可复制路径或在 Remote-SSH 中打开"
                            .to_string(),
                    );
                }
                Err(e) if e.code == ErrorCode::Conflict => {
                    remote_note = Some(
                        "该远端节点暂不支持在线流式预览，可使用 Remote-SSH 或复制路径".to_string(),
                    );
                }
                Err(e) => {
                    remote_note = Some(format!(
                        "远端探测暂不可用（{}），仍可使用下方打开/复制方式",
                        e.message
                    ));
                }
            }
        }

        let (vscode_remote_url, cursor_remote_url) = ssh_target
            .as_deref()
            .and_then(|t| build_remote_ide_urls(t, &eff_path, is_dir, parsed.line_start))
            .map(|(v, c)| (Some(v), Some(c)))
            .unwrap_or((None, None));

        let syncs: Vec<_> = lock(&self.inner.state).syncs.values().cloned().collect();
        let (synced_local_path, synced_options) = if let Some((cand, extra)) =
            find_synced_local_candidate(&syncs, &hid_str, ssh_target.as_deref(), &eff_path)
        {
            let cand_str = cand.to_string_lossy().into_owned();
            tokio::task::spawn_blocking(move || {
                match resolve_allowed_local_path(&cand_str, None, &extra) {
                    Ok((local_canon, _, _)) => {
                        let (_, opts) = detect_open_options(&local_canon, local_canon.is_dir());
                        (Some(local_canon.to_string_lossy().into_owned()), opts)
                    }
                    Err(_) => (None, Vec::new()),
                }
            })
            .await
            .unwrap_or((None, Vec::new()))
        } else {
            (None, Vec::new())
        };

        let name = Path::new(&eff_path)
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|n| !n.is_empty())
            .unwrap_or(&eff_path)
            .to_string();

        Ok(LocalFileOptionsResponse {
            is_remote: true,
            host_id: Some(hid_str),
            host_display_name: s.host_display_name.clone(),
            ssh_target,
            path: eff_path,
            name,
            is_dir,
            line_start: parsed.line_start,
            line_end: parsed.line_end,
            preview_kind,
            view_url,
            download_url,
            vscode_remote_url,
            cursor_remote_url,
            synced_local_path,
            synced_options,
            remote_note,
            options: Vec::new(),
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn preview_remote_file(
        &self,
        s: &SessionRecord,
        raw_path: &str,
        line: Option<u32>,
        end: Option<u32>,
        download: bool,
        raw_inline: bool,
        range_header: Option<&str>,
    ) -> Result<PreviewHttpPayload, ApiError> {
        let parsed = parse_local_file_ref(raw_path)?;
        let raw_str = parsed.path.to_string_lossy().into_owned();
        let eff_s = line.or(parsed.line_start);
        let eff_e = end.or(parsed.line_end).or(eff_s);
        let hid_str = s.effective_host_id().to_string();
        let hid = starfane_proto::HostId::new(&hid_str);
        let provider = self
            .inner
            .remote_nodes
            .get(&hid)
            .cloned()
            .ok_or_else(|| ApiError::not_found(format!("unknown remote host {hid_str}")))?;
        let roots = Self::remote_extra_roots(s);
        let host_badge = s.host_display_name.as_deref().unwrap_or(&hid_str);
        let sid_str = s.session_id.as_str();

        // Fast 1-round-trip path for non-download known text/code/markdown files without Range header.
        let ext_cat = classify_path_with_sample(&parsed.path, false, Some(b"a")).0;
        let is_known_ext_text = parsed.path.extension().is_some()
            && !(raw_inline && is_svg_path(&parsed.path))
            && matches!(ext_cat, FileCategory::Markdown | FileCategory::CodeOrText);
        if !download && range_header.is_none() && is_known_ext_text {
            let read = provider
                .read_remote_file(&raw_str, &roots, 0, MAX_PREVIEW_TEXT_BYTES, true)
                .await?;
            if read.is_dir {
                let entries: Vec<(bool, String, String, u64)> = read
                    .entries
                    .into_iter()
                    .map(|e| (e.is_dir, e.name, e.path, e.size))
                    .collect();
                let html = render_directory_entries_html(
                    &read.canonical_path,
                    &entries,
                    Some(sid_str),
                    Some(host_badge),
                );
                return Ok(PreviewHttpPayload::Bytes {
                    status: 200,
                    content_type: "text/html; charset=utf-8",
                    csp: Some("default-src 'none'; style-src 'unsafe-inline'; base-uri 'none'; frame-ancestors 'self'"),
                    content_disposition: None,
                    accept_ranges: false,
                    content_range: None,
                    etag: None,
                    body: html.into_bytes(),
                });
            }
            let truncated = read.total_size > MAX_PREVIEW_TEXT_BYTES as u64;
            let text = String::from_utf8_lossy(&read.data);
            return Ok(build_text_or_markdown_preview(
                ext_cat,
                Path::new(&read.canonical_path),
                &text,
                eff_s,
                eff_e,
                truncated,
                Some(sid_str),
                Some(host_badge),
                None,
            ));
        }

        // Probe metadata (+ directory entries or 512B sample).
        let stat = provider
            .read_remote_file(&raw_str, &roots, 0, 512, true)
            .await?;
        if stat.is_dir {
            let entries: Vec<(bool, String, String, u64)> = stat
                .entries
                .into_iter()
                .map(|e| (e.is_dir, e.name, e.path, e.size))
                .collect();
            let html = render_directory_entries_html(
                &stat.canonical_path,
                &entries,
                Some(sid_str),
                Some(host_badge),
            );
            return Ok(PreviewHttpPayload::Bytes {
                status: 200,
                content_type: "text/html; charset=utf-8",
                csp: Some("default-src 'none'; style-src 'unsafe-inline'; base-uri 'none'; frame-ancestors 'self'"),
                content_disposition: None,
                accept_ranges: false,
                content_range: None,
                etag: None,
                body: html.into_bytes(),
            });
        }

        let canon_path = Path::new(&stat.canonical_path);
        let (cat, mime) = classify_path_with_sample(canon_path, false, Some(&stat.data));
        let total_len = stat.total_size;
        let file_name = canon_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("file");

        if let Some(rng) = range_header {
            if total_len == 0 {
                return Ok(PreviewHttpPayload::RangeNotSatisfiable { total_len: 0 });
            }
            let Some((start, end_byte)) = parse_http_range(rng, total_len) else {
                return Ok(PreviewHttpPayload::RangeNotSatisfiable { total_len });
            };
            let slice_len = (end_byte - start + 1).min(MAX_RANGE_SLICE_BYTES) as usize;
            let slice_read = provider
                .read_remote_file(&stat.canonical_path, &roots, start, slice_len, false)
                .await?;
            let actual_len = slice_read.data.len();
            if actual_len == 0 {
                return Ok(PreviewHttpPayload::RangeNotSatisfiable { total_len });
            }
            let actual_end = start + (actual_len as u64) - 1;
            let eff_mime = if download || cat == FileCategory::Binary {
                "application/octet-stream"
            } else {
                mime
            };
            return Ok(PreviewHttpPayload::Bytes {
                status: 206,
                content_type: eff_mime,
                csp: None,
                content_disposition: None,
                accept_ranges: true,
                content_range: Some(format!("bytes {start}-{actual_end}/{total_len}")),
                etag: None,
                body: slice_read.data,
            });
        }

        if download || cat == FileCategory::Binary {
            if total_len > MAX_REMOTE_TRANSFER_BYTES {
                return Err(ApiError::bad_request(format!(
                    "远端文件较大（{} MiB），请复制 scp 命令拉取到本地查看",
                    total_len / (1024 * 1024)
                )));
            }
            let bytes = if total_len <= stat.data.len() as u64 {
                stat.data
            } else {
                provider
                    .read_remote_file(&stat.canonical_path, &roots, 0, total_len as usize, false)
                    .await?
                    .data
            };
            let disp = format!(
                "attachment; filename=\"{}\"",
                sanitize_header_filename(file_name)
            );
            return Ok(PreviewHttpPayload::Bytes {
                status: 200,
                content_type: "application/octet-stream",
                csp: None,
                content_disposition: Some(disp),
                accept_ranges: true,
                content_range: None,
                etag: None,
                body: bytes,
            });
        }

        if raw_inline && is_svg_path(canon_path) {
            if total_len > MAX_REMOTE_TRANSFER_BYTES {
                return Err(ApiError::bad_request(format!(
                    "远端文件较大（{} MiB），请复制 scp 命令拉取到本地查看",
                    total_len / (1024 * 1024)
                )));
            }
            let bytes = if total_len <= stat.data.len() as u64 {
                stat.data
            } else {
                provider
                    .read_remote_file(&stat.canonical_path, &roots, 0, total_len as usize, false)
                    .await?
                    .data
            };
            return Ok(PreviewHttpPayload::Bytes {
                status: 200,
                content_type: "image/svg+xml",
                csp: Some(RAW_SVG_CSP),
                content_disposition: None,
                accept_ranges: false,
                content_range: None,
                etag: None,
                body: bytes,
            });
        }

        match cat {
            FileCategory::Image | FileCategory::Video | FileCategory::Audio | FileCategory::Pdf => {
                if total_len > MAX_REMOTE_TRANSFER_BYTES {
                    let slice_len = MAX_RANGE_SLICE_BYTES as usize;
                    let slice_read = provider
                        .read_remote_file(&stat.canonical_path, &roots, 0, slice_len, false)
                        .await?;
                    let actual_end = (slice_read.data.len() as u64).saturating_sub(1);
                    return Ok(PreviewHttpPayload::Bytes {
                        status: 206,
                        content_type: mime,
                        csp: None,
                        content_disposition: None,
                        accept_ranges: true,
                        content_range: Some(format!("bytes 0-{actual_end}/{total_len}")),
                        etag: None,
                        body: slice_read.data,
                    });
                }
                let bytes = if total_len <= stat.data.len() as u64 {
                    stat.data
                } else {
                    provider
                        .read_remote_file(
                            &stat.canonical_path,
                            &roots,
                            0,
                            total_len as usize,
                            false,
                        )
                        .await?
                        .data
                };
                Ok(PreviewHttpPayload::Bytes {
                    status: 200,
                    content_type: mime,
                    csp: None,
                    content_disposition: None,
                    accept_ranges: true,
                    content_range: None,
                    etag: None,
                    body: bytes,
                })
            }
            cat @ (FileCategory::Markdown | FileCategory::CodeOrText) => {
                let want = (total_len as usize).min(MAX_PREVIEW_TEXT_BYTES);
                let bytes = if want <= stat.data.len() {
                    stat.data[..want].to_vec()
                } else {
                    provider
                        .read_remote_file(&stat.canonical_path, &roots, 0, want, false)
                        .await?
                        .data
                };
                let truncated = total_len > MAX_PREVIEW_TEXT_BYTES as u64;
                let text = String::from_utf8_lossy(&bytes);
                Ok(build_text_or_markdown_preview(
                    cat,
                    canon_path,
                    &text,
                    eff_s,
                    eff_e,
                    truncated,
                    Some(sid_str),
                    Some(host_badge),
                    None,
                ))
            }
            FileCategory::Dir | FileCategory::Binary => unreachable!(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_file_urls_percent_encoding_and_line_ranges() {
        let r = parse_local_file_ref("file:///tmp/my%20file.md#L12-L34").unwrap();
        assert_eq!(r.path, PathBuf::from("/tmp/my file.md"));
        assert_eq!(r.line_start, Some(12));
        assert_eq!(r.line_end, Some(34));

        let single = parse_local_file_ref("file://localhost/tmp/test.rs#L7").unwrap();
        assert_eq!(single.path, PathBuf::from("/tmp/test.rs"));
        assert_eq!(single.line_start, Some(7));
        assert_eq!(single.line_end, Some(7));

        assert!(parse_local_file_ref("file://remote-host/etc/passwd").is_err());
        assert!(parse_local_file_ref("http://example.com/a").is_err());
        assert!(parse_local_file_ref("relative/path.txt").is_err());
        assert!(parse_local_file_ref("").is_err());
    }

    #[test]
    fn enforces_boundary_whitelist_escaping_and_http_ranges() {
        let dir = std::env::temp_dir().join(format!("starfane_local_files_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let ok_file = dir.join("sample.html");
        std::fs::write(&ok_file, "line1 <script>alert(1)</script>\nline2 ok").unwrap();

        let (canon, l1, l2) = resolve_allowed_local_path(
            &format!("file://{}#L2", ok_file.display()),
            None,
            std::slice::from_ref(&dir),
        )
        .unwrap();
        assert_eq!(l1, Some(2));
        assert_eq!(l2, Some(2));

        // Non-existent file -> NotFound; outside boundary (/etc/passwd) -> Forbidden.
        let miss_err =
            resolve_allowed_local_path("/tmp/definitely_missing_starfane_file_12345", None, &[])
                .unwrap_err();
        assert_eq!(miss_err.code, ErrorCode::NotFound);

        if Path::new("/etc/passwd").exists() {
            let forb = resolve_allowed_local_path("/etc/passwd", None, &[]).unwrap_err();
            assert_eq!(forb.code, ErrorCode::GateRejected);
        }

        // Non-whitelisted app ID is strictly rejected.
        let bad_app = open_local_path_with_app(&canon, "rm -rf /", None).unwrap_err();
        assert_eq!(bad_app.code, ErrorCode::BadRequest);

        // .html file MUST render as escaped code preview with CSP, never active HTML.
        let payload = build_preview_response(&canon, l1, l2, false, false, None, None).unwrap();
        match payload {
            PreviewHttpPayload::Bytes {
                status, csp, body, ..
            } => {
                assert_eq!(status, 200);
                assert!(csp.is_some());
                let html = String::from_utf8(body).unwrap();
                assert!(html.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
                assert!(!html.contains("<script>alert(1)"));
                assert!(html.contains("<tr id=\"L2\" class=\"hl\">"));
            }
            PreviewHttpPayload::RangeNotSatisfiable { .. }
            | PreviewHttpPayload::FileStream { .. } => panic!("unexpected non-bytes payload"),
        }

        // HTTP Range math.
        assert_eq!(parse_http_range("bytes=0-99", 500), Some((0, 99)));
        assert_eq!(parse_http_range("bytes=100-", 500), Some((100, 499)));
        assert_eq!(parse_http_range("bytes=-50", 500), Some((450, 499)));
        assert_eq!(parse_http_range("bytes=500-600", 500), None);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn builds_remote_ide_urls_and_resolves_synced_local_mirrors() {
        let (vs, cur) = build_remote_ide_urls(
            "xiling@mac-xiling",
            "/Users/xiling/Work/my repo/src/main.rs",
            false,
            Some(42),
        )
        .unwrap();
        assert_eq!(
            vs,
            "vscode://vscode-remote/ssh-remote+xiling@mac-xiling/Users/xiling/Work/my%20repo/src/main.rs:42:1"
        );
        assert_eq!(
            cur,
            "cursor://vscode-remote/ssh-remote+xiling@mac-xiling/Users/xiling/Work/my%20repo/src/main.rs:42:1"
        );

        let (vs_dir, _) =
            build_remote_ide_urls("mac-xiling", "/Users/xiling/Work/IELTS", true, Some(10))
                .unwrap();
        assert_eq!(
            vs_dir,
            "vscode://vscode-remote/ssh-remote+mac-xiling/Users/xiling/Work/IELTS"
        );

        let sync_rec = crate::sync::ManagedSyncRecord {
            id: "sync-1".into(),
            session_id: SessionId::new("mac-xiling:s1"),
            host_id: starfane_proto::HostId::new("mac-xiling"),
            ssh_target: "mac-xiling".into(),
            local_path: "/Users/wujie/mirrors/IELTS".into(),
            remote_path: "/Users/xiling/Work/IELTS".into(),
            created_ms: 1,
            paused_by_suspend: false,
            workspace_host: None,
            workspace_group: None,
        };
        let (cand, roots) = find_synced_local_candidate(
            std::slice::from_ref(&sync_rec),
            "mac-xiling",
            Some("mac-xiling"),
            "/Users/xiling/Work/IELTS/web/server.mjs",
        )
        .unwrap();
        assert_eq!(
            cand,
            PathBuf::from("/Users/wujie/mirrors/IELTS/web/server.mjs")
        );
        assert_eq!(roots, vec![PathBuf::from("/Users/wujie/mirrors/IELTS")]);
        assert!(find_synced_local_candidate(
            std::slice::from_ref(&sync_rec),
            "mac-xiling",
            Some("mac-xiling"),
            "/Users/xiling/Work/IELTS_other/a.txt",
        )
        .is_none());
    }

    #[test]
    fn strict_session_file_reader_enforces_confinement_denylist_fifo_binary_and_slicing() {
        use starfane_proto::{AgentKind, Confidence, PaneResolution, SessionState};
        use std::os::unix::fs::symlink;

        let base = std::env::temp_dir().join(format!(
            "starfane-strict-read-{}-{}",
            std::process::id(),
            starfane_proto::id::now_ms()
        ));
        let ws = base.join("repo");
        let outside = base.join("outside");
        std::fs::create_dir_all(ws.join("src")).unwrap();
        std::fs::create_dir_all(ws.join(".ssh")).unwrap();
        std::fs::create_dir_all(ws.join(".config/starfane")).unwrap();
        std::fs::create_dir_all(ws.join(".local/share/starfane")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        std::fs::write(ws.join("src/lib.rs"), "line1\nline2\nline3\n").unwrap();
        std::fs::write(ws.join(".ssh/id_ed25519"), "SECRET_KEY\n").unwrap();
        std::fs::write(ws.join(".config/starfane/auth.json"), "{}\n").unwrap();
        std::fs::write(ws.join(".local/share/starfane/state.json"), "{}\n").unwrap();
        std::fs::write(ws.join("web.token"), "tok\n").unwrap();
        std::fs::write(ws.join("starfane.toml"), "secret=1\n").unwrap();
        std::fs::write(outside.join("secret.txt"), "outside\n").unwrap();
        std::fs::write(ws.join("bin.dat"), b"hello\x00world").unwrap();
        symlink(outside.join("secret.txt"), ws.join("escape_link.txt")).unwrap();

        // > 200 KiB file so we verify line-range slicing works past 128 KiB.
        let mut big = String::new();
        for i in 1..=5000 {
            big.push_str(&format!(
                "row-{i:05}-padding-for-over-128kb-offset-testing\n"
            ));
        }
        assert!(big.len() > 200 * 1024);
        std::fs::write(ws.join("src/big.log"), &big).unwrap();

        let session = SessionRecord {
            session_id: SessionId::new("s-strict"),
            agent: AgentKind::Claude,
            custom_agent: None,
            pane: None,
            pane_resolution: PaneResolution::Unknown,
            cwd: Some(ws.to_string_lossy().into_owned()),
            git_root: Some(ws.to_string_lossy().into_owned()),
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
            tmux_label: None,
            discovered_only: false,
            transcript_path: None,
            metrics: None,
            host_id: None,
            host_display_name: None,
            mux_kind: None,
            resume_id: None,
            suspended_at_ms: None,
            recovery: None,
            service_tier: None,
            agy_orchestrator: None,
        };

        // 1. Relative path + #L2-L3 fragment works.
        let (canon, fs, fe) =
            resolve_strict_session_file_path("src/lib.rs#L2-L3", &session).unwrap();
        let (f, meta) = open_regular_file_nofollow(&canon).unwrap();
        let sliced = slice_reader_lines(
            f,
            meta.len(),
            fs,
            fe,
            MAX_SESSION_FILE_READ_BYTES,
            MAX_SESSION_FILE_SCAN_BYTES,
        )
        .unwrap();
        assert_eq!(sliced.line_start, 2);
        assert_eq!(sliced.line_end, 3);
        assert_eq!(sliced.total_lines, Some(3));
        assert!(!sliced.truncated);
        assert_eq!(sliced.content, "line2\nline3\n");

        // 2. Absolute path inside workspace works.
        assert!(resolve_strict_session_file_path(
            ws.join("src/lib.rs").to_str().unwrap(),
            &session
        )
        .is_ok());

        // 3. Path traversal & symlink escape blocked (`GateRejected`).
        for bad in [
            "../outside/secret.txt",
            "../../.ssh/id_ed25519",
            outside.join("secret.txt").to_str().unwrap(),
            "escape_link.txt",
            "~/secret.txt",
        ] {
            let err = resolve_strict_session_file_path(bad, &session).unwrap_err();
            assert_eq!(
                err.code,
                ErrorCode::GateRejected,
                "expected GateRejected for {bad}"
            );
        }

        // 4. Hard denylist blocks sensitive paths even inside workspace root.
        for denied in [
            ".ssh/id_ed25519",
            ".config/starfane/auth.json",
            ".local/share/starfane/state.json",
            "web.token",
            "starfane.toml",
            ".AWS/credentials",
        ] {
            let err = resolve_strict_session_file_path(denied, &session).unwrap_err();
            assert_eq!(
                err.code,
                ErrorCode::GateRejected,
                "expected GateRejected for {denied}"
            );
        }

        // 5. Binary NUL rejection.
        let (bin_canon, _, _) = resolve_strict_session_file_path("bin.dat", &session).unwrap();
        let (bf, bmeta) = open_regular_file_nofollow(&bin_canon).unwrap();
        let bin_err = slice_reader_lines(
            bf,
            bmeta.len(),
            Some(1),
            None,
            MAX_SESSION_FILE_READ_BYTES,
            MAX_SESSION_FILE_SCAN_BYTES,
        )
        .unwrap_err();
        assert_eq!(bin_err.code, ErrorCode::BadRequest);

        // 6. FIFO hang prevention (stat before open).
        let fifo = ws.join("pipe.fifo");
        let fifo_ok = Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .is_ok_and(|s| s.success());
        if fifo_ok {
            let (fc, _, _) = resolve_strict_session_file_path("pipe.fifo", &session).unwrap();
            let fifo_err = open_regular_file_nofollow(&fc).unwrap_err();
            assert_eq!(fifo_err.code, ErrorCode::BadRequest);
        }

        // 7. Line-range slicing past 128 KiB (`rows 4500..=4502`).
        let (big_canon, _, _) = resolve_strict_session_file_path("src/big.log", &session).unwrap();
        let (big_f, big_meta) = open_regular_file_nofollow(&big_canon).unwrap();
        let big_slice = slice_reader_lines(
            big_f,
            big_meta.len(),
            Some(4500),
            Some(4502),
            MAX_SESSION_FILE_READ_BYTES,
            MAX_SESSION_FILE_SCAN_BYTES,
        )
        .unwrap();
        assert_eq!(big_slice.line_start, 4500);
        assert_eq!(big_slice.line_end, 4502);
        assert_eq!(big_slice.total_lines, Some(5000));
        assert!(!big_slice.truncated);
        assert!(big_slice.content.contains("row-04500-"));
        assert!(big_slice.content.contains("row-04502-"));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn markdown_preview_html_escapes_script_payload_and_preserves_raw_highlights() {
        let md = "# Title\nLook </script><script>alert(1)</script> line2\n";
        let html = render_markdown_preview_html(
            Path::new("/tmp/ws/data-card-3d.md"),
            md,
            Some(2),
            None,
            false,
            Some("sess-1"),
            Some("mac-xiling"),
        );
        assert!(html.contains("/assets/js/md_preview.js"));
        assert!(html.contains("/assets/md-preview.css"));
        assert!(html.contains("id=\"L2\" class=\"hl\""));
        assert!(html.contains("&lt;/script&gt;"));
        assert!(!html.contains("</script><script>alert(1)</script>"));
        assert!(html.contains("\\u003c/script\\u003e"));
        assert!(MARKDOWN_PREVIEW_CSP.contains("img-src 'self' data: https: http:"));
        assert!(MARKDOWN_PREVIEW_CSP.contains("script-src 'self'"));
    }

    #[test]
    fn svg_preview_defaults_to_escaped_html_and_raw_inline_serves_sandboxed_svg() {
        let base = std::env::temp_dir().join(format!(
            "starfane-svg-preview-{}-{}",
            std::process::id(),
            starfane_proto::id::now_ms()
        ));
        std::fs::create_dir_all(&base).unwrap();
        let svg_path = base.join("diagram.svg");
        let md_path = base.join("doc.md");
        std::fs::write(
            &svg_path,
            "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"10\" height=\"10\"><script>alert(1)</script><rect width=\"10\" height=\"10\"/></svg>",
        )
        .unwrap();
        std::fs::write(&md_path, "# Hi\n\n![d](./diagram.svg)\n").unwrap();

        let code_payload =
            build_preview_response(&svg_path, None, None, false, false, None, None).unwrap();
        match code_payload {
            PreviewHttpPayload::Bytes {
                status,
                content_type,
                body,
                ..
            } => {
                assert_eq!(status, 200);
                assert_eq!(content_type, "text/html; charset=utf-8");
                let body_s = String::from_utf8(body).unwrap();
                assert!(body_s.contains("&lt;svg"));
            }
            _ => panic!("expected bytes payload"),
        }

        let raw_payload =
            build_preview_response(&svg_path, None, None, false, true, None, None).unwrap();
        match raw_payload {
            PreviewHttpPayload::Bytes {
                status,
                content_type,
                csp,
                body,
                ..
            } => {
                assert_eq!(status, 200);
                assert_eq!(content_type, "image/svg+xml");
                assert!(csp.unwrap_or("").contains("sandbox"));
                assert!(String::from_utf8(body).unwrap().contains("<svg"));
            }
            _ => panic!("expected bytes payload"),
        }

        let md_payload =
            build_preview_response(&md_path, None, None, false, false, Some("sess-x"), None)
                .unwrap();
        match md_payload {
            PreviewHttpPayload::Bytes { csp, body, .. } => {
                assert_eq!(csp, Some(MARKDOWN_PREVIEW_CSP));
                let body_s = String::from_utf8(body).unwrap();
                assert!(body_s.contains("\"sessionId\":\"sess-x\""));
            }
            _ => panic!("expected bytes payload"),
        }

        let _ = std::fs::remove_dir_all(&base);
    }
}
