//! Cross-host session migration engine (Native state rewrite + Handoff fallback).
//!
//! Supports migrating `Claude`, `Codex`, and `AGY` sessions across `local`, `ssh`,
//! and `ssh_target`-enabled `peer` nodes (plus `Handoff` fallback for HTTP-only
//! `peer` nodes):
//! - Pure-Rust Protobuf wire-format rewriter (`pb_rewrite`) for AGY `conversations/<cid>.db`
//!   and `conversation_summaries.db` (`raw_summary`), strictly fail-closed.
//! - Line-by-line JSONL rewriters for Claude (`cwd`/`projectPath`) and Codex
//!   (`session_meta.payload.cwd` / `runtime_workspace_roots`) that never touch assistant prose.
//! - Hardened `rsync -az` wrapper reusing `SshExec::build_ssh_base_args` (never `--delete`),
//!   preserving `.git` by default and staging `ssh <-> ssh` via a temporary directory on Hub.
//! - 5-stage async migration orchestrator (`Preflight` -> `SuspendSource` -> `SyncCode` ->
//!   `TransferState` -> `LaunchTarget` -> `VerifyTarget`) preserving the source session as
//!   `Suspended`.

use crate::config::{NodeConfig, NodeKindConfig, StarfaneConfig};
use crate::core::discover::{legacy_session_id, next_sequential_window_name};
use crate::core::lock;
use crate::core::metrics::{
    canonical_external_session_id, decode_hex, encode_claude_project_dir,
    extract_agy_effort_from_model, extract_session_id_from_transcript_path,
    resolve_codex_transcript_by_id_in,
};
use crate::core::transcript::{resolve_transcript_path_with_home, TranscriptQuery, TranscriptRole};
use crate::core::util::{git_branch, git_dirty, git_head, git_root, sanitize_line};
use crate::core::Core;
use crate::store::atomic_write;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use starfane_adapters::{build_resume_cmd, shell_single_quote, ResumeRequest};
use starfane_proto::{
    id, AccessMode, AgentKind, ApiError, AuthorRef, Confidence, Effort, ErrorCode, HandoffId,
    HandoffIntent, HandoffPacket, HandoffStatus, HandoffTarget, HostId, InboxItem, InboxKind,
    PaneId, PaneResolution, RepoState, SessionId, SessionRecord, SessionState, LOCAL_HOST_ID,
    PROTO_VERSION,
};
use starfane_tmux::{
    qualify_host_pane, qualify_host_session, split_host_prefix, split_tmux_fields, CaptureRequest,
    ExecTransport, SpawnWindow, SshExec, DEFAULT_DETACHED_SESSION,
};
use std::fs;
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

/// Default exclusion patterns passed to `rsync` when syncing workspace code.
/// Note: `.git` is intentionally PRESERVED so branches, commits, and diffs transfer intact.
pub const DEFAULT_RSYNC_EXCLUDES: &[&str] = &[
    "target/",
    "node_modules/",
    "build/",
    ".gradle/",
    ".venv/",
    "__pycache__/",
    "dist/",
    ".next/",
    ".dart_tool/",
    ".DS_Store",
];

/// Remote non-interactive `$PATH` bootstrap prepended to SSH `/bin/sh` commands, including
/// `$NVM_DIR/versions/node/*/bin` and `$HOME/.nvm/versions/node/*/bin` so `claude`, `codex`,
/// `agy`, `tmux`, `rsync`, and `sqlite3` are resolved reliably even without login profiles.
pub const REMOTE_PATH_WITH_NVM_BOOTSTRAP: &str = r#"for _d in "$HOME/.local/bin" "$HOME/.cargo/bin" "$HOME/.npm-global/bin" "$HOME/bin" /opt/homebrew/bin /usr/local/bin; do
  [ -d "$_d" ] && case ":$PATH:" in *":$_d:"*) ;; *) PATH="$PATH:$_d" ;; esac
done
for _nvm_base in "${NVM_DIR:-$HOME/.nvm}" "$HOME/.nvm"; do
  if [ -d "$_nvm_base/versions/node" ]; then
    for _nd in "$_nvm_base"/versions/node/*/bin; do
      [ -d "$_nd" ] && case ":$PATH:" in *":$_nd:"*) ;; *) PATH="$_nd:$PATH" ;; esac
    done
  fi
done
export PATH
"#;

const SQLITE_FLUSH_WAIT: Duration = Duration::from_millis(400);
const RSYNC_TIMEOUT: Duration = Duration::from_secs(300);
const SSH_TRANSFER_TIMEOUT: Duration = Duration::from_secs(60);
const SSH_PROBE_TIMEOUT: Duration = Duration::from_secs(10);
const SQLITE_LOCAL_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_LOCAL_ESTIMATE_ENTRIES: usize = 50_000;

fn default_true() -> bool {
    true
}

// ---------------------------------------------------------------------------
// Public Serde Types
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MigrateMode {
    Native,
    Handoff,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CodeSyncMode {
    Rsync,
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MigrateStage {
    Preflight,
    SuspendSource,
    SyncCode,
    TransferState,
    LaunchTarget,
    VerifyTarget,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MigrateJobStatus {
    Queued,
    Running,
    Done,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MigrateStageStep {
    pub stage: MigrateStage,
    pub status: String,
    pub message: String,
    pub started_ms: u64,
    #[serde(default)]
    pub finished_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MigratePreflightReq {
    pub target_host: HostId,
    #[serde(default)]
    pub target_dir: Option<String>,
    #[serde(default)]
    pub mode: Option<MigrateMode>,
    #[serde(default)]
    pub code_sync: Option<CodeSyncMode>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MigratePreflightReport {
    pub session_id: SessionId,
    pub source_host: HostId,
    pub target_host: HostId,
    pub agent: AgentKind,
    pub source_cwd: String,
    pub suggested_target_dir: String,
    pub target_dir: String,
    #[serde(default)]
    pub resume_id: Option<String>,
    pub can_native: bool,
    #[serde(default)]
    pub native_block_reason: Option<String>,
    pub can_rsync: bool,
    #[serde(default)]
    pub rsync_block_reason: Option<String>,
    pub default_mode: MigrateMode,
    pub default_code_sync: CodeSyncMode,
    pub source_is_suspended: bool,
    pub target_dir_exists: bool,
    pub target_dir_has_files: bool,
    #[serde(default)]
    pub estimated_code_bytes: Option<u64>,
    pub agent_allowed_on_target: bool,
    #[serde(default)]
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MigrateSessionReq {
    pub target_host: HostId,
    #[serde(default)]
    pub target_dir: Option<String>,
    #[serde(default)]
    pub mode: Option<MigrateMode>,
    #[serde(default)]
    pub code_sync: Option<CodeSyncMode>,
    #[serde(default = "default_true")]
    pub suspend_source: bool,
    #[serde(default)]
    pub tmux_session: Option<String>,
    #[serde(default)]
    pub window_name: Option<String>,
    #[serde(default)]
    pub extra_excludes: Vec<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MigrateJobRecord {
    pub job_id: String,
    pub source_session_id: SessionId,
    pub source_host: HostId,
    pub target_host: HostId,
    pub target_dir: String,
    pub agent: AgentKind,
    pub mode: MigrateMode,
    pub code_sync: CodeSyncMode,
    pub status: MigrateJobStatus,
    pub current_stage: MigrateStage,
    #[serde(default)]
    pub steps: Vec<MigrateStageStep>,
    #[serde(default)]
    pub target_session_id: Option<SessionId>,
    #[serde(default)]
    pub target_pane_id: Option<PaneId>,
    #[serde(default)]
    pub target_tmux_target: Option<String>,
    #[serde(default)]
    pub resume_id: Option<String>,
    #[serde(default)]
    pub warnings: Vec<String>,
    #[serde(default)]
    pub error: Option<String>,
    pub created_ms: u64,
    pub updated_ms: u64,
}

impl MigrateJobRecord {
    fn start_stage(
        &mut self,
        stage: MigrateStage,
        message: impl Into<String>,
        on_progress: &(impl Fn(MigrateJobRecord) + Send + Sync),
    ) {
        let now = id::now_ms();
        self.status = MigrateJobStatus::Running;
        self.current_stage = stage;
        self.steps.push(MigrateStageStep {
            stage,
            status: "running".to_string(),
            message: message.into(),
            started_ms: now,
            finished_ms: None,
        });
        self.updated_ms = now;
        on_progress(self.clone());
    }

    fn finish_stage(
        &mut self,
        stage: MigrateStage,
        status: &str,
        message: impl Into<String>,
        on_progress: &(impl Fn(MigrateJobRecord) + Send + Sync),
    ) {
        let now = id::now_ms();
        let msg = message.into();
        if let Some(step) = self.steps.iter_mut().rev().find(|s| s.stage == stage) {
            step.status = status.to_string();
            step.message = msg;
            step.finished_ms = Some(now);
        } else {
            self.steps.push(MigrateStageStep {
                stage,
                status: status.to_string(),
                message: msg,
                started_ms: now,
                finished_ms: Some(now),
            });
        }
        self.updated_ms = now;
        on_progress(self.clone());
    }

    fn skip_stage(
        &mut self,
        stage: MigrateStage,
        message: impl Into<String>,
        on_progress: &(impl Fn(MigrateJobRecord) + Send + Sync),
    ) {
        let now = id::now_ms();
        self.current_stage = stage;
        self.steps.push(MigrateStageStep {
            stage,
            status: "skipped".to_string(),
            message: message.into(),
            started_ms: now,
            finished_ms: Some(now),
        });
        self.updated_ms = now;
        on_progress(self.clone());
    }

    fn fail_stage(
        &mut self,
        stage: MigrateStage,
        err: impl Into<String>,
        on_progress: &(impl Fn(MigrateJobRecord) + Send + Sync),
    ) {
        let now = id::now_ms();
        let err_msg = err.into();
        self.current_stage = stage;
        if let Some(step) = self
            .steps
            .iter_mut()
            .rev()
            .find(|s| s.stage == stage && s.finished_ms.is_none())
        {
            step.status = "failed".to_string();
            step.message = err_msg.clone();
            step.finished_ms = Some(now);
        } else {
            self.steps.push(MigrateStageStep {
                stage,
                status: "failed".to_string(),
                message: err_msg.clone(),
                started_ms: now,
                finished_ms: Some(now),
            });
        }
        self.status = MigrateJobStatus::Failed;
        self.error = Some(err_msg);
        self.updated_ms = now;
        on_progress(self.clone());
    }
}

// ---------------------------------------------------------------------------
// Pure-Rust Protobuf Wire Format Rewriter
// ---------------------------------------------------------------------------

/// Strict Protobuf Wire Format recursive rewriter without requiring `.proto` schemas.
pub mod pb_rewrite {
    const MAX_DEPTH: usize = 64;

    /// Decode an unsigned base-128 varint starting at `pos`.
    pub fn decode_varint(buf: &[u8], mut pos: usize) -> Result<(u64, usize), String> {
        let mut val: u64 = 0;
        let mut shift: u32 = 0;
        let n = buf.len();
        loop {
            if pos >= n {
                return Err(format!("truncated varint at {pos}"));
            }
            if shift >= 64 {
                return Err(format!("varint overflow at {pos}"));
            }
            let b = buf[pos];
            pos += 1;
            if shift == 63 && (b & 0x7E) != 0 {
                return Err(format!("varint overflow at {pos}"));
            }
            val |= u64::from(b & 0x7F) << shift;
            if (b & 0x80) == 0 {
                return Ok((val, pos));
            }
            shift += 7;
        }
    }

    /// Encode a non-negative 64-bit integer as an unsigned base-128 varint.
    pub fn encode_varint(mut val: u64) -> Vec<u8> {
        let mut out = Vec::with_capacity(10);
        loop {
            let b = (val & 0x7F) as u8;
            val >>= 7;
            if val != 0 {
                out.push(b | 0x80);
            } else {
                out.push(b);
                return out;
            }
        }
    }

    /// Strictly verify that `buf` is a complete, well-formed Protobuf message.
    pub fn verify_pb_message(buf: &[u8]) -> Result<(), String> {
        verify_pb_message_depth(buf, 0)
    }

    fn verify_pb_message_depth(buf: &[u8], depth: usize) -> Result<(), String> {
        if depth > MAX_DEPTH {
            return Err("protobuf recursion depth exceeded".to_string());
        }
        let mut pos = 0usize;
        let n = buf.len();
        while pos < n {
            let (tag, next) = decode_varint(buf, pos)?;
            pos = next;
            let field_num = tag >> 3;
            let wire_type = tag & 7;
            if field_num == 0 {
                return Err(format!("invalid field number {field_num}"));
            }
            match wire_type {
                0 => {
                    let (_, next) = decode_varint(buf, pos)?;
                    pos = next;
                }
                1 => {
                    if n.checked_sub(pos).is_none_or(|rem| rem < 8) {
                        return Err("truncated 64-bit field".to_string());
                    }
                    pos += 8;
                }
                2 => {
                    let (ln, next) = decode_varint(buf, pos)?;
                    pos = next;
                    let len = usize::try_from(ln)
                        .map_err(|_| format!("length-delimited field overflow: {ln}"))?;
                    let rem = n - pos;
                    if len > rem {
                        return Err(format!("truncated length-delimited field ({len} > {rem})"));
                    }
                    pos += len;
                }
                5 => {
                    if n.checked_sub(pos).is_none_or(|rem| rem < 4) {
                        return Err("truncated 32-bit field".to_string());
                    }
                    pos += 4;
                }
                _ => {
                    return Err(format!("unsupported wire type {wire_type}"));
                }
            }
        }
        if pos != n {
            return Err(format!("message length mismatch: {pos} != {n}"));
        }
        Ok(())
    }

    /// Return `true` if `chunk` decodes as UTF-8 text containing only safe control characters.
    pub fn is_plausible_utf8_text(chunk: &[u8]) -> bool {
        let Ok(s) = std::str::from_utf8(chunk) else {
            return false;
        };
        for ch in s.chars() {
            let o = ch as u32;
            if o < 32 && ch != '\t' && ch != '\n' && ch != '\r' {
                return false;
            }
            if o == 127 {
                return false;
            }
        }
        true
    }

    pub(crate) fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
        !needle.is_empty() && haystack.windows(needle.len()).any(|w| w == needle)
    }

    /// Single-pass simultaneous longest-first byte replacement so replacing `old` with a `new`
    /// containing `old` never double-replaces already emitted bytes.
    fn replace_bytes_simultaneous(
        src: &[u8],
        ordered_replacements: &[(&[u8], &[u8])],
    ) -> (Vec<u8>, usize) {
        let mut out = Vec::with_capacity(src.len());
        let mut i = 0usize;
        let mut hits = 0usize;
        while i < src.len() {
            let mut matched = None;
            for &(old, new) in ordered_replacements {
                if !old.is_empty() && src[i..].starts_with(old) {
                    matched = Some((old.len(), new));
                    break;
                }
            }
            if let Some((old_len, new)) = matched {
                out.extend_from_slice(new);
                i += old_len;
                hits += 1;
            } else {
                out.push(src[i]);
                i += 1;
            }
        }
        (out, hits)
    }

    /// Recursively rewrite Protobuf wire fields containing target byte sequences.
    ///
    /// Strictly fail-closed:
    /// - Skips length-delimited chunks with no needle match intact (even arbitrary binary blobs).
    /// - Tries nested Protobuf recursion before leaf UTF-8 replacement so nested messages whose
    ///   tag/length bytes happen to be printable ASCII still have their enclosing lengths updated.
    /// - Returns `Err` if a matching chunk is neither plausible UTF-8 text nor valid nested Protobuf.
    pub fn rewrite_pb_message(
        buf: &[u8],
        replacements: &[(Vec<u8>, Vec<u8>)],
    ) -> Result<(Vec<u8>, usize), String> {
        if replacements.iter().any(|(old, _)| old.is_empty()) {
            return Err("replacement needle cannot be empty".to_string());
        }
        let mut ordered: Vec<(&[u8], &[u8])> = replacements
            .iter()
            .map(|(o, n)| (o.as_slice(), n.as_slice()))
            .collect();
        // Longest needle first, preserving caller order on ties.
        ordered.sort_by_key(|a| std::cmp::Reverse(a.0.len()));
        rewrite_pb_message_depth(buf, replacements, &ordered, 0)
    }

    fn rewrite_pb_message_depth(
        buf: &[u8],
        raw_replacements: &[(Vec<u8>, Vec<u8>)],
        ordered_replacements: &[(&[u8], &[u8])],
        depth: usize,
    ) -> Result<(Vec<u8>, usize), String> {
        if depth > MAX_DEPTH {
            return Err("protobuf recursion depth exceeded".to_string());
        }
        let mut pos = 0usize;
        let n = buf.len();
        let mut out = Vec::with_capacity(n);
        let mut total_count = 0usize;

        while pos < n {
            let tag_start = pos;
            let (tag, after_tag) = decode_varint(buf, pos)?;
            pos = after_tag;
            let field_num = tag >> 3;
            let wire_type = tag & 7;
            if field_num == 0 {
                return Err(format!("invalid field number {field_num} at {tag_start}"));
            }

            match wire_type {
                0 => {
                    let (_, val_end) = decode_varint(buf, pos)?;
                    out.extend_from_slice(&buf[tag_start..val_end]);
                    pos = val_end;
                }
                1 => {
                    if n.checked_sub(pos).is_none_or(|rem| rem < 8) {
                        return Err("truncated 64-bit field".to_string());
                    }
                    let val_end = pos + 8;
                    out.extend_from_slice(&buf[tag_start..val_end]);
                    pos = val_end;
                }
                5 => {
                    if n.checked_sub(pos).is_none_or(|rem| rem < 4) {
                        return Err("truncated 32-bit field".to_string());
                    }
                    let val_end = pos + 4;
                    out.extend_from_slice(&buf[tag_start..val_end]);
                    pos = val_end;
                }
                2 => {
                    let tag_bytes = &buf[tag_start..pos];
                    let (ln, payload_start) = decode_varint(buf, pos)?;
                    let len = usize::try_from(ln)
                        .map_err(|_| format!("length field {field_num} overflow: {ln}"))?;
                    let payload_end = payload_start
                        .checked_add(len)
                        .ok_or_else(|| format!("length field {field_num} overflow"))?;
                    if payload_end > n {
                        return Err(format!(
                            "truncated len field {field_num}: {len} > {}",
                            n - payload_start
                        ));
                    }
                    let payload = &buf[payload_start..payload_end];
                    pos = payload_end;

                    if !raw_replacements
                        .iter()
                        .any(|(old, _)| contains_bytes(payload, old))
                    {
                        out.extend_from_slice(&buf[tag_start..payload_end]);
                        continue;
                    }

                    // Try strict nested protobuf rewrite first.
                    if let Ok((cand, cnt)) = rewrite_pb_message_depth(
                        payload,
                        raw_replacements,
                        ordered_replacements,
                        depth + 1,
                    ) {
                        if cnt > 0 && verify_pb_message_depth(&cand, depth + 1).is_ok() {
                            out.extend_from_slice(tag_bytes);
                            out.extend_from_slice(&encode_varint(cand.len() as u64));
                            out.extend_from_slice(&cand);
                            total_count += cnt;
                            continue;
                        }
                    }

                    if !is_plausible_utf8_text(payload) {
                        return Err(format!(
                            "field {field_num} contains target bytes inside non-UTF8, non-protobuf payload (len={len})"
                        ));
                    }

                    let (updated, leaf_hits) =
                        replace_bytes_simultaneous(payload, ordered_replacements);
                    if leaf_hits == 0 {
                        return Err(
                            "needle matched initially but replacement count was 0".to_string()
                        );
                    }
                    out.extend_from_slice(tag_bytes);
                    out.extend_from_slice(&encode_varint(updated.len() as u64));
                    out.extend_from_slice(&updated);
                    total_count += leaf_hits;
                }
                _ => {
                    return Err(format!("unsupported wire type {wire_type} at {tag_start}"));
                }
            }
        }

        verify_pb_message_depth(&out, depth)?;
        Ok((out, total_count))
    }
}

// ---------------------------------------------------------------------------
// Path Mapping, Validation, & SQL Hex Helpers
// ---------------------------------------------------------------------------

fn normalize_dir_str(path: &str) -> String {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if trimmed == "/" {
        return "/".to_string();
    }
    let stripped = trimmed.trim_end_matches('/');
    if stripped.is_empty() {
        "/".to_string()
    } else {
        stripped.to_string()
    }
}

fn rewrite_path_prefix(val: &str, old_clean: &str, new_clean: &str) -> Option<String> {
    if old_clean.is_empty() || new_clean.is_empty() || old_clean == new_clean {
        return None;
    }
    let val_norm = normalize_dir_str(val);
    if val_norm == old_clean {
        return Some(new_clean.to_string());
    }
    if old_clean != "/" {
        if let Some(rest) = val.strip_prefix(old_clean) {
            if rest.starts_with('/') {
                if new_clean == "/" {
                    return Some(rest.to_string());
                }
                return Some(format!("{new_clean}{rest}"));
            }
        }
    }
    None
}

/// Suggest a default target directory on the target host by mapping leading `<source_home>`
/// to `<target_home>`, falling back to `<target_home>/<basename>` or `source_cwd`.
pub fn suggest_target_dir(
    source_cwd: &str,
    source_home: Option<&str>,
    target_home: Option<&str>,
) -> String {
    let src_clean = normalize_dir_str(source_cwd);
    let src_home = source_home.map(normalize_dir_str).filter(|s| !s.is_empty());
    let tgt_home = target_home.map(normalize_dir_str).filter(|s| !s.is_empty());

    if src_clean.is_empty() {
        return tgt_home
            .map(|h| {
                if h == "/" {
                    "/.agent_session".to_string()
                } else {
                    format!("{h}/.agent_session")
                }
            })
            .unwrap_or_default();
    }

    if let (Some(sh), Some(th)) = (src_home.as_deref(), tgt_home.as_deref()) {
        if src_clean == sh {
            return th.to_string();
        }
        if sh != "/" {
            if let Some(rest) = src_clean.strip_prefix(sh) {
                if rest.starts_with('/') {
                    return if th == "/" {
                        rest.to_string()
                    } else {
                        format!("{th}{rest}")
                    };
                }
            }
        }
    }

    if let Some(th) = tgt_home.as_deref() {
        if let Some(base) = Path::new(&src_clean)
            .file_name()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty() && *s != "/" && *s != "." && *s != "..")
        {
            return if th == "/" {
                format!("/{base}")
            } else {
                format!("{th}/{base}")
            };
        }
    }

    src_clean
}

/// Validate a filesystem path supplied for migration (rejects empty, NUL/control chars,
/// leading `-`, and `..` path traversal segments).
pub fn validate_migration_path(path: &str) -> Result<(), String> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return Err("migration path cannot be empty".to_string());
    }
    if path.chars().any(char::is_control) {
        return Err("migration path cannot contain NUL or control characters".to_string());
    }
    if trimmed.starts_with('-') {
        return Err("migration path cannot start with '-'".to_string());
    }
    if trimmed.split(['/', '\\']).any(|seg| seg == "..")
        || Path::new(trimmed)
            .components()
            .any(|c| matches!(c, Component::ParentDir))
    {
        return Err("migration path cannot contain '..' segments".to_string());
    }
    Ok(())
}

fn validate_exclude_pattern(pattern: &str) -> Result<(), String> {
    let trimmed = pattern.trim();
    if trimmed.is_empty() {
        return Err("exclude pattern cannot be empty".to_string());
    }
    if pattern.chars().any(char::is_control) {
        return Err("exclude pattern cannot contain control characters".to_string());
    }
    if trimmed.starts_with('-') {
        return Err(format!(
            "exclude pattern cannot start with '-': {trimmed:?}"
        ));
    }
    Ok(())
}

fn validate_id_segment(raw: &str, label: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(format!("{label} cannot be empty"));
    }
    if trimmed.chars().any(char::is_control)
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed == "."
        || trimmed == ".."
        || trimmed.contains("..")
    {
        return Err(format!("invalid {label}: {trimmed:?}"));
    }
    Ok(trimmed.to_string())
}

fn expand_tilde_with_home(raw: &str, home: Option<&str>) -> String {
    let trimmed = raw.trim();
    let Some(h) = home.map(normalize_dir_str).filter(|s| !s.is_empty()) else {
        return trimmed.to_string();
    };
    if trimmed == "~" {
        return h;
    }
    if let Some(rest) = trimmed.strip_prefix("~/") {
        return if h == "/" {
            format!("/{rest}")
        } else {
            format!("{h}/{rest}")
        };
    }
    trimmed.to_string()
}

/// Encode raw bytes as uppercase hex (`0-9A-F`).
pub fn bytes_to_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0F) as usize] as char);
    }
    out
}

/// Encode a UTF-8 string as an injection-proof SQLite literal `CAST(X'...' AS TEXT)`.
pub fn sql_text_hex(s: &str) -> String {
    format!("CAST(X'{}' AS TEXT)", bytes_to_hex(s.as_bytes()))
}

/// Encode raw bytes as a SQLite BLOB hex literal `X'...'`.
pub fn sql_blob_hex(bytes: &[u8]) -> String {
    format!("X'{}'", bytes_to_hex(bytes))
}

fn sql_json_value_expr(val: &Value) -> Result<String, String> {
    match val {
        Value::Null => Ok("NULL".to_string()),
        Value::Bool(b) => Ok(if *b { "1" } else { "0" }.to_string()),
        Value::Number(n) => Ok(n.to_string()),
        Value::String(s) => Ok(sql_text_hex(s)),
        Value::Array(_) | Value::Object(_) => Ok(sql_text_hex(&val.to_string())),
    }
}

fn valid_sql_ident(col: &str) -> Result<&str, String> {
    let trimmed = col.trim();
    if trimmed.is_empty()
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        return Err(format!("invalid SQL identifier {col:?}"));
    }
    Ok(trimmed)
}

// ---------------------------------------------------------------------------
// Pure-Rust Session State Rewriters (Claude / Codex / AGY)
// ---------------------------------------------------------------------------

/// Compute Claude's relative `~/.claude/projects/<encoded>` directory name for `cwd`.
pub fn claude_project_rel_dir(cwd: &str) -> String {
    let clean = normalize_dir_str(cwd);
    encode_claude_project_dir(&clean)
}

/// Rewrite Claude JSONL line-by-line, updating top-level `"cwd"` and `"projectPath"` fields
/// that match `old_cwd` (or `<old_cwd>/...` prefix) without altering assistant prose or
/// unrelated JSON lines.
pub fn rewrite_claude_jsonl(content: &str, old_cwd: &str, new_cwd: &str) -> (String, usize) {
    let old_clean = normalize_dir_str(old_cwd);
    let new_clean = normalize_dir_str(new_cwd);
    if old_clean.is_empty() || new_clean.is_empty() || old_clean == new_clean {
        return (content.to_string(), 0);
    }

    let mut out = String::with_capacity(content.len());
    let mut total_hits = 0usize;

    for raw_seg in content.split_inclusive('\n') {
        let (line, nl) = if let Some(stripped) = raw_seg.strip_suffix('\n') {
            (stripped, "\n")
        } else {
            (raw_seg, "")
        };

        if !line.contains("\"cwd\"") && !line.contains("\"projectPath\"") {
            out.push_str(raw_seg);
            continue;
        }

        let Ok(mut val) = serde_json::from_str::<Value>(line) else {
            out.push_str(raw_seg);
            continue;
        };

        let mut line_hits = 0usize;
        if let Some(obj) = val.as_object_mut() {
            for key in ["cwd", "projectPath"] {
                if let Some(Value::String(cur)) = obj.get_mut(key) {
                    if let Some(updated) = rewrite_path_prefix(cur, &old_clean, &new_clean) {
                        *cur = updated;
                        line_hits += 1;
                    }
                }
            }
        }

        if line_hits > 0 {
            if let Ok(serialized) = serde_json::to_string(&val) {
                out.push_str(&serialized);
                out.push_str(nl);
                total_hits += line_hits;
                continue;
            }
        }
        out.push_str(raw_seg);
    }

    (out, total_hits)
}

/// Rewrite Codex rollout JSONL (`session_meta` lines only), updating `payload.cwd` and
/// `payload.runtime_workspace_roots` cleanly via `serde_json`.
pub fn rewrite_codex_rollout_jsonl(content: &str, old_cwd: &str, new_cwd: &str) -> (String, usize) {
    let old_clean = normalize_dir_str(old_cwd);
    let new_clean = normalize_dir_str(new_cwd);
    if old_clean.is_empty() || new_clean.is_empty() || old_clean == new_clean {
        return (content.to_string(), 0);
    }

    let mut out = String::with_capacity(content.len());
    let mut total_hits = 0usize;

    for raw_seg in content.split_inclusive('\n') {
        let (line, nl) = if let Some(stripped) = raw_seg.strip_suffix('\n') {
            (stripped, "\n")
        } else {
            (raw_seg, "")
        };

        if !line.contains("\"session_meta\"") {
            out.push_str(raw_seg);
            continue;
        }

        let Ok(mut val) = serde_json::from_str::<Value>(line) else {
            out.push_str(raw_seg);
            continue;
        };

        let is_session_meta = val.get("type").and_then(Value::as_str) == Some("session_meta");
        if !is_session_meta {
            out.push_str(raw_seg);
            continue;
        }

        let mut line_hits = 0usize;
        if let Some(payload) = val.get_mut("payload").and_then(Value::as_object_mut) {
            if let Some(Value::String(cur)) = payload.get_mut("cwd") {
                if let Some(updated) = rewrite_path_prefix(cur, &old_clean, &new_clean) {
                    *cur = updated;
                    line_hits += 1;
                }
            }
            if let Some(Value::Array(roots)) = payload.get_mut("runtime_workspace_roots") {
                for item in roots.iter_mut() {
                    if let Value::String(cur) = item {
                        if let Some(updated) = rewrite_path_prefix(cur, &old_clean, &new_clean) {
                            *cur = updated;
                            line_hits += 1;
                        }
                    }
                }
            }
        }

        if line_hits > 0 {
            if let Ok(serialized) = serde_json::to_string(&val) {
                out.push_str(&serialized);
                out.push_str(nl);
                total_hits += line_hits;
                continue;
            }
        }
        out.push_str(raw_seg);
    }

    (out, total_hits)
}

/// Build an atomic, injection-proof SQLite upsert script for Codex `~/.codex/state_5.sqlite`
/// `threads` using `CAST(X'...' AS TEXT)` for all string columns.
pub fn build_codex_thread_upsert_sql(
    row: &serde_json::Map<String, Value>,
    target_cols: Option<&[String]>,
) -> Result<String, String> {
    let thread_id = row
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "codex thread row missing non-empty id".to_string())?;
    let _ = thread_id;

    let mut cols: Vec<String> = Vec::new();
    let mut vals: Vec<String> = Vec::new();

    match target_cols {
        Some(allowed) if !allowed.is_empty() => {
            for col in allowed {
                let ident = valid_sql_ident(col)?;
                if let Some(v) = row.get(ident) {
                    cols.push(ident.to_string());
                    vals.push(sql_json_value_expr(v)?);
                }
            }
        }
        _ => {
            for (col, v) in row {
                let ident = valid_sql_ident(col)?;
                cols.push(ident.to_string());
                vals.push(sql_json_value_expr(v)?);
            }
        }
    }

    if !cols.iter().any(|c| c == "id") {
        return Err("target threads table does not expose 'id' column".to_string());
    }

    let updates: Vec<String> = cols
        .iter()
        .filter(|c| c.as_str() != "id")
        .map(|c| format!("{c} = excluded.{c}"))
        .collect();

    let conflict_clause = if updates.is_empty() {
        "ON CONFLICT(id) DO NOTHING".to_string()
    } else {
        format!("ON CONFLICT(id) DO UPDATE SET {}", updates.join(", "))
    };

    Ok(format!(
        ".timeout 15000\nBEGIN IMMEDIATE;\nINSERT INTO threads ({}) VALUES ({}) {};\nCOMMIT;\n",
        cols.join(", "),
        vals.join(", "),
        conflict_clause
    ))
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgyRewriteStats {
    pub trajectory_rows_updated: usize,
    pub trajectory_hits: usize,
    pub executor_rows_updated: usize,
    pub executor_hits: usize,
}

fn build_agy_replacements(
    old_cwd: &str,
    new_cwd: &str,
    old_brain_dir: &str,
    new_brain_dir: &str,
) -> Vec<(Vec<u8>, Vec<u8>)> {
    let mut pairs: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    let mut push_pair = |old_raw: &str, new_raw: &str| {
        let old_clean = normalize_dir_str(old_raw);
        let new_clean = normalize_dir_str(new_raw);
        if old_clean.is_empty() || new_clean.is_empty() || old_clean == new_clean {
            return;
        }
        let uri_pair = (
            format!("file://{old_clean}").into_bytes(),
            format!("file://{new_clean}").into_bytes(),
        );
        if !pairs.contains(&uri_pair) {
            pairs.push(uri_pair);
        }
        let path_pair = (old_clean.into_bytes(), new_clean.into_bytes());
        if !pairs.contains(&path_pair) {
            pairs.push(path_pair);
        }
    };
    push_pair(old_cwd, new_cwd);
    push_pair(old_brain_dir, new_brain_dir);
    pairs
}

fn has_residual_old_needle(rewritten: &[u8], replacements: &[(Vec<u8>, Vec<u8>)]) -> bool {
    for (old, new) in replacements {
        if !pb_rewrite::contains_bytes(rewritten, old) {
            continue;
        }
        if !pb_rewrite::contains_bytes(new, old) {
            return true;
        }
        // When `new` literally embeds `old` (e.g. `/repo` -> `/mnt/repo`), strip occurrences
        // of `new` before checking whether any un-rewritten `old` remains.
        let mut stripped = Vec::with_capacity(rewritten.len());
        let mut i = 0usize;
        while i < rewritten.len() {
            if !new.is_empty() && rewritten[i..].starts_with(new) {
                i += new.len();
            } else {
                stripped.push(rewritten[i]);
                i += 1;
            }
        }
        if pb_rewrite::contains_bytes(&stripped, old) {
            return true;
        }
    }
    false
}

fn run_sqlite_local(
    db_path: &Path,
    args: &[&str],
    sql_or_stdin: Option<&str>,
) -> Result<String, String> {
    let mut cmd = Command::new("sqlite3");
    cmd.args(args).arg(db_path);
    if sql_or_stdin.is_some() {
        cmd.stdin(Stdio::piped());
    } else {
        cmd.stdin(Stdio::null());
    }
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed to spawn sqlite3 for {}: {e}", db_path.display()))?;
    if let Some(script) = sql_or_stdin {
        if let Some(mut stdin) = child.stdin.take() {
            stdin
                .write_all(script.as_bytes())
                .map_err(|e| format!("failed writing sqlite3 stdin: {e}"))?;
        }
    }
    let out = child
        .wait_with_output()
        .map_err(|e| format!("sqlite3 wait failed: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "sqlite3 failed on {} (exit {:?}): {}",
            db_path.display(),
            out.status.code(),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Rewrite workspace and brain paths inside an AGY conversation SQLite database
/// (`trajectory_metadata_blob` and `executor_metadata`) using `sqlite3` CLI + `pb_rewrite`.
///
/// Reads `hex(data)` via `-separator "\t"`, verifies every rewritten Protobuf blob, commits
/// atomically via a single `BEGIN IMMEDIATE; ... COMMIT;` script using `X'...'` hex literals,
/// and validates `PRAGMA integrity_check`.
pub fn rewrite_agy_sqlite_db(
    staged_db_path: &Path,
    old_cwd: &str,
    new_cwd: &str,
    old_brain_dir: &str,
    new_brain_dir: &str,
) -> Result<AgyRewriteStats, String> {
    if !staged_db_path.is_file() {
        return Err(format!(
            "staged AGY DB does not exist: {}",
            staged_db_path.display()
        ));
    }
    let replacements = build_agy_replacements(old_cwd, new_cwd, old_brain_dir, new_brain_dir);
    let mut stats = AgyRewriteStats::default();
    if replacements.is_empty() {
        let check = run_sqlite_local(
            staged_db_path,
            &["-batch"],
            Some("PRAGMA integrity_check;\n"),
        )?;
        if check.trim() != "ok" {
            return Err(format!("AGY DB integrity_check failed: {}", check.trim()));
        }
        return Ok(stats);
    }

    let mut sql_tx = String::from(".timeout 15000\nBEGIN IMMEDIATE;\n");

    // 1. trajectory_metadata_blob (id, hex(data))
    let tmb_tsv = run_sqlite_local(
        staged_db_path,
        &["-batch", "-noheader", "-separator", "\t"],
        Some("SELECT id, hex(data) FROM trajectory_metadata_blob WHERE data IS NOT NULL;\n"),
    )?;
    for line in tmb_tsv.lines() {
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            continue;
        }
        let Some((id_raw, hex_raw)) = trimmed.split_once('\t') else {
            return Err(format!(
                "unexpected trajectory_metadata_blob TSV line: {trimmed:?}"
            ));
        };
        if hex_raw.trim().is_empty() {
            continue;
        }
        let blob = decode_hex(hex_raw.trim())
            .ok_or_else(|| format!("invalid hex in trajectory_metadata_blob id={id_raw:?}"))?;
        if !replacements
            .iter()
            .any(|(old, _)| pb_rewrite::contains_bytes(&blob, old))
        {
            continue;
        }
        let (rewritten, cnt) = pb_rewrite::rewrite_pb_message(&blob, &replacements)?;
        if cnt == 0 || has_residual_old_needle(&rewritten, &replacements) {
            return Err(format!(
                "trajectory_metadata_blob id={id_raw:?} still has old pattern after rewrite"
            ));
        }
        pb_rewrite::verify_pb_message(&rewritten)?;
        sql_tx.push_str(&format!(
            "UPDATE trajectory_metadata_blob SET data = {} WHERE id = {};\n",
            sql_blob_hex(&rewritten),
            sql_text_hex(id_raw)
        ));
        stats.trajectory_rows_updated += 1;
        stats.trajectory_hits += cnt;
    }

    // 2. executor_metadata (idx, hex(data))
    let exec_tsv = run_sqlite_local(
        staged_db_path,
        &["-batch", "-noheader", "-separator", "\t"],
        Some("SELECT idx, hex(data) FROM executor_metadata WHERE data IS NOT NULL;\n"),
    )?;
    for line in exec_tsv.lines() {
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            continue;
        }
        let Some((idx_raw, hex_raw)) = trimmed.split_once('\t') else {
            return Err(format!(
                "unexpected executor_metadata TSV line: {trimmed:?}"
            ));
        };
        let idx = idx_raw
            .trim()
            .parse::<i64>()
            .map_err(|_| format!("invalid executor_metadata idx: {idx_raw:?}"))?;
        if hex_raw.trim().is_empty() {
            continue;
        }
        let blob = decode_hex(hex_raw.trim())
            .ok_or_else(|| format!("invalid hex in executor_metadata idx={idx}"))?;
        if !replacements
            .iter()
            .any(|(old, _)| pb_rewrite::contains_bytes(&blob, old))
        {
            continue;
        }
        let (rewritten, cnt) = pb_rewrite::rewrite_pb_message(&blob, &replacements)?;
        if cnt == 0 || has_residual_old_needle(&rewritten, &replacements) {
            return Err(format!(
                "executor_metadata idx={idx} still has old pattern after rewrite"
            ));
        }
        pb_rewrite::verify_pb_message(&rewritten)?;
        sql_tx.push_str(&format!(
            "UPDATE executor_metadata SET data = {} WHERE idx = {idx};\n",
            sql_blob_hex(&rewritten)
        ));
        stats.executor_rows_updated += 1;
        stats.executor_hits += cnt;
    }

    if stats.trajectory_rows_updated > 0 || stats.executor_rows_updated > 0 {
        sql_tx.push_str("COMMIT;\n");
        run_sqlite_local(staged_db_path, &["-bail", "-batch"], Some(&sql_tx))?;
    }

    let check = run_sqlite_local(
        staged_db_path,
        &["-batch"],
        Some("PRAGMA integrity_check;\n"),
    )?;
    if check.trim() != "ok" {
        return Err(format!(
            "AGY DB PRAGMA integrity_check failed: {}",
            check.trim()
        ));
    }
    Ok(stats)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgySummaryRow {
    pub conversation_id: String,
    pub title: String,
    pub preview: String,
    pub step_count: i64,
    pub last_modified_time: String,
    pub workspace_uris: String,
    pub status: String,
    pub source: String,
    pub project_id: String,
    pub agent_name: String,
    pub parent_conversation_id: String,
    pub nesting_depth: i64,
    pub battle_id: String,
    pub winning_conversation_id: String,
    pub not_fully_idle: i64,
    pub killed: i64,
    pub last_user_input_time: String,
    pub last_user_input_step_index: i64,
    pub app_data_dir: String,
    pub raw_summary: Option<Vec<u8>>,
    pub group_id: String,
}

impl AgySummaryRow {
    fn from_json_map(map: &serde_json::Map<String, Value>) -> Result<Self, String> {
        let str_field = |k: &str| -> String {
            map.get(k)
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string()
        };
        let int_field = |k: &str, default: i64| -> i64 {
            match map.get(k) {
                Some(Value::Number(n)) => n.as_i64().unwrap_or(default),
                Some(Value::Bool(b)) => i64::from(*b),
                _ => default,
            }
        };
        let cid = str_field("conversation_id");
        if cid.trim().is_empty() {
            return Err("conversation_summaries row missing conversation_id".to_string());
        }
        let raw_summary = match map
            .get("__raw_summary_hex")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(hex) => Some(
                decode_hex(hex)
                    .ok_or_else(|| "invalid __raw_summary_hex in summary row".to_string())?,
            ),
            None => None,
        };
        Ok(Self {
            conversation_id: cid,
            title: str_field("title"),
            preview: str_field("preview"),
            step_count: int_field("step_count", 0),
            last_modified_time: str_field("last_modified_time"),
            workspace_uris: str_field("workspace_uris"),
            status: str_field("status"),
            source: str_field("source"),
            project_id: str_field("project_id"),
            agent_name: str_field("agent_name"),
            parent_conversation_id: str_field("parent_conversation_id"),
            nesting_depth: int_field("nesting_depth", 0),
            battle_id: str_field("battle_id"),
            winning_conversation_id: str_field("winning_conversation_id"),
            not_fully_idle: int_field("not_fully_idle", 0),
            killed: int_field("killed", 0),
            last_user_input_time: str_field("last_user_input_time"),
            last_user_input_step_index: int_field("last_user_input_step_index", -1),
            app_data_dir: str_field("app_data_dir"),
            raw_summary,
            group_id: str_field("group_id"),
        })
    }
}

/// Rewrite AGY `conversation_summaries` fields (`workspace_uris` and Protobuf `raw_summary`).
pub fn rewrite_agy_summary_fields(
    workspace_uris: &str,
    raw_summary: Option<&[u8]>,
    old_cwd: &str,
    new_cwd: &str,
    old_brain_dir: &str,
    new_brain_dir: &str,
) -> Result<(String, Option<Vec<u8>>, usize), String> {
    let old_clean = normalize_dir_str(old_cwd);
    let new_clean = normalize_dir_str(new_cwd);
    let mut hits = 0usize;

    let new_uris = if old_clean.is_empty() || new_clean.is_empty() || old_clean == new_clean {
        workspace_uris.to_string()
    } else if let Ok(mut arr) = serde_json::from_str::<Vec<String>>(workspace_uris) {
        for entry in &mut arr {
            if let Some(path_part) = entry.strip_prefix("file://") {
                if let Some(rewritten) = rewrite_path_prefix(path_part, &old_clean, &new_clean) {
                    *entry = format!("file://{rewritten}");
                    hits += 1;
                }
            } else if let Some(rewritten) = rewrite_path_prefix(entry, &old_clean, &new_clean) {
                *entry = rewritten;
                hits += 1;
            }
        }
        serde_json::to_string(&arr).unwrap_or_else(|_| workspace_uris.to_string())
    } else {
        let old_uri = format!("file://{old_clean}");
        let new_uri = format!("file://{new_clean}");
        let replaced = workspace_uris
            .replace(&old_uri, &new_uri)
            .replace(&old_clean, &new_clean);
        if replaced != workspace_uris {
            hits += 1;
        }
        replaced
    };

    let replacements = build_agy_replacements(old_cwd, new_cwd, old_brain_dir, new_brain_dir);
    let new_raw_summary = match raw_summary {
        Some(blob) if !blob.is_empty() && !replacements.is_empty() => {
            if replacements
                .iter()
                .any(|(old, _)| pb_rewrite::contains_bytes(blob, old))
            {
                let (rewritten, pb_hits) = pb_rewrite::rewrite_pb_message(blob, &replacements)?;
                pb_rewrite::verify_pb_message(&rewritten)?;
                if has_residual_old_needle(&rewritten, &replacements) {
                    return Err("residual old path left in raw_summary".to_string());
                }
                hits += pb_hits;
                Some(rewritten)
            } else {
                Some(blob.to_vec())
            }
        }
        Some(blob) => Some(blob.to_vec()),
        None => None,
    };

    Ok((new_uris, new_raw_summary, hits))
}

/// DDL matching AGY's `conversation_summaries.db` schema for fresh target environments.
pub fn build_agy_summary_create_table_sql() -> &'static str {
    concat!(
        "CREATE TABLE IF NOT EXISTS conversation_summaries (",
        "conversation_id text,",
        "title text NOT NULL DEFAULT \"\",",
        "preview text NOT NULL DEFAULT \"\",",
        "step_count integer NOT NULL DEFAULT 0,",
        "last_modified_time datetime NOT NULL,",
        "workspace_uris text NOT NULL,",
        "status text NOT NULL DEFAULT \"\",",
        "source text NOT NULL DEFAULT \"\",",
        "project_id text NOT NULL DEFAULT \"\",",
        "agent_name text NOT NULL DEFAULT \"\",",
        "parent_conversation_id text NOT NULL DEFAULT \"\",",
        "nesting_depth integer NOT NULL DEFAULT 0,",
        "battle_id text NOT NULL DEFAULT \"\",",
        "winning_conversation_id text NOT NULL DEFAULT \"\",",
        "not_fully_idle numeric NOT NULL DEFAULT false,",
        "killed numeric NOT NULL DEFAULT false,",
        "last_user_input_time datetime NOT NULL,",
        "last_user_input_step_index integer NOT NULL DEFAULT -1,",
        "app_data_dir text NOT NULL DEFAULT \"\",",
        "raw_summary BLOB,",
        "group_id TEXT NOT NULL DEFAULT '',",
        "PRIMARY KEY (conversation_id));\n",
        "CREATE INDEX IF NOT EXISTS idx_conversation_summaries_last_user_input_time ON conversation_summaries(last_user_input_time);\n",
        "CREATE INDEX IF NOT EXISTS idx_conversation_summaries_last_modified_time ON conversation_summaries(last_modified_time);\n",
    )
}

/// Build an atomic, injection-proof SQLite upsert script for `conversation_summaries.db`
/// using `CAST(X'...' AS TEXT)` and `X'...'` literals.
pub fn build_agy_summary_upsert_sql(
    row: &AgySummaryRow,
    target_cols: Option<&[String]>,
    include_create_table: bool,
) -> Result<String, String> {
    if row.conversation_id.trim().is_empty() {
        return Err("conversation_id cannot be empty".to_string());
    }

    let all_fields: [(&str, String); 21] = [
        ("conversation_id", sql_text_hex(&row.conversation_id)),
        ("title", sql_text_hex(&row.title)),
        ("preview", sql_text_hex(&row.preview)),
        ("step_count", row.step_count.to_string()),
        ("last_modified_time", sql_text_hex(&row.last_modified_time)),
        ("workspace_uris", sql_text_hex(&row.workspace_uris)),
        ("status", sql_text_hex(&row.status)),
        ("source", sql_text_hex(&row.source)),
        ("project_id", sql_text_hex(&row.project_id)),
        ("agent_name", sql_text_hex(&row.agent_name)),
        (
            "parent_conversation_id",
            sql_text_hex(&row.parent_conversation_id),
        ),
        ("nesting_depth", row.nesting_depth.to_string()),
        ("battle_id", sql_text_hex(&row.battle_id)),
        (
            "winning_conversation_id",
            sql_text_hex(&row.winning_conversation_id),
        ),
        ("not_fully_idle", row.not_fully_idle.to_string()),
        ("killed", row.killed.to_string()),
        (
            "last_user_input_time",
            sql_text_hex(&row.last_user_input_time),
        ),
        (
            "last_user_input_step_index",
            row.last_user_input_step_index.to_string(),
        ),
        ("app_data_dir", sql_text_hex(&row.app_data_dir)),
        (
            "raw_summary",
            match &row.raw_summary {
                Some(b) => sql_blob_hex(b),
                None => "NULL".to_string(),
            },
        ),
        ("group_id", sql_text_hex(&row.group_id)),
    ];

    let mut cols = Vec::new();
    let mut vals = Vec::new();
    for (col_name, expr) in all_fields {
        if let Some(allowed) = target_cols {
            if !allowed.iter().any(|c| c.trim() == col_name) {
                continue;
            }
        }
        cols.push(col_name.to_string());
        vals.push(expr);
    }

    if !cols.iter().any(|c| c == "conversation_id") {
        return Err("conversation_summaries table missing conversation_id column".to_string());
    }

    let updates: Vec<String> = cols
        .iter()
        .filter(|c| c.as_str() != "conversation_id")
        .map(|c| format!("{c} = excluded.{c}"))
        .collect();
    let conflict = if updates.is_empty() {
        "ON CONFLICT(conversation_id) DO NOTHING".to_string()
    } else {
        format!(
            "ON CONFLICT(conversation_id) DO UPDATE SET {}",
            updates.join(", ")
        )
    };

    let mut script = String::from(".timeout 15000\n");
    if include_create_table {
        script.push_str(build_agy_summary_create_table_sql());
    }
    script.push_str(&format!(
        "BEGIN IMMEDIATE;\nINSERT INTO conversation_summaries ({}) VALUES ({}) {};\nCOMMIT;\n",
        cols.join(", "),
        vals.join(", "),
        conflict
    ));
    Ok(script)
}

// ---------------------------------------------------------------------------
// HostEndpoint, ControlMaster Reuse, & Rsync Argv Builder
// ---------------------------------------------------------------------------

#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostEndpoint {
    Local,
    Ssh {
        host_id: HostId,
        ssh_target: String,
        ssh_args: Vec<String>,
        ssh_bin: Option<String>,
        connect_timeout_secs: u64,
        compression: bool,
        control_path: PathBuf,
        tmux_bin: String,
        tmux_socket: Option<String>,
        agent_bins: [String; 4],
    },
}

impl HostEndpoint {
    pub fn from_node_config(cfg: &NodeConfig, state_dir: &Path) -> Result<Self, String> {
        let hid = cfg.id.trim();
        if hid.is_empty() || hid == LOCAL_HOST_ID {
            return Ok(HostEndpoint::Local);
        }
        let target = cfg.ssh_target.trim();
        if target.is_empty() {
            return Err(format!(
                "host {hid:?} is a {:?} node without configured ssh_target",
                cfg.kind
            ));
        }
        let prefix = match cfg.kind {
            NodeKindConfig::Ssh => "cm",
            NodeKindConfig::Peer => "cm-peer",
            NodeKindConfig::Bridge => "cm-bridge",
        };
        let control_path = state_dir
            .join("ssh-cm")
            .join(format!("{prefix}-{}.sock", sanitize_sock_name(hid)));
        let tmux_bin = {
            let t = cfg.tmux_bin.trim();
            if t.is_empty() {
                "tmux".to_string()
            } else {
                t.to_string()
            }
        };
        let tmux_socket = {
            let s = cfg.tmux_socket.trim();
            (!s.is_empty()).then(|| s.to_string())
        };
        Ok(HostEndpoint::Ssh {
            host_id: HostId::new(hid),
            ssh_target: target.to_string(),
            ssh_args: cfg.ssh_args.clone(),
            ssh_bin: cfg.ssh_bin_override(),
            connect_timeout_secs: cfg.effective_connect_timeout_secs(),
            compression: cfg.compression,
            control_path,
            tmux_bin,
            tmux_socket,
            agent_bins: [
                cfg.agent_bin(AgentKind::Claude),
                cfg.agent_bin(AgentKind::Codex),
                cfg.agent_bin(AgentKind::Agy),
                cfg.agent_bin(AgentKind::Dsh),
            ],
        })
    }

    pub fn to_ssh_exec(&self) -> Option<SshExec> {
        match self {
            HostEndpoint::Local => None,
            HostEndpoint::Ssh {
                ssh_target,
                ssh_args,
                ssh_bin,
                connect_timeout_secs,
                compression,
                control_path,
                ..
            } => Some(
                SshExec::new(ssh_target, control_path.clone())
                    .with_ssh_bin(ssh_bin.clone())
                    .with_connect_timeout_secs(*connect_timeout_secs)
                    .with_compression(*compression)
                    .with_extra_args(ssh_args.clone()),
            ),
        }
    }

    fn agent_bin(&self, cfg: &StarfaneConfig, agent: AgentKind) -> String {
        match self {
            HostEndpoint::Local => cfg.agent_bin(agent),
            HostEndpoint::Ssh { agent_bins, .. } => match agent {
                AgentKind::Claude => agent_bins[0].clone(),
                AgentKind::Codex => agent_bins[1].clone(),
                AgentKind::Agy => agent_bins[2].clone(),
                AgentKind::Dsh => agent_bins[3].clone(),
                AgentKind::Shell => "sh".to_string(),
            },
        }
    }

    fn tmux_cmd_prefix(&self) -> String {
        match self {
            HostEndpoint::Local => "tmux".to_string(),
            HostEndpoint::Ssh {
                tmux_bin,
                tmux_socket,
                ..
            } => match tmux_socket {
                Some(sock) => format!(
                    "{} -L {}",
                    shell_single_quote(tmux_bin),
                    shell_single_quote(sock)
                ),
                None => shell_single_quote(tmux_bin),
            },
        }
    }
}

fn sanitize_sock_name(id: &str) -> String {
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

/// Resolve a `HostId` against `StarfaneConfig` into a `HostEndpoint` (`Local` or `Ssh`).
/// Returns `Err` if the host is unknown, disabled, or a `peer` without `ssh_target`.
pub fn resolve_host_endpoint(
    cfg: &StarfaneConfig,
    state_dir: &Path,
    host_id: &str,
) -> Result<HostEndpoint, String> {
    let trimmed = host_id.trim();
    if trimmed.is_empty() || trimmed == LOCAL_HOST_ID {
        return Ok(HostEndpoint::Local);
    }
    let Some(node) = cfg.nodes.iter().find(|n| n.id.trim() == trimmed) else {
        return Err(format!("unknown host {trimmed:?}"));
    };
    if !node.enabled {
        return Err(format!("host {trimmed:?} is disabled"));
    }
    HostEndpoint::from_node_config(node, state_dir)
}

fn quote_rsh_token(tok: &str) -> String {
    if !tok.is_empty()
        && tok.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'/' | b'=' | b':' | b'@')
        })
    {
        tok.to_string()
    } else {
        shell_single_quote(tok)
    }
}

fn format_remote_rsync_spec(ssh_target: &str, dir_with_slash: &str) -> String {
    let clean_target = ssh_target.trim();
    if dir_with_slash
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'_' | b'-'))
    {
        format!("{clean_target}:{dir_with_slash}")
    } else {
        format!("{clean_target}:{}", shell_single_quote(dir_with_slash))
    }
}

fn ensure_trailing_slash(path: &str) -> String {
    let norm = normalize_dir_str(path);
    if norm == "/" {
        "/".to_string()
    } else {
        format!("{norm}/")
    }
}

/// Build an `rsync -az` argv (NEVER passing `--delete`!) reusing
/// `SshExec::build_ssh_base_args()` when one side is `HostEndpoint::Ssh`.
///
/// Direct `Ssh -> Ssh` returns `Err` because `rsync` requires Hub staging between two remotes.
pub fn build_rsync_argv(
    source: &HostEndpoint,
    source_dir: &str,
    target: &HostEndpoint,
    target_dir: &str,
    extra_excludes: &[String],
) -> Result<Vec<String>, String> {
    validate_migration_path(source_dir)?;
    validate_migration_path(target_dir)?;
    for ex in extra_excludes {
        validate_exclude_pattern(ex)?;
    }

    let ssh_ep = match (source, target) {
        (HostEndpoint::Ssh { .. }, HostEndpoint::Ssh { .. }) => {
            return Err("direct ssh-to-ssh rsync requires Hub temporary staging".to_string());
        }
        (HostEndpoint::Ssh { .. }, HostEndpoint::Local) => Some(source),
        (HostEndpoint::Local, HostEndpoint::Ssh { .. }) => Some(target),
        (HostEndpoint::Local, HostEndpoint::Local) => None,
    };

    let mut argv = vec!["rsync".to_string(), "-az".to_string()];

    if let Some(ep) = ssh_ep {
        let ssh_exec = ep
            .to_ssh_exec()
            .ok_or_else(|| "missing SSH configuration".to_string())?;
        let mut rsh_parts = vec![quote_rsh_token(&ssh_exec.ssh_bin().to_string_lossy())];
        for arg in ssh_exec.build_ssh_base_args() {
            rsh_parts.push(quote_rsh_token(&arg));
        }
        argv.push("-e".to_string());
        argv.push(rsh_parts.join(" "));
    }

    for ex in DEFAULT_RSYNC_EXCLUDES {
        argv.push("--exclude".to_string());
        argv.push((*ex).to_string());
    }
    for ex in extra_excludes {
        argv.push("--exclude".to_string());
        argv.push(ex.trim().to_string());
    }

    let src_slash = ensure_trailing_slash(source_dir);
    let dst_slash = ensure_trailing_slash(target_dir);

    let src_arg = match source {
        HostEndpoint::Local => src_slash,
        HostEndpoint::Ssh { ssh_target, .. } => format_remote_rsync_spec(ssh_target, &src_slash),
    };
    let dst_arg = match target {
        HostEndpoint::Local => dst_slash,
        HostEndpoint::Ssh { ssh_target, .. } => format_remote_rsync_spec(ssh_target, &dst_slash),
    };

    argv.push("--".to_string());
    argv.push(src_arg);
    argv.push(dst_arg);
    Ok(argv)
}

// ---------------------------------------------------------------------------
// Local & SSH Endpoint File/Process Transport Helpers
// ---------------------------------------------------------------------------

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn create(prefix: &str) -> Result<Self, String> {
        let path = std::env::temp_dir().join(format!("{prefix}-{}", id::new_id("M")));
        fs::create_dir_all(&path)
            .map_err(|e| format!("failed to create staging dir {}: {e}", path.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o700));
        }
        Ok(Self { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn append_nvm_node_bins(dirs: &mut Vec<PathBuf>, base: &Path) {
    let versions = base.join("versions/node");
    if let Ok(rd) = fs::read_dir(&versions) {
        let mut bins: Vec<PathBuf> = rd
            .flatten()
            .map(|e| e.path().join("bin"))
            .filter(|p| p.is_dir())
            .collect();
        // Highest version directory first.
        bins.sort();
        bins.reverse();
        dirs.extend(bins);
    }
}

fn resolve_local_agent_bin(configured: &str, home: Option<&Path>) -> Option<PathBuf> {
    let trimmed = configured.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.contains('/') {
        let p = PathBuf::from(trimmed);
        return is_executable_file(&p).then_some(p);
    }
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default();

    if let Some(nvm_dir) = std::env::var_os("NVM_DIR") {
        append_nvm_node_bins(&mut dirs, Path::new(&nvm_dir));
    }
    if let Some(h) = home {
        dirs.push(h.join(".local/bin"));
        dirs.push(h.join(".cargo/bin"));
        dirs.push(h.join(".npm-global/bin"));
        dirs.push(h.join("bin"));
        append_nvm_node_bins(&mut dirs, &h.join(".nvm"));
    }
    dirs.push(PathBuf::from("/opt/homebrew/bin"));
    dirs.push(PathBuf::from("/usr/local/bin"));

    for dir in dirs {
        let cand = dir.join(trimmed);
        if is_executable_file(&cand) {
            return Some(cand);
        }
    }
    None
}

fn local_has_bin(name: &str) -> bool {
    resolve_local_agent_bin(name, None).is_some()
}

fn estimate_local_dir_bytes(root: &Path) -> Option<u64> {
    if !root.is_dir() {
        return None;
    }
    let excluded_names: Vec<&str> = DEFAULT_RSYNC_EXCLUDES
        .iter()
        .map(|s| s.trim_end_matches('/'))
        .collect();
    let mut stack = vec![root.to_path_buf()];
    let mut total: u64 = 0;
    let mut seen = 0usize;
    while let Some(dir) = stack.pop() {
        let Ok(rd) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in rd.flatten() {
            seen += 1;
            if seen > MAX_LOCAL_ESTIMATE_ENTRIES {
                return Some(total);
            }
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if excluded_names.iter().any(|ex| *ex == name_str) {
                continue;
            }
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_dir() {
                stack.push(entry.path());
            } else if ft.is_file() {
                if let Ok(meta) = entry.metadata() {
                    total = total.saturating_add(meta.len());
                }
            }
        }
    }
    Some(total)
}

async fn run_ssh_idempotent_bytes(
    ep: &HostEndpoint,
    script: String,
    timeout: Duration,
) -> Result<Vec<u8>, String> {
    let ssh = ep
        .to_ssh_exec()
        .ok_or_else(|| "endpoint is not SSH".to_string())?;
    let out =
        tokio::task::spawn_blocking(move || ssh.run_idempotent_shell_bytes(&script, None, timeout))
            .await
            .map_err(|e| format!("ssh join error: {e}"))?
            .map_err(|e| format!("ssh transport error: {e}"))?;
    if !out.success() {
        return Err(format!(
            "ssh script failed (exit {:?}): {}",
            out.exit_code,
            out.stderr.trim()
        ));
    }
    Ok(out.stdout)
}

async fn run_ssh_mutating_bytes(
    ep: &HostEndpoint,
    script: String,
    stdin: Option<Vec<u8>>,
    timeout: Duration,
) -> Result<Vec<u8>, String> {
    let ssh = ep
        .to_ssh_exec()
        .ok_or_else(|| "endpoint is not SSH".to_string())?;
    let out = tokio::task::spawn_blocking(move || {
        ssh.run_shell_bytes(&script, stdin.as_deref(), timeout)
    })
    .await
    .map_err(|e| format!("ssh join error: {e}"))?
    .map_err(|e| format!("ssh transport error: {e}"))?;
    if !out.success() {
        return Err(format!(
            "ssh script failed (exit {:?}): {}",
            out.exit_code,
            out.stderr.trim()
        ));
    }
    Ok(out.stdout)
}

async fn run_rsync_command(argv: Vec<String>) -> Result<(), String> {
    if argv.is_empty() {
        return Err("empty rsync argv".to_string());
    }
    let mut cmd = tokio::process::Command::new(&argv[0]);
    cmd.args(&argv[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let fut = cmd.output();
    let out = tokio::time::timeout(RSYNC_TIMEOUT, fut)
        .await
        .map_err(|_| format!("rsync timed out after {}s", RSYNC_TIMEOUT.as_secs()))?
        .map_err(|e| format!("failed to spawn rsync: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(format!(
            "rsync exited with {:?}: {}",
            out.status.code(),
            if stderr.is_empty() {
                "unknown error"
            } else {
                &stderr
            }
        ));
    }
    Ok(())
}

async fn ensure_endpoint_dir(ep: &HostEndpoint, dir: &str) -> Result<String, String> {
    validate_migration_path(dir)?;
    match ep {
        HostEndpoint::Local => {
            let p = PathBuf::from(dir);
            tokio::task::spawn_blocking(move || {
                fs::create_dir_all(&p).map_err(|e| format!("mkdir {}: {e}", p.display()))?;
                let canon = fs::canonicalize(&p).unwrap_or_else(|_| p.clone());
                Ok::<_, String>(canon.to_string_lossy().into_owned())
            })
            .await
            .map_err(|e| format!("mkdir join: {e}"))?
        }
        HostEndpoint::Ssh { .. } => {
            let dq = shell_single_quote(dir);
            let script = format!("TD={dq}\nmkdir -p \"$TD\" || exit 10\ncd \"$TD\" && pwd -P\n");
            let bytes = run_ssh_mutating_bytes(ep, script, None, SSH_PROBE_TIMEOUT).await?;
            let canon = String::from_utf8_lossy(&bytes).trim().to_string();
            if canon.is_empty() {
                Ok(dir.to_string())
            } else {
                Ok(canon)
            }
        }
    }
}

async fn read_endpoint_file(ep: &HostEndpoint, path: &str) -> Result<Vec<u8>, String> {
    validate_migration_path(path)?;
    match ep {
        HostEndpoint::Local => {
            let p = PathBuf::from(path);
            tokio::task::spawn_blocking(move || {
                fs::read(&p).map_err(|e| format!("read {}: {e}", p.display()))
            })
            .await
            .map_err(|e| format!("read join: {e}"))?
        }
        HostEndpoint::Ssh { .. } => {
            let pq = shell_single_quote(path);
            let script = format!(
                "P={pq}\n[ -f \"$P\" ] || {{ printf 'missing file: %s\\n' \"$P\" >&2; exit 2; }}\ncat \"$P\"\n"
            );
            run_ssh_idempotent_bytes(ep, script, SSH_TRANSFER_TIMEOUT).await
        }
    }
}

async fn write_endpoint_file(ep: &HostEndpoint, path: &str, bytes: Vec<u8>) -> Result<(), String> {
    validate_migration_path(path)?;
    match ep {
        HostEndpoint::Local => {
            let p = PathBuf::from(path);
            tokio::task::spawn_blocking(move || {
                atomic_write(&p, &bytes).map_err(|e| format!("write {}: {e}", p.display()))?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = fs::set_permissions(&p, fs::Permissions::from_mode(0o600));
                }
                Ok::<_, String>(())
            })
            .await
            .map_err(|e| format!("write join: {e}"))?
        }
        HostEndpoint::Ssh { .. } => {
            let pq = shell_single_quote(path);
            let script = format!(
                "umask 077\nDST={pq}\nDIR=$(dirname \"$DST\")\nmkdir -p \"$DIR\" || exit 10\nTMP=\"$DST.tmp.$$\"\nif ! cat > \"$TMP\"; then rm -f \"$TMP\" 2>/dev/null || true; exit 11; fi\nmv -f \"$TMP\" \"$DST\"\n"
            );
            run_ssh_mutating_bytes(ep, script, Some(bytes), SSH_TRANSFER_TIMEOUT).await?;
            Ok(())
        }
    }
}

async fn endpoint_path_exists(ep: &HostEndpoint, path: &str, is_dir: bool) -> Result<bool, String> {
    validate_migration_path(path)?;
    match ep {
        HostEndpoint::Local => {
            let p = PathBuf::from(path);
            tokio::task::spawn_blocking(move || if is_dir { p.is_dir() } else { p.is_file() })
                .await
                .map_err(|e| format!("exists join: {e}"))
        }
        HostEndpoint::Ssh { .. } => {
            let flag = if is_dir { "-d" } else { "-f" };
            let pq = shell_single_quote(path);
            let script =
                format!("if [ {flag} {pq} ]; then printf '1\\n'; else printf '0\\n'; fi\n");
            let out = run_ssh_idempotent_bytes(ep, script, SSH_PROBE_TIMEOUT).await?;
            Ok(String::from_utf8_lossy(&out).trim() == "1")
        }
    }
}

/// Download a directory `<parent>/<dir_name>` from `ep` into `<local_dest_parent>/<dir_name>`.
/// Returns `Ok(true)` if transferred, `Ok(false)` if directory does not exist on `ep`.
async fn pull_endpoint_dir(
    ep: &HostEndpoint,
    remote_parent: &str,
    dir_name: &str,
    local_dest_parent: &Path,
) -> Result<bool, String> {
    validate_migration_path(remote_parent)?;
    let safe_name = validate_id_segment(dir_name, "directory name")?;
    if !endpoint_path_exists(
        ep,
        &format!("{}/{safe_name}", normalize_dir_str(remote_parent)),
        true,
    )
    .await?
    {
        return Ok(false);
    }
    match ep {
        HostEndpoint::Local => {
            let src = PathBuf::from(normalize_dir_str(remote_parent)).join(&safe_name);
            let dst = local_dest_parent.join(&safe_name);
            tokio::task::spawn_blocking(move || copy_dir_recursive(&src, &dst))
                .await
                .map_err(|e| format!("copy dir join: {e}"))??;
            Ok(true)
        }
        HostEndpoint::Ssh { .. } => {
            let parent_q = shell_single_quote(&normalize_dir_str(remote_parent));
            let name_q = shell_single_quote(&safe_name);
            let script = format!("tar -C {parent_q} -cf - {name_q}\n");
            let tar_bytes = run_ssh_idempotent_bytes(ep, script, SSH_TRANSFER_TIMEOUT).await?;
            let dest = local_dest_parent.to_path_buf();
            tokio::task::spawn_blocking(move || untar_bytes(&tar_bytes, &dest))
                .await
                .map_err(|e| format!("untar join: {e}"))??;
            Ok(true)
        }
    }
}

/// Upload a local staged directory `<local_src_parent>/<dir_name>` into `<target_parent>/<dir_name>`.
async fn push_endpoint_dir(
    ep: &HostEndpoint,
    local_src_parent: &Path,
    dir_name: &str,
    target_parent: &str,
) -> Result<(), String> {
    validate_migration_path(target_parent)?;
    let safe_name = validate_id_segment(dir_name, "directory name")?;
    let src_dir = local_src_parent.join(&safe_name);
    if !src_dir.is_dir() {
        return Ok(());
    }
    match ep {
        HostEndpoint::Local => {
            let dst = PathBuf::from(normalize_dir_str(target_parent)).join(&safe_name);
            tokio::task::spawn_blocking(move || copy_dir_recursive(&src_dir, &dst))
                .await
                .map_err(|e| format!("push dir join: {e}"))?
        }
        HostEndpoint::Ssh { .. } => {
            let src_parent = local_src_parent.to_path_buf();
            let name_clone = safe_name.clone();
            let tar_bytes =
                tokio::task::spawn_blocking(move || tar_dir_bytes(&src_parent, &name_clone))
                    .await
                    .map_err(|e| format!("tar join: {e}"))??;
            let tp_q = shell_single_quote(&normalize_dir_str(target_parent));
            let script = format!(
                "umask 077\nTP={tp_q}\nmkdir -p \"$TP\" || exit 10\ntar -C \"$TP\" -xf -\n"
            );
            run_ssh_mutating_bytes(ep, script, Some(tar_bytes), SSH_TRANSFER_TIMEOUT).await?;
            Ok(())
        }
    }
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<(), String> {
    fs::create_dir_all(dst).map_err(|e| format!("mkdir {}: {e}", dst.display()))?;
    let rd = fs::read_dir(src).map_err(|e| format!("read_dir {}: {e}", src.display()))?;
    for entry in rd {
        let entry = entry.map_err(|e| format!("dir entry {}: {e}", src.display()))?;
        let ft = entry
            .file_type()
            .map_err(|e| format!("file_type {}: {e}", entry.path().display()))?;
        let target = dst.join(entry.file_name());
        if ft.is_dir() {
            copy_dir_recursive(&entry.path(), &target)?;
        } else if ft.is_file() {
            fs::copy(entry.path(), &target).map_err(|e| {
                format!(
                    "copy {} -> {}: {e}",
                    entry.path().display(),
                    target.display()
                )
            })?;
        }
    }
    Ok(())
}

fn tar_dir_bytes(parent: &Path, dir_name: &str) -> Result<Vec<u8>, String> {
    let out = Command::new("tar")
        .env("COPYFILE_DISABLE", "1")
        .arg("-C")
        .arg(parent)
        .arg("-cf")
        .arg("-")
        .arg(dir_name)
        .output()
        .map_err(|e| format!("failed to run tar: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "tar pack failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(out.stdout)
}

fn untar_bytes(tar_bytes: &[u8], dest_parent: &Path) -> Result<(), String> {
    fs::create_dir_all(dest_parent).map_err(|e| format!("mkdir {}: {e}", dest_parent.display()))?;
    let mut child = Command::new("tar")
        .arg("-C")
        .arg(dest_parent)
        .arg("-xf")
        .arg("-")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("failed to spawn tar unpack: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(tar_bytes)
            .map_err(|e| format!("failed writing tar stdin: {e}"))?;
    }
    let out = child
        .wait_with_output()
        .map_err(|e| format!("tar unpack wait failed: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "tar unpack failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Preflight Probe Helpers
// ---------------------------------------------------------------------------

#[derive(Debug, Default)]
struct EndpointProbe {
    home: Option<String>,
    has_rsync: bool,
    has_sqlite3: bool,
    has_agent_bin: bool,
    dir_exists: bool,
    dir_has_files: bool,
    estimated_bytes: Option<u64>,
}

async fn probe_endpoint(
    core: &Core,
    ep: &HostEndpoint,
    agent: AgentKind,
    dir_to_check: Option<&str>,
    estimate_dir: Option<&str>,
) -> Result<EndpointProbe, String> {
    let bin_cfg = ep.agent_bin(&core.inner.cfg, agent);
    match ep {
        HostEndpoint::Local => {
            let home_opt = core.effective_home_dir();
            let dir_owned = dir_to_check.map(str::to_string);
            let est_owned = estimate_dir.map(str::to_string);
            tokio::task::spawn_blocking(move || {
                let home_str = home_opt
                    .as_ref()
                    .map(|p| normalize_dir_str(&p.to_string_lossy()));
                let has_rsync = local_has_bin("rsync");
                let has_sqlite3 = local_has_bin("sqlite3");
                let has_agent_bin =
                    resolve_local_agent_bin(&bin_cfg, home_opt.as_deref()).is_some();
                let (dir_exists, dir_has_files) = match dir_owned.as_deref() {
                    Some(d) => {
                        let expanded = expand_tilde_with_home(d, home_str.as_deref());
                        let p = Path::new(&expanded);
                        let exists = p.is_dir();
                        let has_files =
                            exists && fs::read_dir(p).ok().and_then(|mut rd| rd.next()).is_some();
                        (exists, has_files)
                    }
                    None => (false, false),
                };
                let estimated_bytes = est_owned
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .and_then(|d| estimate_local_dir_bytes(Path::new(d)));
                Ok(EndpointProbe {
                    home: home_str,
                    has_rsync,
                    has_sqlite3,
                    has_agent_bin,
                    dir_exists,
                    dir_has_files,
                    estimated_bytes,
                })
            })
            .await
            .map_err(|e| format!("local probe join: {e}"))?
        }
        HostEndpoint::Ssh { .. } => {
            let bin_q = shell_single_quote(&bin_cfg);
            let check_dir_q = shell_single_quote(dir_to_check.unwrap_or(""));
            let est_dir_q = shell_single_quote(estimate_dir.unwrap_or(""));
            let script = format!(
                r#"{bootstrap}
printf 'HOME=%s\n' "$HOME"
if command -v rsync >/dev/null 2>&1; then printf 'RSYNC=1\n'; else printf 'RSYNC=0\n'; fi
if command -v sqlite3 >/dev/null 2>&1; then printf 'SQLITE3=1\n'; else printf 'SQLITE3=0\n'; fi
if command -v {bin_q} >/dev/null 2>&1; then printf 'AGENT_BIN=1\n'; else printf 'AGENT_BIN=0\n'; fi
CHK={check_dir_q}
case "$CHK" in
  "~") CHK="$HOME" ;;
  "~/"*) CHK="$HOME/${{CHK#~/}}" ;;
esac
if [ -n "$CHK" ] && [ -d "$CHK" ]; then
  printf 'DIR_EXISTS=1\n'
  if [ -n "$(ls -A "$CHK" 2>/dev/null | head -n 1)" ]; then
    printf 'DIR_HAS_FILES=1\n'
  else
    printf 'DIR_HAS_FILES=0\n'
  fi
else
  printf 'DIR_EXISTS=0\nDIR_HAS_FILES=0\n'
fi
EST={est_dir_q}
if [ -n "$EST" ] && [ -d "$EST" ]; then
  _kb=$(du -sk "$EST" 2>/dev/null | awk 'NR==1 {{print $1}}')
  if [ -n "$_kb" ]; then printf 'EST_KB=%s\n' "$_kb"; fi
fi
"#,
                bootstrap = REMOTE_PATH_WITH_NVM_BOOTSTRAP,
                bin_q = bin_q,
                check_dir_q = check_dir_q,
                est_dir_q = est_dir_q,
            );
            let bytes = run_ssh_idempotent_bytes(ep, script, SSH_PROBE_TIMEOUT).await?;
            let text = String::from_utf8_lossy(&bytes);
            let mut probe = EndpointProbe::default();
            for line in text.lines() {
                if let Some(v) = line.strip_prefix("HOME=") {
                    let h = normalize_dir_str(v);
                    if !h.is_empty() {
                        probe.home = Some(h);
                    }
                } else if let Some(v) = line.strip_prefix("RSYNC=") {
                    probe.has_rsync = v.trim() == "1";
                } else if let Some(v) = line.strip_prefix("SQLITE3=") {
                    probe.has_sqlite3 = v.trim() == "1";
                } else if let Some(v) = line.strip_prefix("AGENT_BIN=") {
                    probe.has_agent_bin = v.trim() == "1";
                } else if let Some(v) = line.strip_prefix("DIR_EXISTS=") {
                    probe.dir_exists = v.trim() == "1";
                } else if let Some(v) = line.strip_prefix("DIR_HAS_FILES=") {
                    probe.dir_has_files = v.trim() == "1";
                } else if let Some(v) = line.strip_prefix("EST_KB=") {
                    if let Ok(kb) = v.trim().parse::<u64>() {
                        probe.estimated_bytes = Some(kb.saturating_mul(1024));
                    }
                }
            }
            Ok(probe)
        }
    }
}

fn resolve_resume_id_from_record(core: &Core, s: &SessionRecord) -> Option<String> {
    let direct = s
        .resume_id
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_string)
        .or_else(|| canonical_external_session_id(s))
        .or_else(|| {
            s.transcript_path
                .as_deref()
                .and_then(|p| extract_session_id_from_transcript_path(s.agent, Path::new(p)))
        });
    if direct.is_some() {
        return direct;
    }
    if s.is_local_host() {
        let home = core.effective_home_dir();
        if let Some(tp) = resolve_transcript_path_with_home(home.as_deref(), s) {
            return extract_session_id_from_transcript_path(s.agent, &tp);
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Public Async Orchestration: Preflight & 5-Stage Migration Job
// ---------------------------------------------------------------------------

/// Compute a read-only preflight report before migrating `session_id` to `req.target_host`.
pub async fn run_preflight(
    core: &Core,
    session_id: &SessionId,
    req: &MigratePreflightReq,
) -> Result<MigratePreflightReport, ApiError> {
    let session = {
        let st = lock(&core.inner.state);
        st.sessions
            .get(session_id)
            .cloned()
            .ok_or_else(|| ApiError::not_found(format!("session {session_id}")))?
    };

    if session.is_subagent || session.agent.is_shell() {
        return Err(ApiError::bad_request(
            "only root claude/codex/agy sessions can be migrated",
        ));
    }
    if session.state == SessionState::Ended {
        return Err(ApiError::bad_request("cannot migrate an ended session"));
    }

    let source_host = HostId::new(session.effective_host_id());
    let target_host = {
        let t = req.target_host.as_str().trim();
        if t.is_empty() {
            return Err(ApiError::bad_request("target_host cannot be empty"));
        }
        HostId::new(t)
    };

    if target_host.as_str() != LOCAL_HOST_ID
        && !core
            .node_config_for(target_host.as_str())
            .is_some_and(|n| n.enabled)
        && !core.has_remote_provider(&target_host)
    {
        return Err(ApiError::not_found(format!(
            "unknown target host {target_host}"
        )));
    }

    let agent = session.agent;
    let source_cwd = session
        .cwd
        .clone()
        .or_else(|| session.git_root.clone())
        .map(|s| normalize_dir_str(&s))
        .unwrap_or_default();
    let source_is_suspended = session.state == SessionState::Suspended;
    let resume_id = resolve_resume_id_from_record(core, &session);
    let agent_allowed_on_target = core
        .inner
        .cfg
        .agents
        .is_host_allowed(agent, target_host.as_str());

    if let Some(explicit_dir) = req.target_dir.as_deref().filter(|s| !s.trim().is_empty()) {
        validate_migration_path(explicit_dir).map_err(ApiError::bad_request)?;
    }

    let cfg_now = core.cfg_with_current_nodes();
    let source_ep_res =
        resolve_host_endpoint(&cfg_now, &core.inner.state_dir, source_host.as_str());
    let target_ep_res =
        resolve_host_endpoint(&cfg_now, &core.inner.state_dir, target_host.as_str());

    let mut warnings: Vec<String> = Vec::new();
    let mut native_block_reason: Option<String> = None;
    let mut rsync_block_reason: Option<String> = None;

    let src_probe = match &source_ep_res {
        Ok(ep) => match probe_endpoint(
            core,
            ep,
            agent,
            None,
            (!source_cwd.is_empty()).then_some(source_cwd.as_str()),
        )
        .await
        {
            Ok(p) => Some(p),
            Err(e) => {
                warnings.push(format!("source host probe warning: {e}"));
                None
            }
        },
        Err(reason) => {
            native_block_reason = Some(format!(
                "Native migration unavailable: {reason} (use Handoff mode instead)"
            ));
            rsync_block_reason = Some(format!("Rsync unavailable: {reason} (code_sync = none)"));
            None
        }
    };

    let source_home = src_probe.as_ref().and_then(|p| p.home.as_deref());

    // Probe target home first if we don't have an explicit target_dir yet.
    let (tgt_probe, target_home, suggested_target_dir, target_dir) = match &target_ep_res {
        Ok(ep) => {
            let initial_probe =
                probe_endpoint(core, ep, agent, req.target_dir.as_deref(), None).await;
            match initial_probe {
                Ok(mut p) => {
                    let th = p.home.clone();
                    let suggested = suggest_target_dir(&source_cwd, source_home, th.as_deref());
                    let resolved_target = match req
                        .target_dir
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        Some(explicit) => {
                            normalize_dir_str(&expand_tilde_with_home(explicit, th.as_deref()))
                        }
                        None => suggested.clone(),
                    };
                    if req.target_dir.is_none() && !resolved_target.is_empty() {
                        if let Ok(p2) =
                            probe_endpoint(core, ep, agent, Some(&resolved_target), None).await
                        {
                            p.dir_exists = p2.dir_exists;
                            p.dir_has_files = p2.dir_has_files;
                        }
                    }
                    (Some(p), th, suggested, resolved_target)
                }
                Err(e) => {
                    warnings.push(format!("target host probe warning: {e}"));
                    let suggested = suggest_target_dir(&source_cwd, source_home, None);
                    let resolved = req
                        .target_dir
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(normalize_dir_str)
                        .unwrap_or_else(|| suggested.clone());
                    (None, None, suggested, resolved)
                }
            }
        }
        Err(reason) => {
            if native_block_reason.is_none() {
                native_block_reason = Some(format!(
                    "Native migration unavailable: {reason} (use Handoff mode instead)"
                ));
            }
            if rsync_block_reason.is_none() {
                rsync_block_reason =
                    Some(format!("Rsync unavailable: {reason} (code_sync = none)"));
            }
            let suggested = suggest_target_dir(&source_cwd, source_home, None);
            let resolved = req
                .target_dir
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(normalize_dir_str)
                .unwrap_or_else(|| suggested.clone());
            warnings.push(format!(
                "Target host {target_host} is an HTTP-only peer without ssh_target; Handoff mode will spawn there directly."
            ));
            (None, None, suggested, resolved)
        }
    };
    let _ = target_home;

    // Evaluate Native eligibility.
    if native_block_reason.is_none() {
        if !agent_allowed_on_target {
            native_block_reason = Some(format!(
                "spawning {agent} on {target_host} is disabled by [agents.{agent}].allowed_hosts"
            ));
        } else if source_cwd.is_empty() {
            native_block_reason = Some("source session has no working directory".to_string());
        } else if target_dir.is_empty() {
            native_block_reason = Some("target directory could not be resolved".to_string());
        } else if resume_id.is_none() {
            native_block_reason = Some(
                "session has no resumable conversation ID yet (interact once or use Handoff mode)"
                    .to_string(),
            );
        } else if let Some(tp) = &tgt_probe {
            if !tp.has_agent_bin {
                native_block_reason = Some(format!(
                    "{agent} CLI binary not found on target host {target_host}"
                ));
            } else if agent == AgentKind::Agy && !tp.has_sqlite3 {
                native_block_reason = Some(format!(
                    "sqlite3 CLI is required on target host {target_host} for AGY migration"
                ));
            }
        }
    }

    if agent == AgentKind::Agy && native_block_reason.is_none() && !local_has_bin("sqlite3") {
        native_block_reason =
            Some("sqlite3 CLI is required on Hub for AGY session rewriting".to_string());
    }

    // Evaluate Rsync eligibility.
    if rsync_block_reason.is_none() {
        if source_cwd.is_empty() {
            rsync_block_reason = Some("source session has no working directory".to_string());
        } else if target_dir.is_empty() {
            rsync_block_reason = Some("target directory could not be resolved".to_string());
        } else if source_host == target_host && source_cwd == target_dir {
            rsync_block_reason = Some("source and target directory are identical".to_string());
        } else if !local_has_bin("rsync") {
            rsync_block_reason = Some("rsync binary not found on Hub".to_string());
        } else if src_probe.as_ref().is_some_and(|p| !p.has_rsync) {
            rsync_block_reason = Some(format!("rsync binary not found on {source_host}"));
        } else if tgt_probe.as_ref().is_some_and(|p| !p.has_rsync) {
            rsync_block_reason = Some(format!("rsync binary not found on {target_host}"));
        }
    }

    if !agent_allowed_on_target {
        warnings.push(format!(
            "Host policy [agents.{agent}].allowed_hosts blocks spawning {agent} on {target_host}."
        ));
    }

    let target_dir_exists = tgt_probe.as_ref().is_some_and(|p| p.dir_exists);
    let target_dir_has_files = tgt_probe.as_ref().is_some_and(|p| p.dir_has_files);
    if target_dir_has_files {
        warnings.push(format!(
            "Target directory {target_dir} already contains files; rsync updates matching files without --delete."
        ));
    }
    if source_host == target_host && source_cwd == target_dir {
        warnings.push("Source and target host/directory are identical.".to_string());
    }
    if let (Some(req_mode), Some(reason)) = (req.mode, native_block_reason.as_deref()) {
        if req_mode == MigrateMode::Native {
            warnings.push(reason.to_string());
        }
    }
    if let (Some(req_sync), Some(reason)) = (req.code_sync, rsync_block_reason.as_deref()) {
        if req_sync == CodeSyncMode::Rsync {
            warnings.push(reason.to_string());
        }
    }

    let can_native = native_block_reason.is_none();
    let can_rsync = rsync_block_reason.is_none();
    let default_mode = if can_native {
        MigrateMode::Native
    } else {
        MigrateMode::Handoff
    };
    let default_code_sync = if can_rsync {
        CodeSyncMode::Rsync
    } else {
        CodeSyncMode::None
    };

    Ok(MigratePreflightReport {
        session_id: session_id.clone(),
        source_host,
        target_host,
        agent,
        source_cwd,
        suggested_target_dir,
        target_dir,
        resume_id,
        can_native,
        native_block_reason,
        can_rsync,
        rsync_block_reason,
        default_mode,
        default_code_sync,
        source_is_suspended,
        target_dir_exists,
        target_dir_has_files,
        estimated_code_bytes: src_probe.and_then(|p| p.estimated_bytes),
        agent_allowed_on_target,
        warnings,
    })
}

/// Execute the full 5-stage cross-host session migration pipeline, invoking `on_progress`
/// on every stage transition until `Done` or `Failed`.
pub async fn run_migration_job(
    core: Core,
    mut job: MigrateJobRecord,
    req: MigrateSessionReq,
    on_progress: impl Fn(MigrateJobRecord) + Send + Sync + 'static,
) {
    if let Some(mode) = req.mode {
        job.mode = mode;
    }
    if let Some(code_sync) = req.code_sync {
        job.code_sync = code_sync;
    }
    // ------------------------------------------------------------------
    // Stage 0: Preflight validation
    // ------------------------------------------------------------------
    job.start_stage(
        MigrateStage::Preflight,
        "Validating session, target host policy, and endpoints",
        &on_progress,
    );

    let source_session = {
        let st = lock(&core.inner.state);
        st.sessions.get(&job.source_session_id).cloned()
    };
    let Some(source_session) = source_session else {
        job.fail_stage(
            MigrateStage::Preflight,
            format!("source session {} not found", job.source_session_id),
            &on_progress,
        );
        return;
    };
    if source_session.is_subagent || source_session.agent.is_shell() {
        job.fail_stage(
            MigrateStage::Preflight,
            "only root claude/codex/agy sessions can be migrated",
            &on_progress,
        );
        return;
    }
    if source_session.state == SessionState::Ended {
        job.fail_stage(
            MigrateStage::Preflight,
            "cannot migrate an ended session",
            &on_progress,
        );
        return;
    }

    let agent = source_session.agent;
    let source_host = HostId::new(source_session.effective_host_id());
    let target_host = HostId::new(req.target_host.as_str().trim());
    if target_host.is_empty() {
        job.fail_stage(
            MigrateStage::Preflight,
            "target_host cannot be empty",
            &on_progress,
        );
        return;
    }

    if !core
        .inner
        .cfg
        .agents
        .is_host_allowed(agent, target_host.as_str())
    {
        job.fail_stage(
            MigrateStage::Preflight,
            format!(
                "spawning {agent} on host {target_host:?} is disabled by [agents.{agent}].allowed_hosts"
            ),
            &on_progress,
        );
        return;
    }

    if target_host.as_str() != LOCAL_HOST_ID
        && !core
            .node_config_for(target_host.as_str())
            .is_some_and(|n| n.enabled)
        && !core.has_remote_provider(&target_host)
    {
        job.fail_stage(
            MigrateStage::Preflight,
            format!("unknown target host {target_host}"),
            &on_progress,
        );
        return;
    }

    if let Some(sess) = req
        .tmux_session
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if sess.contains([':', '.']) || sess.chars().any(char::is_control) {
            job.fail_stage(
                MigrateStage::Preflight,
                format!("invalid tmux session name {sess:?}"),
                &on_progress,
            );
            return;
        }
    }
    if let Some(win) = req
        .window_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if win.chars().any(char::is_control) {
            job.fail_stage(
                MigrateStage::Preflight,
                "window_name contains control characters",
                &on_progress,
            );
            return;
        }
    }
    for ex in &req.extra_excludes {
        if let Err(e) = validate_exclude_pattern(ex) {
            job.fail_stage(MigrateStage::Preflight, e, &on_progress);
            return;
        }
    }

    let source_cwd = source_session
        .cwd
        .clone()
        .or_else(|| source_session.git_root.clone())
        .map(|s| normalize_dir_str(&s))
        .unwrap_or_default();

    let cfg_now = core.cfg_with_current_nodes();
    let source_ep =
        match resolve_host_endpoint(&cfg_now, &core.inner.state_dir, source_host.as_str()) {
            Ok(ep) => Some(ep),
            Err(reason) => {
                if job.mode == MigrateMode::Native || job.code_sync == CodeSyncMode::Rsync {
                    job.fail_stage(MigrateStage::Preflight, reason, &on_progress);
                    return;
                }
                None
            }
        };
    let target_ep =
        match resolve_host_endpoint(&cfg_now, &core.inner.state_dir, target_host.as_str()) {
            Ok(ep) => Some(ep),
            Err(reason) => {
                if job.mode == MigrateMode::Native || job.code_sync == CodeSyncMode::Rsync {
                    job.fail_stage(MigrateStage::Preflight, reason, &on_progress);
                    return;
                }
                None
            }
        };

    if (job.mode == MigrateMode::Native || job.code_sync == CodeSyncMode::Rsync)
        && source_cwd.is_empty()
    {
        job.fail_stage(
            MigrateStage::Preflight,
            "source session has no working directory",
            &on_progress,
        );
        return;
    }

    let source_home = match &source_ep {
        Some(ep) => match resolve_endpoint_home(&core, ep).await {
            Ok(h) => Some(h),
            Err(e) if job.mode == MigrateMode::Native => {
                job.fail_stage(
                    MigrateStage::Preflight,
                    format!("failed resolving source HOME: {e}"),
                    &on_progress,
                );
                return;
            }
            Err(_) => None,
        },
        None => None,
    };
    let target_home = match &target_ep {
        Some(ep) => match resolve_endpoint_home(&core, ep).await {
            Ok(h) => Some(h),
            Err(e) if job.mode == MigrateMode::Native => {
                job.fail_stage(
                    MigrateStage::Preflight,
                    format!("failed resolving target HOME: {e}"),
                    &on_progress,
                );
                return;
            }
            Err(_) => None,
        },
        None => None,
    };

    let target_dir_raw = req
        .target_dir
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| expand_tilde_with_home(s, target_home.as_deref()))
        .unwrap_or_else(|| {
            suggest_target_dir(&source_cwd, source_home.as_deref(), target_home.as_deref())
        });

    if let Err(e) = validate_migration_path(&target_dir_raw) {
        job.fail_stage(MigrateStage::Preflight, e, &on_progress);
        return;
    }
    let mut target_dir = normalize_dir_str(&target_dir_raw);
    job.target_dir = target_dir.clone();
    job.finish_stage(
        MigrateStage::Preflight,
        "done",
        format!(
            "Preflight ok ({} -> {}, target_dir={})",
            job.source_host, job.target_host, target_dir
        ),
        &on_progress,
    );

    // ------------------------------------------------------------------
    // Stage 1: SuspendSource
    // ------------------------------------------------------------------
    let mut resume_id = resolve_resume_id_from_record(&core, &source_session);
    if source_session.state == SessionState::Suspended {
        job.finish_stage(
            MigrateStage::SuspendSource,
            "done",
            "Source session already suspended; preserved intact",
            &on_progress,
        );
    } else if job.mode == MigrateMode::Native || (req.suspend_source && resume_id.is_some()) {
        job.start_stage(
            MigrateStage::SuspendSource,
            "Suspending source session to flush state and release process",
            &on_progress,
        );
        if source_session.pane.is_none() {
            if job.mode == MigrateMode::Native && resume_id.is_none() {
                job.fail_stage(
                    MigrateStage::SuspendSource,
                    "source session has no pane and no resume_id",
                    &on_progress,
                );
                return;
            }
            job.finish_stage(
                MigrateStage::SuspendSource,
                "done",
                "Source session has no live pane; continuing",
                &on_progress,
            );
        } else {
            match core.suspend_session(&job.source_session_id, false).await {
                Ok(val) => {
                    if let Some(rid) = val
                        .get("resume_id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        resume_id = Some(rid.to_string());
                    } else {
                        let refreshed = {
                            let st = lock(&core.inner.state);
                            st.sessions.get(&job.source_session_id).cloned()
                        };
                        if let Some(r) = refreshed {
                            resume_id = resolve_resume_id_from_record(&core, &r).or(resume_id);
                        }
                    }
                    tokio::time::sleep(SQLITE_FLUSH_WAIT).await;
                    job.finish_stage(
                        MigrateStage::SuspendSource,
                        "done",
                        "Source session suspended cleanly",
                        &on_progress,
                    );
                }
                Err(e) if e.code == ErrorCode::Conflict => {
                    job.finish_stage(
                        MigrateStage::SuspendSource,
                        "done",
                        "Source session already suspended; preserved intact",
                        &on_progress,
                    );
                }
                Err(e) => {
                    if job.mode == MigrateMode::Native {
                        job.fail_stage(
                            MigrateStage::SuspendSource,
                            format!("failed to suspend source session: {}", e.message),
                            &on_progress,
                        );
                        return;
                    }
                    job.warnings.push(format!(
                        "Could not suspend source session before Handoff ({}); continuing.",
                        e.message
                    ));
                    job.finish_stage(
                        MigrateStage::SuspendSource,
                        "skipped",
                        "Suspend skipped with warning",
                        &on_progress,
                    );
                }
            }
        }
    } else {
        job.skip_stage(
            MigrateStage::SuspendSource,
            "Source session kept running (Handoff mode)",
            &on_progress,
        );
    }

    job.resume_id = resume_id.clone();

    if job.mode == MigrateMode::Native && resume_id.is_none() {
        job.fail_stage(
            MigrateStage::TransferState,
            "Native migration requires a resumable session/conversation ID",
            &on_progress,
        );
        return;
    }

    // ------------------------------------------------------------------
    // Stage 2: SyncCode
    // ------------------------------------------------------------------
    if job.code_sync == CodeSyncMode::Rsync {
        let (Some(src_ep), Some(tgt_ep)) = (source_ep.as_ref(), target_ep.as_ref()) else {
            job.fail_stage(
                MigrateStage::SyncCode,
                "rsync requires SSH-accessible endpoints",
                &on_progress,
            );
            return;
        };
        job.start_stage(
            MigrateStage::SyncCode,
            format!("Syncing workspace code ({source_cwd} -> {target_dir})"),
            &on_progress,
        );
        if let Err(e) = sync_code_between_endpoints(
            src_ep,
            &source_cwd,
            tgt_ep,
            &target_dir,
            &req.extra_excludes,
        )
        .await
        {
            job.fail_stage(MigrateStage::SyncCode, e, &on_progress);
            return;
        }
        job.finish_stage(
            MigrateStage::SyncCode,
            "done",
            "Workspace code synced via rsync",
            &on_progress,
        );
    } else {
        job.skip_stage(
            MigrateStage::SyncCode,
            "Code sync skipped (code_sync = none)",
            &on_progress,
        );
    }

    // Ensure target directory exists when target is SSH/Local (resolves canonical path if symlinked).
    if let Some(tgt_ep) = target_ep.as_ref() {
        if job.mode == MigrateMode::Native {
            match ensure_endpoint_dir(tgt_ep, &target_dir).await {
                Ok(canon) if !canon.is_empty() && canon != target_dir => {
                    // Preserve canonical path for Claude/Codex/AGY path matching when target is a symlink.
                    target_dir = canon;
                    job.target_dir = target_dir.clone();
                }
                Ok(_) => {}
                Err(e) => {
                    job.fail_stage(
                        MigrateStage::TransferState,
                        format!("failed preparing target directory {target_dir}: {e}"),
                        &on_progress,
                    );
                    return;
                }
            }
        }
    }

    // ------------------------------------------------------------------
    // Stage 3: TransferState (Native rewrite OR Handoff markdown packet)
    // ------------------------------------------------------------------
    let mut target_transcript_path: Option<String> = None;
    let mut handoff_bundle: Option<PreparedHandoff> = None;

    match job.mode {
        MigrateMode::Native => {
            let rid = resume_id.as_deref().unwrap_or("");
            let (Some(src_ep), Some(tgt_ep)) = (source_ep.as_ref(), target_ep.as_ref()) else {
                job.fail_stage(
                    MigrateStage::TransferState,
                    "Native migration requires SSH/Local endpoints",
                    &on_progress,
                );
                return;
            };
            let (Some(sh), Some(th)) = (source_home.as_deref(), target_home.as_deref()) else {
                job.fail_stage(
                    MigrateStage::TransferState,
                    "missing source or target HOME directory",
                    &on_progress,
                );
                return;
            };
            job.start_stage(
                MigrateStage::TransferState,
                format!("Transferring and rewriting {agent} native session state ({rid})"),
                &on_progress,
            );
            let res = match agent {
                AgentKind::Claude => {
                    transfer_claude_state(
                        src_ep,
                        tgt_ep,
                        sh,
                        th,
                        &source_cwd,
                        &target_dir,
                        rid,
                        source_session.transcript_path.as_deref(),
                    )
                    .await
                }
                AgentKind::Codex => {
                    transfer_codex_state(
                        src_ep,
                        tgt_ep,
                        sh,
                        th,
                        &source_cwd,
                        &target_dir,
                        rid,
                        source_session.transcript_path.as_deref(),
                        &mut job.warnings,
                    )
                    .await
                }
                AgentKind::Agy => {
                    transfer_agy_state(
                        src_ep,
                        tgt_ep,
                        sh,
                        th,
                        &source_cwd,
                        &target_dir,
                        rid,
                        &mut job.warnings,
                    )
                    .await
                }
                AgentKind::Dsh => Err("cannot transfer state for dsh yet".to_string()),
                AgentKind::Shell => Err("cannot transfer state for shell".to_string()),
            };
            match res {
                Ok(tp) => {
                    target_transcript_path = tp;
                    job.finish_stage(
                        MigrateStage::TransferState,
                        "done",
                        format!("Native {agent} session state transferred and rewritten"),
                        &on_progress,
                    );
                }
                Err(e) => {
                    job.fail_stage(MigrateStage::TransferState, e, &on_progress);
                    return;
                }
            }
        }
        MigrateMode::Handoff => {
            job.start_stage(
                MigrateStage::TransferState,
                "Building markdown task handoff packet from source transcript",
                &on_progress,
            );
            let prepared = prepare_handoff_packet(
                &core,
                &source_session,
                &source_host,
                &target_dir,
                resume_id.as_deref(),
            )
            .await;
            handoff_bundle = Some(prepared);
            job.finish_stage(
                MigrateStage::TransferState,
                "done",
                "Handoff packet formatted",
                &on_progress,
            );
        }
    }

    // ------------------------------------------------------------------
    // Stage 4: LaunchTarget
    // ------------------------------------------------------------------
    job.start_stage(
        MigrateStage::LaunchTarget,
        format!("Launching target {agent} session on {target_host}"),
        &on_progress,
    );

    let launched = match job.mode {
        MigrateMode::Native => {
            let rid = resume_id.clone().unwrap_or_default();
            let tgt_ep = target_ep.as_ref().expect("validated in preflight");
            launch_native_target(
                &core,
                &source_session,
                &target_host,
                tgt_ep,
                &target_dir,
                &rid,
                target_transcript_path.clone(),
                &req,
            )
            .await
        }
        MigrateMode::Handoff => {
            let prepared = handoff_bundle.expect("prepared in Stage 3");
            launch_handoff_target(
                &core,
                &source_session,
                &target_host,
                target_ep.as_ref(),
                &target_dir,
                prepared,
                &req,
            )
            .await
        }
    };

    let launch_info = match launched {
        Ok(info) => info,
        Err(e) => {
            job.fail_stage(MigrateStage::LaunchTarget, e, &on_progress);
            return;
        }
    };

    job.target_session_id = Some(launch_info.session_id.clone());
    job.target_pane_id = Some(launch_info.pane_id.clone());
    job.target_tmux_target = launch_info.tmux_target.clone();
    job.finish_stage(
        MigrateStage::LaunchTarget,
        "done",
        format!(
            "Target session {} launched in pane {}",
            launch_info.session_id, launch_info.pane_id
        ),
        &on_progress,
    );

    // ------------------------------------------------------------------
    // Stage 5: VerifyTarget
    // ------------------------------------------------------------------
    job.start_stage(
        MigrateStage::VerifyTarget,
        "Verifying target pane liveness and syncing host state",
        &on_progress,
    );

    tokio::time::sleep(Duration::from_millis(400)).await;

    if let Err(e) = verify_target_pane_alive(
        &core,
        &target_host,
        target_ep.as_ref(),
        &launch_info.pane_id,
    )
    .await
    {
        job.fail_stage(MigrateStage::VerifyTarget, e, &on_progress);
        return;
    }

    if target_host.as_str() == LOCAL_HOST_ID {
        core.sync_discovered_panes().await;
    } else {
        core.sync_remote_host(&target_host).await;
    }

    // Reconcile final session_id in case discovery linked a hook-backed session onto the pane.
    {
        let st = lock(&core.inner.state);
        if let Some(matched) = st.sessions.values().find(|s| {
            !s.is_subagent
                && s.state != SessionState::Ended
                && s.pane.as_ref() == Some(&launch_info.pane_id)
        }) {
            job.target_session_id = Some(matched.session_id.clone());
            if matched.tmux_target.is_some() {
                job.target_tmux_target = matched.tmux_target.clone();
            }
        }
    }

    job.finish_stage(
        MigrateStage::VerifyTarget,
        "done",
        format!("Migration verified live on {target_host}"),
        &on_progress,
    );
    job.status = MigrateJobStatus::Done;
    job.updated_ms = id::now_ms();
    on_progress(job);
}

// ---------------------------------------------------------------------------
// Stage Implementation Details
// ---------------------------------------------------------------------------

async fn resolve_endpoint_home(core: &Core, ep: &HostEndpoint) -> Result<String, String> {
    match ep {
        HostEndpoint::Local => core
            .effective_home_dir()
            .map(|p| normalize_dir_str(&p.to_string_lossy()))
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "local HOME is not set".to_string()),
        HostEndpoint::Ssh { .. } => {
            let bytes = run_ssh_idempotent_bytes(
                ep,
                "printf '%s\\n' \"$HOME\"\n".to_string(),
                SSH_PROBE_TIMEOUT,
            )
            .await?;
            let h = normalize_dir_str(&String::from_utf8_lossy(&bytes));
            if h.is_empty() {
                Err("remote HOME resolved empty".to_string())
            } else {
                Ok(h)
            }
        }
    }
}

async fn sync_code_between_endpoints(
    src_ep: &HostEndpoint,
    src_dir: &str,
    tgt_ep: &HostEndpoint,
    tgt_dir: &str,
    extra_excludes: &[String],
) -> Result<(), String> {
    ensure_endpoint_dir(tgt_ep, tgt_dir).await?;
    match (src_ep, tgt_ep) {
        (HostEndpoint::Ssh { .. }, HostEndpoint::Ssh { .. }) => {
            let stage = TempDirGuard::create("sf-mig-code")?;
            let stage_str = normalize_dir_str(&stage.path().to_string_lossy());
            let pull_argv = build_rsync_argv(
                src_ep,
                src_dir,
                &HostEndpoint::Local,
                &stage_str,
                extra_excludes,
            )?;
            run_rsync_command(pull_argv).await?;
            let push_argv = build_rsync_argv(
                &HostEndpoint::Local,
                &stage_str,
                tgt_ep,
                tgt_dir,
                extra_excludes,
            )?;
            run_rsync_command(push_argv).await
        }
        _ => {
            let argv = build_rsync_argv(src_ep, src_dir, tgt_ep, tgt_dir, extra_excludes)?;
            run_rsync_command(argv).await
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn transfer_claude_state(
    src_ep: &HostEndpoint,
    tgt_ep: &HostEndpoint,
    source_home: &str,
    target_home: &str,
    source_cwd: &str,
    target_dir: &str,
    resume_id: &str,
    known_transcript: Option<&str>,
) -> Result<Option<String>, String> {
    let rid = validate_id_segment(resume_id, "claude resume_id")?;
    let src_rel = claude_project_rel_dir(source_cwd);
    let default_src_jsonl = format!("{source_home}/.claude/projects/{src_rel}/{rid}.jsonl");

    let src_jsonl = if let Some(tp) = known_transcript.map(str::trim).filter(|s| !s.is_empty()) {
        if endpoint_path_exists(src_ep, tp, false).await? {
            tp.to_string()
        } else {
            locate_claude_jsonl(src_ep, source_home, &rid, &default_src_jsonl).await?
        }
    } else {
        locate_claude_jsonl(src_ep, source_home, &rid, &default_src_jsonl).await?
    };

    let raw_bytes = read_endpoint_file(src_ep, &src_jsonl).await?;
    let text = String::from_utf8(raw_bytes)
        .map_err(|e| format!("Claude JSONL {src_jsonl} is not valid UTF-8: {e}"))?;

    let (mut rewritten, hits) = rewrite_claude_jsonl(&text, source_cwd, target_dir);
    // If source JSONL recorded a symlink-resolved cwd differing from `source_cwd`, rewrite that too.
    let mut alt_old_cwd: Option<String> = None;
    if hits == 0 {
        if let Some(detected) = first_claude_jsonl_cwd(&text) {
            if normalize_dir_str(&detected) != normalize_dir_str(source_cwd) {
                let (r2, h2) = rewrite_claude_jsonl(&text, &detected, target_dir);
                if h2 > 0 {
                    rewritten = r2;
                    alt_old_cwd = Some(detected);
                }
            }
        }
    }

    let tgt_rel = claude_project_rel_dir(target_dir);
    let tgt_proj_dir = format!("{target_home}/.claude/projects/{tgt_rel}");
    let tgt_jsonl = format!("{tgt_proj_dir}/{rid}.jsonl");
    write_endpoint_file(tgt_ep, &tgt_jsonl, rewritten.into_bytes()).await?;

    // Optional `<resume_id>/` subagent/tool-result sibling directory.
    let src_parent = Path::new(&src_jsonl)
        .parent()
        .map(|p| normalize_dir_str(&p.to_string_lossy()))
        .unwrap_or_else(|| format!("{source_home}/.claude/projects/{src_rel}"));
    let stage = TempDirGuard::create("sf-mig-claude")?;
    if pull_endpoint_dir(src_ep, &src_parent, &rid, stage.path()).await? {
        let old_sub = alt_old_cwd.as_deref().unwrap_or(source_cwd).to_string();
        let new_sub = target_dir.to_string();
        let staged_sub = stage.path().join(&rid);
        tokio::task::spawn_blocking(move || {
            rewrite_claude_subdir_jsonl(&staged_sub, &old_sub, &new_sub)
        })
        .await
        .map_err(|e| format!("rewrite claude subdir join: {e}"))??;
        push_endpoint_dir(tgt_ep, stage.path(), &rid, &tgt_proj_dir).await?;
    }

    Ok(Some(tgt_jsonl))
}

async fn locate_claude_jsonl(
    ep: &HostEndpoint,
    home: &str,
    rid: &str,
    default_path: &str,
) -> Result<String, String> {
    if endpoint_path_exists(ep, default_path, false).await? {
        return Ok(default_path.to_string());
    }
    match ep {
        HostEndpoint::Local => {
            let root = PathBuf::from(home).join(".claude/projects");
            let target_file = format!("{rid}.jsonl");
            let found = tokio::task::spawn_blocking(move || {
                let rd = fs::read_dir(&root).ok()?;
                for entry in rd.flatten() {
                    let cand = entry.path().join(&target_file);
                    if cand.is_file() {
                        return Some(cand.to_string_lossy().into_owned());
                    }
                }
                None
            })
            .await
            .map_err(|e| format!("locate claude jsonl join: {e}"))?;
            found.ok_or_else(|| {
                format!("Claude transcript {rid}.jsonl not found under {home}/.claude/projects")
            })
        }
        HostEndpoint::Ssh { .. } => {
            let root_q = shell_single_quote(&format!("{home}/.claude/projects"));
            let name_q = shell_single_quote(&format!("{rid}.jsonl"));
            let script = format!(
                "find {root_q} -maxdepth 2 -type f -name {name_q} 2>/dev/null | head -n 1\n"
            );
            let out = run_ssh_idempotent_bytes(ep, script, SSH_PROBE_TIMEOUT).await?;
            let path = String::from_utf8_lossy(&out).trim().to_string();
            if path.is_empty() {
                Err(format!(
                    "Claude transcript {rid}.jsonl not found under {home}/.claude/projects"
                ))
            } else {
                Ok(path)
            }
        }
    }
}

fn first_claude_jsonl_cwd(text: &str) -> Option<String> {
    for line in text.lines().take(32) {
        if !line.contains("\"cwd\"") {
            continue;
        }
        if let Ok(v) = serde_json::from_str::<Value>(line) {
            if let Some(c) = v
                .get("cwd")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
            {
                return Some(c.to_string());
            }
        }
    }
    None
}

fn rewrite_claude_subdir_jsonl(dir: &Path, old_cwd: &str, new_cwd: &str) -> Result<(), String> {
    if !dir.is_dir() {
        return Ok(());
    }
    let rd = fs::read_dir(dir).map_err(|e| format!("read_dir {}: {e}", dir.display()))?;
    for entry in rd {
        let entry = entry.map_err(|e| format!("dir entry {}: {e}", dir.display()))?;
        let p = entry.path();
        if p.is_dir() {
            rewrite_claude_subdir_jsonl(&p, old_cwd, new_cwd)?;
        } else if p.extension().and_then(|e| e.to_str()) == Some("jsonl") {
            if let Ok(raw) = fs::read_to_string(&p) {
                let (rewritten, hits) = rewrite_claude_jsonl(&raw, old_cwd, new_cwd);
                if hits > 0 {
                    atomic_write(&p, rewritten.as_bytes())
                        .map_err(|e| format!("write {}: {e}", p.display()))?;
                }
            }
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn transfer_codex_state(
    src_ep: &HostEndpoint,
    tgt_ep: &HostEndpoint,
    source_home: &str,
    target_home: &str,
    source_cwd: &str,
    target_dir: &str,
    resume_id: &str,
    known_transcript: Option<&str>,
    warnings: &mut Vec<String>,
) -> Result<Option<String>, String> {
    let rid = validate_id_segment(resume_id, "codex resume_id")?;

    let src_rollout = if let Some(tp) = known_transcript.map(str::trim).filter(|s| !s.is_empty()) {
        if endpoint_path_exists(src_ep, tp, false).await? {
            tp.to_string()
        } else {
            locate_codex_rollout(src_ep, source_home, &rid).await?
        }
    } else {
        locate_codex_rollout(src_ep, source_home, &rid).await?
    };

    let raw_bytes = read_endpoint_file(src_ep, &src_rollout).await?;
    let text = String::from_utf8(raw_bytes)
        .map_err(|e| format!("Codex rollout {src_rollout} is not valid UTF-8: {e}"))?;

    let (mut rewritten, hits) = rewrite_codex_rollout_jsonl(&text, source_cwd, target_dir);
    if hits == 0 {
        if let Some(detected) = first_codex_session_meta_cwd(&text) {
            if normalize_dir_str(&detected) != normalize_dir_str(source_cwd) {
                let (r2, h2) = rewrite_codex_rollout_jsonl(&text, &detected, target_dir);
                if h2 > 0 {
                    rewritten = r2;
                }
            }
        }
    }

    let rel_rollout = codex_rollout_rel_path(&src_rollout, source_home, &rid);
    let tgt_rollout = format!("{target_home}/.codex/sessions/{rel_rollout}");
    write_endpoint_file(tgt_ep, &tgt_rollout, rewritten.into_bytes()).await?;

    // Optional `~/.codex/state_5.sqlite` `threads` row upsert.
    if let Err(e) = sync_codex_state_sqlite(
        src_ep,
        tgt_ep,
        source_home,
        target_home,
        target_dir,
        &tgt_rollout,
        &rid,
    )
    .await
    {
        warnings.push(format!("Codex state_5.sqlite sync skipped: {e}"));
    }

    Ok(Some(tgt_rollout))
}

async fn locate_codex_rollout(ep: &HostEndpoint, home: &str, rid: &str) -> Result<String, String> {
    match ep {
        HostEndpoint::Local => {
            let home_pb = PathBuf::from(home);
            let rid_owned = rid.to_string();
            let found = tokio::task::spawn_blocking(move || {
                resolve_codex_transcript_by_id_in(&home_pb, &rid_owned)
                    .map(|p| p.to_string_lossy().into_owned())
            })
            .await
            .map_err(|e| format!("locate codex rollout join: {e}"))?;
            found.ok_or_else(|| {
                format!("Codex rollout file *{rid}.jsonl not found under {home}/.codex/sessions")
            })
        }
        HostEndpoint::Ssh { .. } => {
            let root_q = shell_single_quote(&format!("{home}/.codex/sessions"));
            let pat_q = shell_single_quote(&format!("*{rid}.jsonl"));
            let script = format!("find {root_q} -type f -name {pat_q} 2>/dev/null | head -n 1\n");
            let out = run_ssh_idempotent_bytes(ep, script, SSH_PROBE_TIMEOUT).await?;
            let path = String::from_utf8_lossy(&out).trim().to_string();
            if path.is_empty() {
                Err(format!(
                    "Codex rollout file *{rid}.jsonl not found under {home}/.codex/sessions"
                ))
            } else {
                Ok(path)
            }
        }
    }
}

fn first_codex_session_meta_cwd(text: &str) -> Option<String> {
    for line in text.lines().take(16) {
        if !line.contains("\"session_meta\"") {
            continue;
        }
        if let Ok(v) = serde_json::from_str::<Value>(line) {
            if v.get("type").and_then(Value::as_str) == Some("session_meta") {
                if let Some(c) = v
                    .get("payload")
                    .and_then(|p| p.get("cwd"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                {
                    return Some(c.to_string());
                }
            }
        }
    }
    None
}

fn codex_rollout_rel_path(src_rollout: &str, source_home: &str, rid: &str) -> String {
    let sessions_prefix = format!("{}/.codex/sessions/", normalize_dir_str(source_home));
    if let Some(rel) = src_rollout.strip_prefix(&sessions_prefix) {
        if !rel.trim().is_empty() && !rel.contains("..") {
            return rel.trim_start_matches('/').to_string();
        }
    }
    if let Some((_, tail)) = src_rollout.split_once("/.codex/sessions/") {
        if !tail.trim().is_empty() && !tail.contains("..") {
            return tail.trim_start_matches('/').to_string();
        }
    }
    let fname = Path::new(src_rollout)
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("rollout-{rid}.jsonl"));
    if let Some(date_part) = fname.strip_prefix("rollout-").and_then(|s| s.get(..10)) {
        let parts: Vec<&str> = date_part.split('-').collect();
        if parts.len() == 3 && parts.iter().all(|p| p.bytes().all(|b| b.is_ascii_digit())) {
            return format!("{}/{}/{}/{}", parts[0], parts[1], parts[2], fname);
        }
    }
    format!("migrated/{fname}")
}

async fn query_endpoint_sqlite_json(
    ep: &HostEndpoint,
    db_path: &str,
    sql: &str,
) -> Result<String, String> {
    match ep {
        HostEndpoint::Local => {
            let db = PathBuf::from(db_path);
            let sql_owned = sql.to_string();
            tokio::task::spawn_blocking(move || {
                if !db.is_file() {
                    return Err(format!("SQLite DB not found: {}", db.display()));
                }
                match run_sqlite_local(&db, &["-readonly", "-json"], Some(&sql_owned)) {
                    Ok(s) => Ok(s),
                    Err(_) => {
                        let uri = format!("file:{}?immutable=1", db.display());
                        run_sqlite_local(Path::new(&uri), &["-json"], Some(&sql_owned))
                    }
                }
            })
            .await
            .map_err(|e| format!("sqlite query join: {e}"))?
        }
        HostEndpoint::Ssh { .. } => {
            let db_q = shell_single_quote(db_path);
            let sql_q = shell_single_quote(sql);
            let script = format!(
                "{bootstrap}DB={db_q}\n[ -f \"$DB\" ] || {{ printf 'missing db\\n' >&2; exit 2; }}\ncommand -v sqlite3 >/dev/null 2>&1 || {{ printf 'sqlite3 missing\\n' >&2; exit 3; }}\nSQL={sql_q}\nsqlite3 -readonly -json \"$DB\" \"$SQL\" 2>/dev/null || sqlite3 -json \"file:${{DB}}?immutable=1\" \"$SQL\"\n",
                bootstrap = REMOTE_PATH_WITH_NVM_BOOTSTRAP,
                db_q = db_q,
                sql_q = sql_q,
            );
            let out = run_ssh_idempotent_bytes(ep, script, SSH_PROBE_TIMEOUT).await?;
            Ok(String::from_utf8_lossy(&out).into_owned())
        }
    }
}

async fn exec_endpoint_sqlite_script(
    ep: &HostEndpoint,
    db_path: &str,
    sql_script: &str,
) -> Result<(), String> {
    match ep {
        HostEndpoint::Local => {
            let db = PathBuf::from(db_path);
            let script_owned = sql_script.to_string();
            tokio::task::spawn_blocking(move || {
                if let Some(parent) = db.parent() {
                    fs::create_dir_all(parent)
                        .map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
                }
                let out = Command::new("sqlite3")
                    .arg("-bail")
                    .arg("-batch")
                    .arg(&db)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn()
                    .map_err(|e| format!("spawn sqlite3: {e}"))?;
                let mut child = out;
                if let Some(mut stdin) = child.stdin.take() {
                    stdin
                        .write_all(script_owned.as_bytes())
                        .map_err(|e| format!("write sqlite3 stdin: {e}"))?;
                }
                let res = child
                    .wait_with_output()
                    .map_err(|e| format!("wait sqlite3: {e}"))?;
                if !res.status.success() {
                    return Err(format!(
                        "sqlite3 failed on {}: {}",
                        db.display(),
                        String::from_utf8_lossy(&res.stderr).trim()
                    ));
                }
                Ok::<_, String>(())
            })
            .await
            .map_err(|e| format!("sqlite exec join: {e}"))?
        }
        HostEndpoint::Ssh { .. } => {
            let db_q = shell_single_quote(db_path);
            let script = format!(
                "{bootstrap}DB={db_q}\nmkdir -p \"$(dirname \"$DB\")\" || exit 10\ncommand -v sqlite3 >/dev/null 2>&1 || {{ printf 'sqlite3 missing\\n' >&2; exit 3; }}\nsqlite3 -bail -batch \"$DB\"\n",
                bootstrap = REMOTE_PATH_WITH_NVM_BOOTSTRAP,
                db_q = db_q,
            );
            run_ssh_mutating_bytes(
                ep,
                script,
                Some(sql_script.as_bytes().to_vec()),
                SQLITE_LOCAL_TIMEOUT,
            )
            .await?;
            Ok(())
        }
    }
}

async fn endpoint_sqlite_table_columns(
    ep: &HostEndpoint,
    db_path: &str,
    table: &str,
) -> Result<Vec<String>, String> {
    let ident = valid_sql_ident(table)?;
    let raw =
        query_endpoint_sqlite_json(ep, db_path, &format!("PRAGMA table_info({ident});")).await?;
    if raw.trim().is_empty() {
        return Ok(Vec::new());
    }
    let rows: Vec<Value> =
        serde_json::from_str(&raw).map_err(|e| format!("parse PRAGMA table_info({ident}): {e}"))?;
    Ok(rows
        .into_iter()
        .filter_map(|r| r.get("name").and_then(Value::as_str).map(str::to_string))
        .collect())
}

async fn sync_codex_state_sqlite(
    src_ep: &HostEndpoint,
    tgt_ep: &HostEndpoint,
    source_home: &str,
    target_home: &str,
    target_dir: &str,
    target_rollout_path: &str,
    rid: &str,
) -> Result<(), String> {
    let src_db = format!("{source_home}/.codex/state_5.sqlite");
    if !endpoint_path_exists(src_ep, &src_db, false).await? {
        return Err("source state_5.sqlite not present".to_string());
    }
    let tgt_db = format!("{target_home}/.codex/state_5.sqlite");
    if !endpoint_path_exists(tgt_ep, &tgt_db, false).await? {
        return Err("target state_5.sqlite not initialized yet".to_string());
    }

    let src_cols = endpoint_sqlite_table_columns(src_ep, &src_db, "threads").await?;
    if src_cols.is_empty() {
        return Err("source threads table empty/missing".to_string());
    }
    let select_list = src_cols.join(", ");
    let query = format!(
        "SELECT {select_list} FROM threads WHERE id = {} LIMIT 1;",
        sql_text_hex(rid)
    );
    let json_raw = query_endpoint_sqlite_json(src_ep, &src_db, &query).await?;
    if json_raw.trim().is_empty() {
        return Err("thread row not found in source state_5.sqlite".to_string());
    }
    let mut rows: Vec<serde_json::Map<String, Value>> =
        serde_json::from_str(&json_raw).map_err(|e| format!("parse source threads row: {e}"))?;
    let Some(mut row) = rows.pop() else {
        return Err("thread row not found in source state_5.sqlite".to_string());
    };
    row.insert("cwd".to_string(), Value::String(target_dir.to_string()));
    row.insert(
        "rollout_path".to_string(),
        Value::String(target_rollout_path.to_string()),
    );

    let tgt_cols = endpoint_sqlite_table_columns(tgt_ep, &tgt_db, "threads").await?;
    if tgt_cols.is_empty() {
        return Err("target threads table not initialized".to_string());
    }
    let upsert_sql = build_codex_thread_upsert_sql(&row, Some(&tgt_cols))?;
    exec_endpoint_sqlite_script(tgt_ep, &tgt_db, &upsert_sql).await
}

#[allow(clippy::too_many_arguments)]
async fn transfer_agy_state(
    src_ep: &HostEndpoint,
    tgt_ep: &HostEndpoint,
    source_home: &str,
    target_home: &str,
    source_cwd: &str,
    target_dir: &str,
    cid: &str,
    warnings: &mut Vec<String>,
) -> Result<Option<String>, String> {
    let cid = validate_id_segment(cid, "agy conversation_id")?;
    let src_agy_root = format!("{source_home}/.gemini/antigravity-cli");
    let tgt_agy_root = format!("{target_home}/.gemini/antigravity-cli");
    let src_conv_db = format!("{src_agy_root}/conversations/{cid}.db");
    let tgt_conv_db = format!("{tgt_agy_root}/conversations/{cid}.db");
    let src_brain_dir = format!("{src_agy_root}/brain/{cid}");
    let tgt_brain_dir = format!("{tgt_agy_root}/brain/{cid}");

    if !endpoint_path_exists(src_ep, &src_conv_db, false).await? {
        return Err(format!(
            "source AGY conversation DB not found: {src_conv_db}"
        ));
    }

    let stage = TempDirGuard::create("sf-mig-agy")?;
    let staged_conv_db = stage.path().join("conv.db");

    // 1. Snapshot `conversations/<cid>.db` cleanly via `sqlite3 .backup` (merges any WAL).
    snapshot_agy_conv_db(src_ep, &src_conv_db, &staged_conv_db).await?;

    // 2. Rewrite Protobuf blobs on Hub staging (`trajectory_metadata_blob` & `executor_metadata`).
    let staged_clone = staged_conv_db.clone();
    let old_cwd_s = source_cwd.to_string();
    let new_cwd_s = target_dir.to_string();
    let old_brain_s = src_brain_dir.clone();
    let new_brain_s = tgt_brain_dir.clone();
    tokio::task::spawn_blocking(move || {
        rewrite_agy_sqlite_db(
            &staged_clone,
            &old_cwd_s,
            &new_cwd_s,
            &old_brain_s,
            &new_brain_s,
        )
    })
    .await
    .map_err(|e| format!("rewrite_agy_sqlite_db join: {e}"))??;

    // 3. Upload rewritten `conversations/<cid>.db` cleanly (removing stale WAL/SHM if present).
    let rewritten_bytes = tokio::task::spawn_blocking({
        let p = staged_conv_db.clone();
        move || fs::read(&p).map_err(|e| format!("read staged conv.db: {e}"))
    })
    .await
    .map_err(|e| format!("read staged conv.db join: {e}"))??;
    write_endpoint_file(tgt_ep, &tgt_conv_db, rewritten_bytes).await?;
    remove_stale_wal_shm(tgt_ep, &tgt_conv_db).await;

    // 4. Transfer `brain/<cid>/` directory if present.
    let brain_parent_stage = stage.path().join("brain_stage");
    let _ = fs::create_dir_all(&brain_parent_stage);
    if pull_endpoint_dir(
        src_ep,
        &format!("{src_agy_root}/brain"),
        &cid,
        &brain_parent_stage,
    )
    .await?
    {
        push_endpoint_dir(
            tgt_ep,
            &brain_parent_stage,
            &cid,
            &format!("{tgt_agy_root}/brain"),
        )
        .await?;
    } else {
        warnings.push(format!(
            "AGY brain/{cid} directory not present on source; skipped."
        ));
    }

    // 5. Transfer and rewrite `conversation_summaries.db` row.
    sync_agy_summaries_db(
        src_ep,
        tgt_ep,
        &src_agy_root,
        &tgt_agy_root,
        source_cwd,
        target_dir,
        &src_brain_dir,
        &tgt_brain_dir,
        &cid,
        warnings,
    )
    .await?;

    let tgt_compact = format!("{tgt_brain_dir}/.system_generated/logs/transcript.jsonl");
    if endpoint_path_exists(tgt_ep, &tgt_compact, false)
        .await
        .unwrap_or(false)
    {
        Ok(Some(tgt_compact))
    } else {
        Ok(None)
    }
}

async fn snapshot_agy_conv_db(
    src_ep: &HostEndpoint,
    src_db_path: &str,
    staged_dst: &Path,
) -> Result<(), String> {
    match src_ep {
        HostEndpoint::Local => {
            let src = PathBuf::from(src_db_path);
            let dst = staged_dst.to_path_buf();
            tokio::task::spawn_blocking(move || {
                let dst_parent = dst
                    .parent()
                    .ok_or_else(|| "staged DB missing parent dir".to_string())?;
                let dst_name = dst
                    .file_name()
                    .and_then(|n| n.to_str())
                    .ok_or_else(|| "staged DB missing filename".to_string())?;
                let out = Command::new("sqlite3")
                    .current_dir(dst_parent)
                    .arg(&src)
                    .arg(format!(".backup {dst_name}"))
                    .output()
                    .map_err(|e| format!("failed spawning sqlite3 .backup: {e}"))?;
                if !out.status.success() {
                    return Err(format!(
                        "sqlite3 .backup failed on {}: {}",
                        src.display(),
                        String::from_utf8_lossy(&out.stderr).trim()
                    ));
                }
                Ok::<_, String>(())
            })
            .await
            .map_err(|e| format!("sqlite3 backup join: {e}"))?
        }
        HostEndpoint::Ssh { .. } => {
            let src_q = shell_single_quote(src_db_path);
            let script = format!(
                r#"{bootstrap}
SRC={src_q}
[ -f "$SRC" ] || {{ printf 'missing %s\n' "$SRC" >&2; exit 2; }}
if command -v sqlite3 >/dev/null 2>&1; then
  TMP=$(mktemp "${{TMPDIR:-/tmp}}/sf-agy-bak.XXXXXX") || exit 10
  trap 'rm -f "$TMP"' EXIT INT TERM
  sqlite3 -readonly "$SRC" ".backup $TMP" >/dev/null 2>&1 || sqlite3 "$SRC" ".backup $TMP" >/dev/null || exit 11
  cat "$TMP"
else
  cat "$SRC"
fi
"#,
                bootstrap = REMOTE_PATH_WITH_NVM_BOOTSTRAP,
                src_q = src_q,
            );
            let bytes = run_ssh_idempotent_bytes(src_ep, script, SSH_TRANSFER_TIMEOUT).await?;
            let dst = staged_dst.to_path_buf();
            tokio::task::spawn_blocking(move || fs::write(&dst, &bytes).map_err(|e| e.to_string()))
                .await
                .map_err(|e| format!("write staged conv.db join: {e}"))?
        }
    }
}

async fn remove_stale_wal_shm(ep: &HostEndpoint, db_path: &str) {
    match ep {
        HostEndpoint::Local => {
            let _ = fs::remove_file(format!("{db_path}-wal"));
            let _ = fs::remove_file(format!("{db_path}-shm"));
        }
        HostEndpoint::Ssh { .. } => {
            let wal_q = shell_single_quote(&format!("{db_path}-wal"));
            let shm_q = shell_single_quote(&format!("{db_path}-shm"));
            let script = format!("rm -f {wal_q} {shm_q} 2>/dev/null || true\n");
            let _ = run_ssh_mutating_bytes(ep, script, None, SSH_PROBE_TIMEOUT).await;
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn sync_agy_summaries_db(
    src_ep: &HostEndpoint,
    tgt_ep: &HostEndpoint,
    src_agy_root: &str,
    tgt_agy_root: &str,
    source_cwd: &str,
    target_dir: &str,
    src_brain_dir: &str,
    tgt_brain_dir: &str,
    cid: &str,
    warnings: &mut Vec<String>,
) -> Result<(), String> {
    let src_sum_db = format!("{src_agy_root}/conversation_summaries.db");
    let tgt_sum_db = format!("{tgt_agy_root}/conversation_summaries.db");

    let mut row = if endpoint_path_exists(src_ep, &src_sum_db, false).await? {
        let cols = endpoint_sqlite_table_columns(src_ep, &src_sum_db, "conversation_summaries")
            .await
            .unwrap_or_default();
        let select_cols: Vec<String> = cols
            .iter()
            .filter(|c| c.as_str() != "raw_summary")
            .cloned()
            .collect();
        let select_expr = if select_cols.is_empty() {
            "conversation_id, workspace_uris".to_string()
        } else if cols.iter().any(|c| c == "raw_summary") {
            format!(
                "{}, hex(raw_summary) AS __raw_summary_hex",
                select_cols.join(", ")
            )
        } else {
            select_cols.join(", ")
        };
        let query = format!(
            "SELECT {select_expr} FROM conversation_summaries WHERE conversation_id = {} LIMIT 1;",
            sql_text_hex(cid)
        );
        let raw_json = query_endpoint_sqlite_json(src_ep, &src_sum_db, &query).await?;
        if raw_json.trim().is_empty() {
            None
        } else {
            let mut rows: Vec<serde_json::Map<String, Value>> = serde_json::from_str(&raw_json)
                .map_err(|e| format!("parse conversation_summaries row: {e}"))?;
            rows.pop()
                .map(|m| AgySummaryRow::from_json_map(&m))
                .transpose()?
        }
    } else {
        None
    };

    if row.is_none() {
        warnings.push(format!(
            "conversation_summaries.db row for {cid} missing on source; synthesizing entry for {target_dir}."
        ));
        let now_rfc3339 = format_utc_timestamp_sqlite(id::now_ms());
        row = Some(AgySummaryRow {
            conversation_id: cid.to_string(),
            title: String::new(),
            preview: String::new(),
            step_count: 1,
            last_modified_time: now_rfc3339.clone(),
            workspace_uris: serde_json::to_string(&[format!("file://{source_cwd}")])
                .unwrap_or_else(|_| format!("[\"file://{source_cwd}\"]")),
            status: "CASCADE_RUN_STATUS_IDLE".to_string(),
            source: String::new(),
            project_id: "default-cli-project".to_string(),
            agent_name: String::new(),
            parent_conversation_id: String::new(),
            nesting_depth: 0,
            battle_id: String::new(),
            winning_conversation_id: String::new(),
            not_fully_idle: 0,
            killed: 0,
            last_user_input_time: now_rfc3339,
            last_user_input_step_index: -1,
            app_data_dir: String::new(),
            raw_summary: None,
            group_id: String::new(),
        });
    }

    let mut row = row.expect("synthesized if None");
    let (new_uris, new_raw, _) = rewrite_agy_summary_fields(
        &row.workspace_uris,
        row.raw_summary.as_deref(),
        source_cwd,
        target_dir,
        src_brain_dir,
        tgt_brain_dir,
    )?;
    row.workspace_uris = new_uris;
    row.raw_summary = new_raw;

    let tgt_exists = endpoint_path_exists(tgt_ep, &tgt_sum_db, false).await?;
    let tgt_cols = if tgt_exists {
        let cols =
            endpoint_sqlite_table_columns(tgt_ep, &tgt_sum_db, "conversation_summaries").await?;
        if cols.is_empty() {
            None
        } else {
            Some(cols)
        }
    } else {
        None
    };
    let sql = build_agy_summary_upsert_sql(&row, tgt_cols.as_deref(), !tgt_exists)?;
    exec_endpoint_sqlite_script(tgt_ep, &tgt_sum_db, &sql).await
}

fn format_utc_timestamp_sqlite(ms: u64) -> String {
    // Simple deterministic ISO-like UTC timestamp using days since epoch (no extra crates).
    let secs = ms / 1000;
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let hh = rem / 3600;
    let mm = (rem % 3600) / 60;
    let ss = rem % 60;
    // Civil-from-days algorithm (Howard Hinnant).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02} {hh:02}:{mm:02}:{ss:02}+00:00")
}

// ---------------------------------------------------------------------------
// Handoff Packet Preparation & Target Launchers
// ---------------------------------------------------------------------------

struct PreparedHandoff {
    packet: HandoffPacket,
    prompt_line: String,
}

async fn prepare_handoff_packet(
    core: &Core,
    source: &SessionRecord,
    source_host: &HostId,
    target_dir: &str,
    resume_id: Option<&str>,
) -> PreparedHandoff {
    let resp = core
        .session_transcript(&source.session_id, TranscriptQuery::tail(16))
        .await
        .ok();
    let mut lines = Vec::new();
    let mut last_user = None;
    let mut last_assistant = None;
    if let Some(tr) = &resp {
        for msg in tr.messages.iter().rev().take(10).rev() {
            let role_label = match msg.role {
                TranscriptRole::User => "User",
                TranscriptRole::Assistant => "Assistant",
                TranscriptRole::System => "System",
            };
            let compact = sanitize_line(&msg.text, 280);
            if compact.is_empty() {
                continue;
            }
            if msg.role == TranscriptRole::User {
                last_user = Some(compact.clone());
            } else if msg.role == TranscriptRole::Assistant {
                last_assistant = Some(compact.clone());
            }
            lines.push(format!("- **{role_label}**: {compact}"));
        }
    }
    if lines.is_empty() {
        if let Some(lm) = source
            .last_message
            .as_deref()
            .map(|s| sanitize_line(s, 300))
            .filter(|s| !s.is_empty())
        {
            last_assistant = Some(lm.clone());
            lines.push(format!("- **Last message**: {lm}"));
        }
    }

    let source_cwd = source
        .cwd
        .as_deref()
        .or(source.git_root.as_deref())
        .unwrap_or("(unknown)");
    let rid_text = resume_id.unwrap_or("(none)");
    let hid = HandoffId(id::new_id(id::prefix::HANDOFF));

    let body_md = format!(
        "## Cross-Host Session Handoff\n\
         - **Source Host**: `{source_host}`\n\
         - **Source Session**: `{}` (`{}`)\n\
         - **Source Resume ID**: `{rid_text}`\n\
         - **Source Workspace**: `{source_cwd}`\n\
         - **Target Workspace**: `{target_dir}`\n\n\
         ### Recent Conversation Digest\n{}\n",
        source.session_id,
        source.agent,
        if lines.is_empty() {
            "- (no prior transcript messages captured)".to_string()
        } else {
            lines.join("\n")
        }
    );

    let summary_raw = format!(
        "Migrated {} session from {source_host} ({source_cwd}) to {target_dir} (source resume_id: {rid_text})",
        source.agent
    );
    let summary = sanitize_line(&summary_raw, 480);

    let context_hint = last_user
        .or(last_assistant)
        .unwrap_or_else(|| "Continue the active task in this workspace.".to_string());
    let prompt_line = sanitize_line(
        &format!(
            "[Handoff {hid}] Continuing {} session migrated from {source_host}:{source_cwd} (resume_id={rid_text}) in {target_dir}. Context: {context_hint}",
            source.agent
        ),
        900,
    );

    let repo = if source.is_local_host() && Path::new(source_cwd).is_dir() {
        let dir_pb = PathBuf::from(source_cwd);
        tokio::task::spawn_blocking(move || {
            git_root(&dir_pb).map(|root| RepoState {
                root,
                branch: git_branch(&dir_pb),
                base: None,
                head: git_head(&dir_pb),
                dirty: git_dirty(&dir_pb),
            })
        })
        .await
        .ok()
        .flatten()
    } else {
        None
    };

    let packet = HandoffPacket {
        v: PROTO_VERSION,
        id: hid,
        pipeline_id: source.stage.as_ref().map(|s| s.pipeline_id.clone()),
        from: AuthorRef {
            agent: source.agent,
            session_id: source.session_id.clone(),
            model: source.model.clone(),
        },
        to: HandoffTarget {
            session_id: None,
            pane: None,
            agent: Some(source.agent),
            stage: None,
        },
        intent: HandoffIntent::Continue,
        mode: AccessMode::Write,
        repo,
        summary,
        body_md,
        self_test: None,
        todo: Vec::new(),
        refs: vec![source_cwd.to_string(), target_dir.to_string()],
        diff: None,
        status: HandoffStatus::Pending,
        created_ms: id::now_ms(),
        updated_ms: None,
    };

    PreparedHandoff {
        packet,
        prompt_line,
    }
}

struct LaunchedTarget {
    session_id: SessionId,
    pane_id: PaneId,
    tmux_target: Option<String>,
}

fn parse_effort_token(raw: Option<&str>) -> Option<Effort> {
    match raw?.trim().to_ascii_lowercase().as_str() {
        "low" => Some(Effort::Low),
        "medium" | "med" => Some(Effort::Medium),
        "high" => Some(Effort::High),
        "xhigh" | "extra_high" | "extra-high" => Some(Effort::Xhigh),
        "max" => Some(Effort::Max),
        _ => None,
    }
}

#[allow(clippy::too_many_arguments)]
async fn launch_native_target(
    core: &Core,
    source_session: &SessionRecord,
    target_host: &HostId,
    target_ep: &HostEndpoint,
    target_dir: &str,
    resume_id: &str,
    target_transcript_path: Option<String>,
    req: &MigrateSessionReq,
) -> Result<LaunchedTarget, String> {
    let agent = source_session.agent;
    let model = req
        .model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or(source_session.model.as_deref())
        .map(str::to_string);
    let effort = req
        .effort
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or(source_session.effort.as_deref())
        .map(str::to_string)
        .or_else(|| {
            (agent == AgentKind::Agy)
                .then(|| model.as_deref().and_then(extract_agy_effort_from_model))
                .flatten()
        });
    let bypass_permissions = core.inner.cfg.tmux.backup.restore_bypass_permissions;
    let tmux_session = req
        .tmux_session
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_DETACHED_SESSION)
        .to_string();
    let explicit_win = req
        .window_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    match target_ep {
        HostEndpoint::Local => {
            let home_dir = core.effective_home_dir();
            let bin_cfg = core.inner.cfg.agent_bin(agent);
            let resolved_bin = tokio::task::spawn_blocking({
                let cfg_clone = bin_cfg.clone();
                let h_clone = home_dir.clone();
                move || resolve_local_agent_bin(&cfg_clone, h_clone.as_deref())
            })
            .await
            .map_err(|e| format!("resolve local bin join: {e}"))?
            .ok_or_else(|| format!("agent binary {bin_cfg:?} not found on local host"))?;

            let argv = build_resume_cmd(&ResumeRequest {
                agent,
                bin: Some(resolved_bin),
                resume_id: resume_id.to_string(),
                cwd: Some(target_dir.to_string()),
                model: model.clone(),
                effort: effort.clone(),
                bypass_permissions,
                service_tier: None,
                agy_orchestrator: None,
            })
            .map_err(|e| format!("build_resume_cmd failed: {e}"))?;

            let spawn_ms = id::now_ms();
            let core_spawn = core.clone();
            let sess_clone = tmux_session.clone();
            let dir_clone = target_dir.to_string();
            let win_opt = explicit_win.clone();
            let (pane, tmux_target, tmux_label, git_root_opt) =
                tokio::task::spawn_blocking(move || {
                    fs::create_dir_all(&dir_clone)
                        .map_err(|e| format!("mkdir {dir_clone}: {e}"))?;
                    let win_label = match win_opt {
                        Some(w) => w,
                        None => {
                            let existing: Vec<String> = core_spawn
                                .inner
                                .tmux
                                .list_panes()
                                .unwrap_or_default()
                                .into_iter()
                                .filter(|p| p.session_name == sess_clone)
                                .map(|p| p.window_name)
                                .collect();
                            next_sequential_window_name(&existing, agent)
                        }
                    };
                    let pane = core_spawn
                        .inner
                        .tmux
                        .spawn_window(&SpawnWindow {
                            target_session: Some(sess_clone),
                            create_session: true,
                            window_name: win_label,
                            cwd: PathBuf::from(&dir_clone),
                            env: vec![("STARFANE_SPAWNED_AT_MS".into(), spawn_ms.to_string())],
                            argv,
                        })
                        .map_err(|e| format!("local tmux spawn_window failed: {e}"))?;
                    let (tmux_target, tmux_label) = core_spawn
                        .inner
                        .tmux
                        .list_panes()
                        .ok()
                        .and_then(|panes| {
                            panes.into_iter().find(|p| p.pane_id == pane).map(|p| {
                                (
                                    format!(
                                        "{}:{}.{}",
                                        p.session_name, p.window_index, p.pane_index
                                    ),
                                    Some(p.tmux_label()),
                                )
                            })
                        })
                        .unwrap_or_else(|| (pane.0.clone(), None));
                    let gr = git_root(Path::new(&dir_clone));
                    Ok::<_, String>((pane, tmux_target, tmux_label, gr))
                })
                .await
                .map_err(|e| format!("local spawn join: {e}"))??;

            let sid = legacy_session_id(&pane);
            let now = id::now_ms();
            let rec = SessionRecord {
                session_id: sid.clone(),
                agent,
                custom_agent: None,
                pane: Some(pane.clone()),
                pane_resolution: PaneResolution::Env,
                cwd: Some(target_dir.to_string()),
                git_root: git_root_opt,
                model,
                effort,
                state: SessionState::Starting,
                state_since_ms: now,
                last_event_id: None,
                last_event_ms: now,
                last_message: None,
                last_error: None,
                parent_session_id: None,
                is_subagent: false,
                subagent_count: 0,
                active_subagents: 0,
                stage: None,
                unread_inbox: 0,
                confidence: Confidence::Heuristic,
                tmux_target: Some(tmux_target.clone()),
                tmux_label,
                discovered_only: true,
                transcript_path: target_transcript_path,
                metrics: None,
                host_id: None,
                host_display_name: None,
                mux_kind: Some("tmux".to_string()),
                resume_id: Some(resume_id.to_string()),
                suspended_at_ms: None,
                recovery: None,
                service_tier: None,
                agy_orchestrator: None,
                rollover_from: None,
                rollover_to: None,
            };
            lock(&core.inner.state)
                .sessions
                .insert(sid.clone(), rec.clone());
            core.mark_dirty();
            core.publish_session(rec);
            core.refresh_attention();
            core.flush_snapshot_async().await;

            Ok(LaunchedTarget {
                session_id: sid,
                pane_id: pane,
                tmux_target: Some(tmux_target),
            })
        }
        HostEndpoint::Ssh { .. } => {
            let tmux_cmd = target_ep.tmux_cmd_prefix();
            let bin_cfg = target_ep.agent_bin(&core.inner.cfg, agent);
            let sess_q = shell_single_quote(&tmux_session);
            let cwd_q = shell_single_quote(target_dir);
            let bin_q = shell_single_quote(&bin_cfg);

            // RTT 1: Read-only pre-launch probe for binary resolution, git root, and existing windows.
            let pre_script = format!(
                r#"{bootstrap}
CWD={cwd_q}
mkdir -p "$CWD" || exit 10
CANON=$(cd "$CWD" 2>/dev/null && pwd -P) || CANON="$CWD"
GIT_ROOT=""
_g="$CANON"
while :; do
  if [ -e "$_g/.git" ]; then GIT_ROOT="$_g"; break; fi
  [ "$_g" = "/" ] || [ -z "$_g" ] && break
  _parent=${{_g%/*}}
  [ -z "$_parent" ] && _parent="/"
  [ "$_parent" = "$_g" ] && break
  _g="$_parent"
done
RESOLVED_BIN=$(command -v {bin_q} 2>/dev/null || true)
if [ -z "$RESOLVED_BIN" ]; then
  printf 'ERR:MISSING_BIN:%s\n' {bin_q}
  exit 0
fi
printf 'RESOLVED_BIN=%s\n' "$RESOLVED_BIN"
printf 'GIT_ROOT=%s\n' "$GIT_ROOT"
printf '__SF_WINS__\n'
{tmux} list-windows -t "="{sess_q} -F '#{{window_name}}' 2>/dev/null || true
"#,
                bootstrap = REMOTE_PATH_WITH_NVM_BOOTSTRAP,
                cwd_q = cwd_q,
                bin_q = bin_q,
                tmux = tmux_cmd,
                sess_q = sess_q,
            );
            let pre_bytes =
                run_ssh_idempotent_bytes(target_ep, pre_script, SSH_PROBE_TIMEOUT).await?;
            let pre_text = String::from_utf8_lossy(&pre_bytes);
            let mut resolved_bin = None;
            let mut remote_git_root = None;
            let mut existing_windows = Vec::new();
            let mut in_wins = false;
            for line in pre_text.lines() {
                if let Some(missing) = line.strip_prefix("ERR:MISSING_BIN:") {
                    return Err(format!(
                        "agent binary {missing:?} not found on target host {target_host}"
                    ));
                }
                if line == "__SF_WINS__" {
                    in_wins = true;
                    continue;
                }
                if in_wins {
                    let w = line.trim();
                    if !w.is_empty() {
                        existing_windows.push(w.to_string());
                    }
                } else if let Some(b) = line.strip_prefix("RESOLVED_BIN=") {
                    let t = b.trim();
                    if !t.is_empty() {
                        resolved_bin = Some(t.to_string());
                    }
                } else if let Some(gr) = line.strip_prefix("GIT_ROOT=") {
                    let t = gr.trim();
                    if !t.is_empty() {
                        remote_git_root = Some(t.to_string());
                    }
                }
            }
            let resolved_bin = resolved_bin.ok_or_else(|| {
                format!("agent binary {bin_cfg:?} could not be resolved on {target_host}")
            })?;

            let win_label = explicit_win
                .unwrap_or_else(|| next_sequential_window_name(&existing_windows, agent));
            let argv = build_resume_cmd(&ResumeRequest {
                agent,
                bin: Some(PathBuf::from(resolved_bin)),
                resume_id: resume_id.to_string(),
                cwd: Some(target_dir.to_string()),
                model: model.clone(),
                effort: effort.clone(),
                bypass_permissions,
                service_tier: None,
                agy_orchestrator: None,
            })
            .map_err(|e| format!("build_resume_cmd failed: {e}"))?;

            let win_q = shell_single_quote(&win_label);
            let argv_q = argv
                .iter()
                .map(|a| shell_single_quote(a))
                .collect::<Vec<_>>()
                .join(" ");

            // RTT 2: Atomic remote tmux window spawn.
            let spawn_script = format!(
                r##"{bootstrap}{env_sync}REMOTE_NOW_S=$(date +%s)
REMOTE_SPAWN_MS=$((REMOTE_NOW_S * 1000))
SF_TAB=$(printf '\t')
FMT="#{{pane_id}}${{SF_TAB}}#{{session_name}}:#{{window_index}}.#{{pane_index}}${{SF_TAB}}#{{session_name}}-#{{window_name}}"
SESS={sess_q}
WIN={win_q}
CWD={cwd_q}
sf_sync_tmux_agent_env "$SESS" {tmux}
if {tmux} has-session -t "=$SESS" 2>/dev/null; then
  OUT=$({tmux} new-window -d -P -F "$FMT" -n "$WIN" -c "$CWD" -e "STARFANE_SPAWNED_AT_MS=$REMOTE_SPAWN_MS" -t "=$SESS:" -- {argv_q} 2>&1) || {{ printf '%s\n' "$OUT" >&2; exit 11; }}
else
  OUT=$({tmux} new-session -d -x 140 -y 40 -P -F "$FMT" -s "$SESS" -n "$WIN" -c "$CWD" -e "STARFANE_SPAWNED_AT_MS=$REMOTE_SPAWN_MS" -- {argv_q} 2>&1)
  _rc=$?
  if [ "$_rc" -ne 0 ]; then
    case "$OUT" in
      *"duplicate session"*)
        OUT=$({tmux} new-window -d -P -F "$FMT" -n "$WIN" -c "$CWD" -e "STARFANE_SPAWNED_AT_MS=$REMOTE_SPAWN_MS" -t "=$SESS:" -- {argv_q} 2>&1) || {{ printf '%s\n' "$OUT" >&2; exit 11; }}
        ;;
      *)
        printf '%s\n' "$OUT" >&2
        exit 12
        ;;
    esac
  fi
fi
PANE_ID=$(printf '%s' "$OUT" | cut -d "$SF_TAB" -f 1)
if _rmeta=$({tmux} display-message -p -t "$PANE_ID" "#{{session_attached}}:#{{window_panes}}:#{{pane_width}}" 2>/dev/null); then
  case "$_rmeta" in
    0:1:*)
      _pw="${{_rmeta##*:}}"
      [ "${{_pw:-0}}" -gt 0 ] && [ "$_pw" -le 80 ] && {tmux} resize-window -t "$PANE_ID" -x 140 -y 40 2>/dev/null || true
      ;;
  esac
fi
if ! _roe=$({tmux} set-option -p -t "$PANE_ID" remain-on-exit failed 2>&1); then
  case "$_roe" in
    *"no such pane"*|*"can't find pane"*)
      printf 'command exited immediately; pane %s is gone\n' "$PANE_ID" >&2
      exit 13
      ;;
  esac
fi
printf 'SPAWN_OUT=%s\n' "$OUT"
"##,
                bootstrap = REMOTE_PATH_WITH_NVM_BOOTSTRAP,
                env_sync = crate::nodes::REMOTE_TMUX_AGENT_ENV_SYNC_FN,
                sess_q = sess_q,
                win_q = win_q,
                cwd_q = cwd_q,
                tmux = tmux_cmd,
                argv_q = argv_q,
            );

            let sp_bytes =
                run_ssh_mutating_bytes(target_ep, spawn_script, None, SSH_PROBE_TIMEOUT).await?;
            let sp_text = String::from_utf8_lossy(&sp_bytes);
            let raw_out = sp_text
                .lines()
                .find_map(|l| l.strip_prefix("SPAWN_OUT="))
                .map(|s| s.trim_end_matches(['\r', '\n']).to_string())
                .ok_or_else(|| "remote tmux spawn missing SPAWN_OUT line".to_string())?;
            let cols = split_tmux_fields(&raw_out);
            if cols.len() < 3 {
                return Err(format!("unexpected remote spawn output: {raw_out:?}"));
            }
            let local_pane = PaneId::new(cols[0].trim());
            let tmux_target = cols[1].trim().to_string();
            let tmux_label = cols[2].trim().to_string();

            let qualified_pane = qualify_host_pane(target_host, &local_pane);
            let qualified_sid = qualify_host_session(target_host, &legacy_session_id(&local_pane));

            let host_display_name = {
                let st = lock(&core.inner.state);
                st.host_display_names.get(target_host).cloned().or_else(|| {
                    core.remote_node(target_host)
                        .map(|p| p.default_display_name().to_string())
                })
            };

            let now_hub = id::now_ms();
            let rec = SessionRecord {
                session_id: qualified_sid.clone(),
                agent,
                custom_agent: None,
                pane: Some(qualified_pane.clone()),
                pane_resolution: PaneResolution::Env,
                cwd: Some(target_dir.to_string()),
                git_root: remote_git_root,
                model,
                effort,
                state: SessionState::Starting,
                state_since_ms: now_hub,
                last_event_id: None,
                last_event_ms: now_hub,
                last_message: None,
                last_error: None,
                parent_session_id: None,
                is_subagent: false,
                subagent_count: 0,
                active_subagents: 0,
                stage: None,
                unread_inbox: 0,
                confidence: Confidence::Heuristic,
                tmux_target: Some(tmux_target.clone()),
                tmux_label: Some(tmux_label),
                discovered_only: true,
                transcript_path: target_transcript_path,
                metrics: None,
                host_id: Some(target_host.clone()),
                host_display_name,
                mux_kind: Some("tmux".to_string()),
                resume_id: Some(resume_id.to_string()),
                suspended_at_ms: None,
                recovery: None,
                service_tier: None,
                agy_orchestrator: None,
                rollover_from: None,
                rollover_to: None,
            };

            lock(&core.inner.state)
                .sessions
                .insert(qualified_sid.clone(), rec.clone());
            core.mark_dirty();
            core.publish_session(rec);
            core.refresh_attention();
            core.flush_snapshot_async().await;

            Ok(LaunchedTarget {
                session_id: qualified_sid,
                pane_id: qualified_pane,
                tmux_target: Some(tmux_target),
            })
        }
    }
}

async fn launch_handoff_target(
    core: &Core,
    source_session: &SessionRecord,
    target_host: &HostId,
    target_ep: Option<&HostEndpoint>,
    target_dir: &str,
    prepared: PreparedHandoff,
    req: &MigrateSessionReq,
) -> Result<LaunchedTarget, String> {
    let agent = source_session.agent;
    let host_opt = Some(target_host.clone());
    let model = req
        .model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or(source_session.model.as_deref())
        .map(str::to_string);
    let effort_str = req
        .effort
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or(source_session.effort.as_deref());
    let effort = parse_effort_token(effort_str);

    let spawn_val = core
        .spawn_direct_session_with_create_dir(
            agent,
            host_opt,
            Some(target_dir.to_string()),
            req.tmux_session.clone(),
            model,
            effort,
            Some(prepared.prompt_line),
            req.window_name.clone(),
            true,
        )
        .await
        .map_err(|e| format!("spawn handoff session failed: {}", e.message))?;

    let target_sid = spawn_val
        .get("session_id")
        .and_then(Value::as_str)
        .map(SessionId::new)
        .ok_or_else(|| "spawn_direct_session response missing session_id".to_string())?;
    let target_pane = spawn_val
        .get("pane_id")
        .and_then(Value::as_str)
        .map(PaneId::new)
        .ok_or_else(|| "spawn_direct_session response missing pane_id".to_string())?;
    let target_tmux_target = spawn_val
        .get("tmux_target")
        .and_then(Value::as_str)
        .map(str::to_string);

    let mut packet = prepared.packet;
    packet.to.session_id = Some(target_sid.clone());
    packet.to.pane = Some(target_pane.clone());
    packet.status = HandoffStatus::Delivered;

    let inbox_item = InboxItem {
        id: packet.id.0.clone(),
        kind: InboxKind::Handoff,
        from: Some(packet.from.clone()),
        created_ms: packet.created_ms,
        title: sanitize_line(&packet.summary, 80),
        body_md: packet.body_md.clone(),
        stage: None,
        artifact: None,
        handoff_id: Some(packet.id.clone()),
        review_id: None,
    };

    {
        let mut st = lock(&core.inner.state);
        st.handoffs.insert(packet.id.clone(), packet.clone());
    }
    core.push_session_inbox(&target_sid, inbox_item);
    if matches!(target_ep, Some(HostEndpoint::Local)) {
        if let Some(root) = packet
            .repo
            .as_ref()
            .map(|r| r.root.as_str())
            .or(Some(target_dir))
        {
            let path = starfane_proto::paths::project_dir(Path::new(root))
                .join("handoffs")
                .join(format!("{}.json", packet.id));
            if let Ok(bytes) = serde_json::to_vec_pretty(&packet) {
                let _ = atomic_write(&path, &bytes);
            }
        }
    }
    core.mark_dirty();
    core.flush_snapshot_async().await;

    Ok(LaunchedTarget {
        session_id: target_sid,
        pane_id: target_pane,
        tmux_target: target_tmux_target,
    })
}

async fn verify_target_pane_alive(
    core: &Core,
    target_host: &HostId,
    target_ep: Option<&HostEndpoint>,
    qualified_pane: &PaneId,
) -> Result<(), String> {
    let (_, local_pane_str) = split_host_prefix(qualified_pane.as_str());
    match target_ep {
        Some(HostEndpoint::Local) => {
            let core_c = core.clone();
            let pane_c = qualified_pane.clone();
            tokio::task::spawn_blocking(move || {
                let panes = core_c
                    .inner
                    .tmux
                    .list_panes()
                    .map_err(|e| format!("verify local tmux list_panes: {e}"))?;
                let Some(p) = panes.into_iter().find(|p| p.pane_id == pane_c) else {
                    return Err(format!("target pane {pane_c} exited immediately"));
                };
                if p.dead {
                    let tail = core_c
                        .inner
                        .tmux
                        .capture_pane(&pane_c, &CaptureRequest::tail(25))
                        .map(|cap| sanitize_line(&cap.text, 300))
                        .unwrap_or_default();
                    return Err(format!("target pane {pane_c} died immediately: {tail}"));
                }
                Ok::<_, String>(())
            })
            .await
            .map_err(|e| format!("verify local join: {e}"))?
        }
        Some(HostEndpoint::Ssh { .. }) => {
            let tmux_cmd = target_ep.expect("checked Some(Ssh)").tmux_cmd_prefix();
            let pane_q = shell_single_quote(local_pane_str);
            let script = format!(
                "{bootstrap}\nSF_TAB=$(printf '\\t')\nOUT=$({tmux} display-message -p -t {pane_q} \"#{{pane_dead}}${{SF_TAB}}#{{pane_current_command}}\" 2>&1) || {{ printf 'MISSING:%s\\n' \"$OUT\"; exit 0; }}\nprintf 'ALIVE:%s\\n' \"$OUT\"\n",
                bootstrap = REMOTE_PATH_WITH_NVM_BOOTSTRAP,
                tmux = tmux_cmd,
                pane_q = pane_q,
            );
            let bytes = run_ssh_idempotent_bytes(
                target_ep.expect("checked Some(Ssh)"),
                script,
                SSH_PROBE_TIMEOUT,
            )
            .await?;
            let text = String::from_utf8_lossy(&bytes);
            let first = text.lines().next().unwrap_or("").trim();
            if let Some(rest) = first.strip_prefix("MISSING:") {
                return Err(format!(
                    "target pane {qualified_pane} on {target_host} disappeared: {rest}"
                ));
            }
            if let Some(rest) = first.strip_prefix("ALIVE:") {
                let cols = split_tmux_fields(rest);
                if cols.first().map(|s| s.trim()) == Some("1") {
                    let tail = core
                        .capture_pane(qualified_pane, CaptureRequest::tail(25))
                        .await
                        .map(|p| sanitize_line(&p.text, 300))
                        .unwrap_or_default();
                    return Err(format!(
                        "target pane {qualified_pane} on {target_host} died immediately: {tail}"
                    ));
                }
                return Ok(());
            }
            Err(format!(
                "unexpected pane verification output on {target_host}: {first:?}"
            ))
        }
        None => {
            // HTTP-only peer without ssh_target (Handoff mode): verify via provider capture_pane.
            core.capture_pane(qualified_pane, CaptureRequest::tail(10))
                .await
                .map(|_| ())
                .map_err(|e| format!("verify peer pane {qualified_pane} failed: {}", e.message))
        }
    }
}

// ---------------------------------------------------------------------------
// Unit Tests (`migrate::tests`)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn has_sqlite3_cli() -> bool {
        Command::new("sqlite3")
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success())
    }

    #[test]
    fn pb_rewrite_varint_boundary_127_to_128_and_printable_ascii_wrapper() {
        let old_path = "/Users/wujie/Work/nikon-apk";
        let new_path = "/Users/xiling/Work/nikon-apk";
        let replacements = vec![
            (
                format!("file://{old_path}").into_bytes(),
                format!("file://{new_path}").into_bytes(),
            ),
            (old_path.as_bytes().to_vec(), new_path.as_bytes().to_vec()),
        ];

        // Field 10 wire_type 2 (`0x52`) + len 34 (`0x22`) -> printable ASCII `"R\""`!
        let leaf_old = b"file:///Users/wujie/Work/nikon-apk";
        assert_eq!(leaf_old.len(), 34);
        let mut inner = Vec::new();
        inner.extend_from_slice(&pb_rewrite::encode_varint((10 << 3) | 2));
        inner.extend_from_slice(&pb_rewrite::encode_varint(leaf_old.len() as u64));
        inner.extend_from_slice(leaf_old);
        assert!(pb_rewrite::is_plausible_utf8_text(&inner));

        // Pad outer payload to exactly 127 bytes (1-byte varint 0x7f).
        let mut pad_hdr = vec![0x08, 0x01];
        pad_hdr.extend_from_slice(&pb_rewrite::encode_varint((99 << 3) | 2));
        let pad_str_len = 127 - inner.len() - pad_hdr.len() - 1;
        let mut outer_payload = inner;
        outer_payload.extend_from_slice(&pad_hdr);
        outer_payload.extend_from_slice(&pb_rewrite::encode_varint(pad_str_len as u64));
        outer_payload.extend(std::iter::repeat_n(b'x', pad_str_len));
        assert_eq!(outer_payload.len(), 127);

        let mut outer = Vec::new();
        outer.extend_from_slice(&pb_rewrite::encode_varint((1 << 3) | 2));
        outer.extend_from_slice(&pb_rewrite::encode_varint(outer_payload.len() as u64));
        outer.extend_from_slice(&outer_payload);

        let (rewritten, hits) = pb_rewrite::rewrite_pb_message(&outer, &replacements).unwrap();
        assert_eq!(hits, 1);
        pb_rewrite::verify_pb_message(&rewritten).unwrap();

        // Outer length expanded from 127 (0x7f) -> 128 (0x80 0x01).
        let (tag, pos) = pb_rewrite::decode_varint(&rewritten, 0).unwrap();
        assert_eq!(tag, (1 << 3) | 2);
        let (outer_ln, pos) = pb_rewrite::decode_varint(&rewritten, pos).unwrap();
        assert_eq!(outer_ln, 128);

        // Inner nested field 10 expanded from 34 -> 35.
        let (itag, pos) = pb_rewrite::decode_varint(&rewritten, pos).unwrap();
        assert_eq!(itag, (10 << 3) | 2);
        let (iln, pos) = pb_rewrite::decode_varint(&rewritten, pos).unwrap();
        assert_eq!(iln, 35);
        assert_eq!(
            &rewritten[pos..pos + iln as usize],
            b"file:///Users/xiling/Work/nikon-apk"
        );
    }

    #[test]
    fn pb_rewrite_rejects_corrupt_wire_and_non_utf8_matching_chunk() {
        let replacements = vec![(b"/old/path".to_vec(), b"/new/path".to_vec())];

        // 1. Truncated varint / truncated length-delimited field.
        assert!(pb_rewrite::verify_pb_message(&[0x80]).is_err());
        assert!(pb_rewrite::verify_pb_message(&[0x0A, 0x05, b'a', b'b']).is_err());
        assert!(pb_rewrite::verify_pb_message(&[0x00]).is_err()); // field 0 invalid
        assert!(pb_rewrite::verify_pb_message(&[0x0B]).is_err()); // wire_type 3 unsupported

        // 2. Non-matching binary chunk (invalid UTF-8 + NUL) passes through intact.
        let mut msg_ok = Vec::new();
        msg_ok.extend_from_slice(&pb_rewrite::encode_varint((2 << 3) | 2));
        msg_ok.extend_from_slice(&pb_rewrite::encode_varint(4));
        msg_ok.extend_from_slice(&[0xFF, 0x00, 0xFE, 0x01]);
        msg_ok.extend_from_slice(&pb_rewrite::encode_varint((3 << 3) | 2));
        msg_ok.extend_from_slice(&pb_rewrite::encode_varint(9));
        msg_ok.extend_from_slice(b"/old/path");
        let (rewritten, hits) = pb_rewrite::rewrite_pb_message(&msg_ok, &replacements).unwrap();
        assert_eq!(hits, 1);
        pb_rewrite::verify_pb_message(&rewritten).unwrap();
        assert_eq!(&rewritten[2..6], &[0xFF, 0x00, 0xFE, 0x01]);

        // 3. Matching needle inside non-UTF-8, non-Protobuf payload MUST fail closed.
        let mut bad_payload = vec![0xFF, 0x00];
        bad_payload.extend_from_slice(b"/old/path");
        let mut msg_bad = Vec::new();
        msg_bad.extend_from_slice(&pb_rewrite::encode_varint((4 << 3) | 2));
        msg_bad.extend_from_slice(&pb_rewrite::encode_varint(bad_payload.len() as u64));
        msg_bad.extend_from_slice(&bad_payload);
        assert!(pb_rewrite::rewrite_pb_message(&msg_bad, &replacements).is_err());
    }

    #[test]
    fn pb_rewrite_handles_overlapping_new_path_without_double_rewrite() {
        let old = "/work/app";
        let new = "/mnt/work/app";
        let replacements = build_agy_replacements(old, new, "", "");
        let leaf = b"file:///work/app/src/main.rs";
        let mut msg = Vec::new();
        msg.extend_from_slice(&pb_rewrite::encode_varint((1 << 3) | 2));
        msg.extend_from_slice(&pb_rewrite::encode_varint(leaf.len() as u64));
        msg.extend_from_slice(leaf);

        let (rewritten, hits) = pb_rewrite::rewrite_pb_message(&msg, &replacements).unwrap();
        assert_eq!(hits, 1);
        let (_, pos) = pb_rewrite::decode_varint(&rewritten, 0).unwrap();
        let (ln, pos) = pb_rewrite::decode_varint(&rewritten, pos).unwrap();
        assert_eq!(
            &rewritten[pos..pos + ln as usize],
            b"file:///mnt/work/app/src/main.rs"
        );
    }

    #[test]
    fn rewrite_claude_jsonl_updates_cwd_and_project_path_without_touching_prose() {
        let input = concat!(
            r#"{"type":"user","cwd":"/Users/wujie/Work/app","projectPath":"/Users/wujie/Work/app","message":{"role":"user","content":"Fix /Users/wujie/Work/app/main.rs"}}"#,
            "\n",
            r#"{"type":"assistant","cwd":"/Users/wujie/Work/app/sub","message":{"role":"assistant","content":[{"type":"text","text":"Edited /Users/wujie/Work/app/sub/lib.rs and \"cwd\":\"/Users/wujie/Work/app\""}]}}"#,
            "\n",
            r#"{"type":"system","cwd":"/Users/wujie/Work/app-other"}"#,
            "\n"
        );
        let (out, hits) = rewrite_claude_jsonl(input, "/Users/wujie/Work/app", "/home/ubuntu/app");
        assert_eq!(hits, 3);
        let lines: Vec<Value> = out
            .lines()
            .map(|l| serde_json::from_str::<Value>(l).unwrap())
            .collect();
        assert_eq!(lines[0]["cwd"], "/home/ubuntu/app");
        assert_eq!(lines[0]["projectPath"], "/home/ubuntu/app");
        // User & assistant prose untouched.
        assert_eq!(
            lines[0]["message"]["content"],
            "Fix /Users/wujie/Work/app/main.rs"
        );
        assert_eq!(lines[1]["cwd"], "/home/ubuntu/app/sub");
        assert!(lines[1]["message"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("/Users/wujie/Work/app/sub/lib.rs"));
        // Non-segment sibling path untouched.
        assert_eq!(lines[2]["cwd"], "/Users/wujie/Work/app-other");
        assert_eq!(
            claude_project_rel_dir("/home/ubuntu/app"),
            "-home-ubuntu-app"
        );
    }

    #[test]
    fn rewrite_codex_rollout_jsonl_updates_session_meta_only() {
        let input = concat!(
            r#"{"timestamp":"2026-11-02T02:21:16.035Z","type":"session_meta","payload":{"id":"01a1-uuid","cwd":"/Users/wujie/Work/app","runtime_workspace_roots":["/Users/wujie/Work/app","/Users/wujie/Work/app/crates","/other/dir"]}}"#,
            "\n",
            r#"{"timestamp":"2026-11-02T02:21:17.000Z","type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"In /Users/wujie/Work/app/src"}]}}"#,
            "\n"
        );
        let (out, hits) =
            rewrite_codex_rollout_jsonl(input, "/Users/wujie/Work/app", "/home/ubuntu/app");
        assert_eq!(hits, 3);
        let lines: Vec<Value> = out
            .lines()
            .map(|l| serde_json::from_str::<Value>(l).unwrap())
            .collect();
        assert_eq!(lines[0]["payload"]["cwd"], "/home/ubuntu/app");
        assert_eq!(
            lines[0]["payload"]["runtime_workspace_roots"],
            serde_json::json!(["/home/ubuntu/app", "/home/ubuntu/app/crates", "/other/dir"])
        );
        assert_eq!(
            lines[1]["payload"]["content"][0]["text"],
            "In /Users/wujie/Work/app/src"
        );
    }

    #[test]
    fn rewrite_agy_sqlite_db_and_summary_helpers_work_end_to_end() {
        if !has_sqlite3_cli() {
            eprintln!("skipping rewrite_agy_sqlite_db test: sqlite3 CLI not found");
            return;
        }
        let tmp = TempDirGuard::create("sf-agy-test").unwrap();
        let db_path = tmp.path().join("conv.db");
        let old_cwd = "/Users/wujie/Work/app";
        let new_cwd = "/home/ubuntu/Work/app";
        let old_brain = "/Users/wujie/.gemini/antigravity-cli/brain/cid-1";
        let new_brain = "/home/ubuntu/.gemini/antigravity-cli/brain/cid-1";

        let encode_str_field = |fnum: u64, text: &[u8]| -> Vec<u8> {
            let mut v = pb_rewrite::encode_varint((fnum << 3) | 2);
            v.extend_from_slice(&pb_rewrite::encode_varint(text.len() as u64));
            v.extend_from_slice(text);
            v
        };

        let inner_uri = encode_str_field(1, format!("file://{old_cwd}").as_bytes());
        let mut tmb_blob = encode_str_field(2, &inner_uri);
        tmb_blob.extend_from_slice(&encode_str_field(
            3,
            format!("{old_brain}/task.md").as_bytes(),
        ));

        let exec_blob_0 = encode_str_field(1, format!("{old_cwd}/src/main.rs").as_bytes());
        // Non-matching binary blob in executor_metadata idx=1 must remain untouched.
        let exec_blob_1 = {
            let mut v = pb_rewrite::encode_varint((5 << 3) | 2);
            v.extend_from_slice(&pb_rewrite::encode_varint(4));
            v.extend_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]);
            v
        };

        let init_sql = format!(
            "CREATE TABLE trajectory_metadata_blob (id TEXT PRIMARY KEY, data BLOB);\n\
             CREATE TABLE executor_metadata (idx INTEGER PRIMARY KEY, data BLOB);\n\
             INSERT INTO trajectory_metadata_blob VALUES ('main', {});\n\
             INSERT INTO executor_metadata VALUES (0, {});\n\
             INSERT INTO executor_metadata VALUES (1, {});\n",
            sql_blob_hex(&tmb_blob),
            sql_blob_hex(&exec_blob_0),
            sql_blob_hex(&exec_blob_1),
        );
        run_sqlite_local(&db_path, &["-bail", "-batch"], Some(&init_sql)).unwrap();

        let stats =
            rewrite_agy_sqlite_db(&db_path, old_cwd, new_cwd, old_brain, new_brain).unwrap();
        assert_eq!(stats.trajectory_rows_updated, 1);
        assert_eq!(stats.trajectory_hits, 2);
        assert_eq!(stats.executor_rows_updated, 1);
        assert_eq!(stats.executor_hits, 1);

        let tmb_hex = run_sqlite_local(
            &db_path,
            &["-batch", "-noheader"],
            Some("SELECT hex(data) FROM trajectory_metadata_blob WHERE id='main';\n"),
        )
        .unwrap();
        let tmb_after = decode_hex(tmb_hex.trim()).unwrap();
        pb_rewrite::verify_pb_message(&tmb_after).unwrap();
        assert!(pb_rewrite::contains_bytes(
            &tmb_after,
            format!("file://{new_cwd}").as_bytes()
        ));
        assert!(pb_rewrite::contains_bytes(
            &tmb_after,
            format!("{new_brain}/task.md").as_bytes()
        ));
        assert!(!pb_rewrite::contains_bytes(&tmb_after, old_cwd.as_bytes()));
        assert!(!pb_rewrite::contains_bytes(
            &tmb_after,
            old_brain.as_bytes()
        ));

        let exec1_hex = run_sqlite_local(
            &db_path,
            &["-batch", "-noheader"],
            Some("SELECT hex(data) FROM executor_metadata WHERE idx=1;\n"),
        )
        .unwrap();
        assert_eq!(decode_hex(exec1_hex.trim()).unwrap(), exec_blob_1);

        // Verify summary fields + SQL upsert builder with injection-like characters.
        let raw_sum = encode_str_field(1, format!("file://{old_cwd}").as_bytes());
        let (new_uris, new_sum, sum_hits) = rewrite_agy_summary_fields(
            &format!("[\"file://{old_cwd}\"]"),
            Some(&raw_sum),
            old_cwd,
            new_cwd,
            old_brain,
            new_brain,
        )
        .unwrap();
        assert_eq!(new_uris, format!("[\"file://{new_cwd}\"]"));
        assert_eq!(sum_hits, 2);
        pb_rewrite::verify_pb_message(new_sum.as_deref().unwrap()).unwrap();

        let sum_db = tmp.path().join("conversation_summaries.db");
        let row = AgySummaryRow {
            conversation_id: "cid-1".to_string(),
            title: "O'Reilly'; DROP TABLE conversation_summaries; --\nline2".to_string(),
            preview: "Preview".to_string(),
            step_count: 10,
            last_modified_time: "2026-12-01 00:00:00+00:00".to_string(),
            workspace_uris: new_uris,
            status: "CASCADE_RUN_STATUS_IDLE".to_string(),
            source: String::new(),
            project_id: "default".to_string(),
            agent_name: String::new(),
            parent_conversation_id: String::new(),
            nesting_depth: 0,
            battle_id: String::new(),
            winning_conversation_id: String::new(),
            not_fully_idle: 0,
            killed: 0,
            last_user_input_time: "2026-12-01 00:00:00+00:00".to_string(),
            last_user_input_step_index: 0,
            app_data_dir: String::new(),
            raw_summary: new_sum,
            group_id: String::new(),
        };
        let upsert = build_agy_summary_upsert_sql(&row, None, true).unwrap();
        run_sqlite_local(&sum_db, &["-bail", "-batch"], Some(&upsert)).unwrap();
        let readback = run_sqlite_local(
            &sum_db,
            &["-batch", "-json"],
            Some("SELECT title, workspace_uris FROM conversation_summaries WHERE conversation_id='cid-1';\n"),
        )
        .unwrap();
        let parsed: Vec<Value> = serde_json::from_str(&readback).unwrap();
        assert_eq!(parsed[0]["title"], row.title);
        assert_eq!(parsed[0]["workspace_uris"], row.workspace_uris);
    }

    #[test]
    fn codex_thread_upsert_sql_prevents_sql_injection() {
        let mut row = serde_json::Map::new();
        row.insert("id".into(), Value::String("01a1-uuid".into()));
        row.insert(
            "cwd".into(),
            Value::String("/home/ubuntu/O'Reilly; DROP TABLE threads;--".into()),
        );
        row.insert(
            "rollout_path".into(),
            Value::String("/home/ubuntu/.codex/sessions/2026/12/01/r.jsonl".into()),
        );
        row.insert(
            "title".into(),
            Value::String("'; DELETE FROM threads; --\nmulti".into()),
        );
        row.insert("created_at".into(), Value::from(100));
        row.insert("updated_at".into(), Value::from(200));

        let sql = build_codex_thread_upsert_sql(&row, None).unwrap();
        assert!(sql.contains("CAST(X'"));
        assert!(!sql.contains("DROP TABLE"));

        if has_sqlite3_cli() {
            let tmp = TempDirGuard::create("sf-cx-sql").unwrap();
            let db = tmp.path().join("state_5.sqlite");
            run_sqlite_local(
                &db,
                &["-bail", "-batch"],
                Some("CREATE TABLE threads (id TEXT PRIMARY KEY, cwd TEXT NOT NULL, rollout_path TEXT NOT NULL, title TEXT NOT NULL, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL);\n"),
            )
            .unwrap();
            run_sqlite_local(&db, &["-bail", "-batch"], Some(&sql)).unwrap();
            let out = run_sqlite_local(
                &db,
                &["-batch", "-json"],
                Some("SELECT title, cwd FROM threads WHERE id='01a1-uuid';\n"),
            )
            .unwrap();
            let rows: Vec<Value> = serde_json::from_str(&out).unwrap();
            assert_eq!(rows[0]["title"], row["title"]);
            assert_eq!(rows[0]["cwd"], row["cwd"]);
        }
    }

    #[test]
    fn suggest_target_dir_and_validate_migration_path() {
        assert_eq!(
            suggest_target_dir(
                "/Users/wujie/Work/workflow",
                Some("/Users/wujie"),
                Some("/home/ubuntu")
            ),
            "/home/ubuntu/Work/workflow"
        );
        assert_eq!(
            suggest_target_dir("/Users/wujie", Some("/Users/wujie"), Some("/home/ubuntu")),
            "/home/ubuntu"
        );
        // Must NOT match partial home prefix `/Users/wujie2`.
        assert_eq!(
            suggest_target_dir(
                "/Users/wujie2/proj",
                Some("/Users/wujie"),
                Some("/home/ubuntu")
            ),
            "/home/ubuntu/proj"
        );
        assert_eq!(
            suggest_target_dir("/opt/repos/proj", Some("/Users/wujie"), None),
            "/opt/repos/proj"
        );

        assert!(validate_migration_path("/home/ubuntu/Work/workflow").is_ok());
        assert!(validate_migration_path("~/Work/workflow").is_ok());
        assert!(validate_migration_path("").is_err());
        assert!(validate_migration_path("   ").is_err());
        assert!(validate_migration_path("-rf").is_err());
        assert!(validate_migration_path("/tmp/a\0b").is_err());
        assert!(validate_migration_path("/tmp/a\nb").is_err());
        assert!(validate_migration_path("/tmp/../etc/passwd").is_err());
        assert!(validate_migration_path("../rel").is_err());
    }

    #[test]
    fn build_rsync_argv_uses_control_master_and_never_delete() {
        let tmp = TempDirGuard::create("sf-rsync-argv").unwrap();
        let target_ep = HostEndpoint::Ssh {
            host_id: HostId::new("gpu"),
            ssh_target: "ubuntu@10.0.0.2".to_string(),
            ssh_args: vec!["-p".into(), "2222".into()],
            ssh_bin: None,
            connect_timeout_secs: 5,
            compression: true,
            control_path: tmp.path().join("cm-gpu.sock"),
            tmux_bin: "tmux".to_string(),
            tmux_socket: None,
            agent_bins: ["claude".into(), "codex".into(), "agy".into(), "dsh".into()],
        };

        let argv = build_rsync_argv(
            &HostEndpoint::Local,
            "/Users/wujie/Work/app",
            &target_ep,
            "/home/ubuntu/Work/app",
            &["*.pt".to_string()],
        )
        .unwrap();

        assert_eq!(argv[0], "rsync");
        assert!(argv.contains(&"-az".to_string()));
        assert!(!argv
            .iter()
            .any(|a| a == "--delete" || a.starts_with("--delete-")));
        // .git must be preserved (NOT excluded by default).
        assert!(!argv.iter().any(|a| a == ".git" || a == ".git/"));
        for ex in DEFAULT_RSYNC_EXCLUDES {
            assert!(argv.contains(&(*ex).to_string()), "missing exclude {ex}");
        }
        assert!(argv.contains(&"*.pt".to_string()));

        let e_pos = argv.iter().position(|a| a == "-e").unwrap();
        let rsh = &argv[e_pos + 1];
        assert!(rsh.contains("ControlMaster=auto"));
        assert!(rsh.contains("ControlPath="));
        assert!(rsh.contains("-p 2222"));

        assert_eq!(argv[argv.len() - 2], "/Users/wujie/Work/app/");
        assert_eq!(
            argv[argv.len() - 1],
            "ubuntu@10.0.0.2:/home/ubuntu/Work/app/"
        );

        // Direct SSH -> SSH must be rejected in favor of Hub staging.
        assert!(build_rsync_argv(&target_ep, "/a", &target_ep, "/b", &[]).is_err());
        // Flag-injected extra exclude must be rejected.
        assert!(build_rsync_argv(
            &HostEndpoint::Local,
            "/a",
            &target_ep,
            "/b",
            &["--delete".to_string()],
        )
        .is_err());
    }

    #[test]
    fn serde_roundtrips_for_public_types() {
        let pre_req: MigratePreflightReq = serde_json::from_value(serde_json::json!({
            "target_host": "tencent"
        }))
        .unwrap();
        assert_eq!(pre_req.target_host.as_str(), "tencent");
        assert_eq!(pre_req.target_dir, None);

        let mig_req: MigrateSessionReq = serde_json::from_value(serde_json::json!({
            "target_host": "tencent"
        }))
        .unwrap();
        assert!(mig_req.suspend_source);
        assert!(mig_req.extra_excludes.is_empty());

        let job = MigrateJobRecord {
            job_id: "M-1".into(),
            source_session_id: SessionId::new("s1"),
            source_host: HostId::new("local"),
            target_host: HostId::new("tencent"),
            target_dir: "/home/ubuntu/app".into(),
            agent: AgentKind::Agy,
            mode: MigrateMode::Native,
            code_sync: CodeSyncMode::Rsync,
            status: MigrateJobStatus::Running,
            current_stage: MigrateStage::TransferState,
            steps: vec![MigrateStageStep {
                stage: MigrateStage::Preflight,
                status: "done".into(),
                message: "ok".into(),
                started_ms: 1,
                finished_ms: Some(2),
            }],
            target_session_id: None,
            target_pane_id: None,
            target_tmux_target: None,
            resume_id: Some("cid-1".into()),
            warnings: vec![],
            error: None,
            created_ms: 1,
            updated_ms: 2,
        };
        let v = serde_json::to_value(&job).unwrap();
        assert_eq!(v["mode"], "native");
        assert_eq!(v["code_sync"], "rsync");
        assert_eq!(v["status"], "running");
        assert_eq!(v["current_stage"], "transfer_state");
        let back: MigrateJobRecord = serde_json::from_value(v).unwrap();
        assert_eq!(back, job);
    }

    #[test]
    fn host_endpoint_handles_ssh_and_peer_with_or_without_ssh_target() {
        let tmp = TempDirGuard::create("sf-ep-test").unwrap();
        let cfg = StarfaneConfig {
            nodes: vec![
                NodeConfig {
                    id: "vps".into(),
                    kind: NodeKindConfig::Ssh,
                    ssh_target: "ubuntu@vps".into(),
                    ..NodeConfig::default()
                },
                NodeConfig {
                    id: "peer-ssh".into(),
                    kind: NodeKindConfig::Peer,
                    ssh_target: "ubuntu@peer".into(),
                    endpoints: vec!["http://127.0.0.1:9001".into()],
                    ..NodeConfig::default()
                },
                NodeConfig {
                    id: "peer-http".into(),
                    kind: NodeKindConfig::Peer,
                    endpoints: vec!["http://127.0.0.1:9002".into()],
                    ..NodeConfig::default()
                },
            ],
            ..StarfaneConfig::default()
        };

        assert_eq!(
            resolve_host_endpoint(&cfg, tmp.path(), "local").unwrap(),
            HostEndpoint::Local
        );
        match resolve_host_endpoint(&cfg, tmp.path(), "vps").unwrap() {
            HostEndpoint::Ssh {
                ssh_target,
                control_path,
                ..
            } => {
                assert_eq!(ssh_target, "ubuntu@vps");
                assert!(control_path.ends_with("cm-vps.sock"));
            }
            HostEndpoint::Local => panic!("expected Ssh"),
        }
        match resolve_host_endpoint(&cfg, tmp.path(), "peer-ssh").unwrap() {
            HostEndpoint::Ssh {
                ssh_target,
                control_path,
                ..
            } => {
                assert_eq!(ssh_target, "ubuntu@peer");
                assert!(control_path.ends_with("cm-peer-peer-ssh.sock"));
            }
            HostEndpoint::Local => panic!("expected Ssh for peer with ssh_target"),
        }
        let err = resolve_host_endpoint(&cfg, tmp.path(), "peer-http").unwrap_err();
        assert!(err.contains("ssh_target"));
    }

    #[tokio::test]
    async fn preflight_and_job_enforce_host_policy_and_peer_handoff_fallback() {
        use crate::config::AgentHostPolicy;
        use std::sync::{Arc, Mutex as StdMutex};

        let tmp = TempDirGuard::create("sf-preflight-test").unwrap();
        let src_dir = tmp.path().join("src_repo");
        fs::create_dir_all(&src_dir).unwrap();
        fs::write(src_dir.join("README.md"), b"hello").unwrap();

        let mut cfg = StarfaneConfig::default();
        cfg.paths.tmux = "/usr/bin/false".into();
        cfg.zellij.enabled = false;
        cfg.nodes = vec![
            NodeConfig {
                id: "peer-http".into(),
                kind: NodeKindConfig::Peer,
                endpoints: vec!["http://127.0.0.1:19999".into()],
                ..NodeConfig::default()
            },
            NodeConfig {
                id: "gpu-blocked".into(),
                kind: NodeKindConfig::Ssh,
                ssh_target: "ubuntu@gpu".into(),
                ..NodeConfig::default()
            },
        ];
        cfg.agents.claude = AgentHostPolicy {
            default_host: Some("local".into()),
            allowed_hosts: vec!["local".into(), "peer-http".into()],
        };
        cfg.validate().unwrap();

        let core = Core::new(&crate::DaemonConfig {
            state_dir: tmp.path().join("state"),
            socket: tmp.path().join("state/starfaned.sock"),
            config: cfg,
            web_dir: None,
            foreground: true,
        })
        .unwrap();

        let sid = SessionId::new("cl-src-1");
        let now = id::now_ms();
        {
            let mut st = lock(&core.inner.state);
            st.sessions.insert(
                sid.clone(),
                SessionRecord {
                    session_id: sid.clone(),
                    agent: AgentKind::Claude,
                    custom_agent: None,
                    pane: Some(PaneId::new("%9")),
                    pane_resolution: PaneResolution::Env,
                    cwd: Some(src_dir.to_string_lossy().into_owned()),
                    git_root: None,
                    model: Some("opus".into()),
                    effort: Some("high".into()),
                    state: SessionState::Idle,
                    state_since_ms: now,
                    last_event_id: None,
                    last_event_ms: now,
                    last_message: None,
                    last_error: None,
                    parent_session_id: None,
                    is_subagent: false,
                    subagent_count: 0,
                    active_subagents: 0,
                    stage: None,
                    unread_inbox: 0,
                    confidence: Confidence::Exact,
                    tmux_target: Some("main:0.0".into()),
                    tmux_label: Some("main-claude".into()),
                    discovered_only: false,
                    transcript_path: None,
                    metrics: None,
                    host_id: None,
                    host_display_name: None,
                    mux_kind: Some("tmux".into()),
                    resume_id: Some("cl-src-1".into()),
                    suspended_at_ms: None,
                    recovery: None,
                    service_tier: None,
                    agy_orchestrator: None,
                    rollover_from: None,
                    rollover_to: None,
                },
            );
        }

        // 1. HTTP-only peer without ssh_target degrades gracefully to Handoff + None.
        let report_peer = run_preflight(
            &core,
            &sid,
            &MigratePreflightReq {
                target_host: HostId::new("peer-http"),
                target_dir: Some("/home/peer/src_repo".into()),
                mode: None,
                code_sync: None,
            },
        )
        .await
        .unwrap();
        assert!(!report_peer.can_native);
        assert!(!report_peer.can_rsync);
        assert_eq!(report_peer.default_mode, MigrateMode::Handoff);
        assert_eq!(report_peer.default_code_sync, CodeSyncMode::None);
        assert!(report_peer.agent_allowed_on_target);
        assert!(report_peer
            .native_block_reason
            .as_deref()
            .is_some_and(|s| s.contains("ssh_target")));
        assert!(report_peer
            .rsync_block_reason
            .as_deref()
            .is_some_and(|s| s.contains("ssh_target")));

        // 2. Disallowed target host triggers allowed_hosts policy in run_migration_job.
        let job = MigrateJobRecord {
            job_id: "M-test-policy".into(),
            source_session_id: sid.clone(),
            source_host: HostId::new("local"),
            target_host: HostId::new("gpu-blocked"),
            target_dir: "/home/ubuntu/src_repo".into(),
            agent: AgentKind::Claude,
            mode: MigrateMode::Handoff,
            code_sync: CodeSyncMode::None,
            status: MigrateJobStatus::Queued,
            current_stage: MigrateStage::Preflight,
            steps: Vec::new(),
            target_session_id: None,
            target_pane_id: None,
            target_tmux_target: None,
            resume_id: None,
            warnings: Vec::new(),
            error: None,
            created_ms: now,
            updated_ms: now,
        };
        let snapshots = Arc::new(StdMutex::new(Vec::new()));
        let snaps_cb = snapshots.clone();
        run_migration_job(
            core.clone(),
            job,
            MigrateSessionReq {
                target_host: HostId::new("gpu-blocked"),
                target_dir: Some("/home/ubuntu/src_repo".into()),
                mode: Some(MigrateMode::Handoff),
                code_sync: Some(CodeSyncMode::None),
                suspend_source: false,
                tmux_session: None,
                window_name: None,
                extra_excludes: Vec::new(),
                model: None,
                effort: None,
            },
            move |rec| {
                snaps_cb.lock().unwrap().push(rec);
            },
        )
        .await;

        let last = snapshots.lock().unwrap().last().unwrap().clone();
        assert_eq!(last.status, MigrateJobStatus::Failed);
        assert_eq!(last.current_stage, MigrateStage::Preflight);
        assert!(last
            .error
            .as_deref()
            .is_some_and(|e| e.contains("allowed_hosts")));
    }
}
