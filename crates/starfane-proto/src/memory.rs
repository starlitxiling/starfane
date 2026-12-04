//! Shared cross-agent memory protocol types stored in `starfane.db` with SQLite FTS5 indexing.

use crate::AgentKind;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;

/// Scope layer of a unified memory entry across Claude Code, Codex, and AGY.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryScope {
    Global,
    Project,
    #[default]
    Note,
}

impl MemoryScope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Global => "global",
            Self::Project => "project",
            Self::Note => "note",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "global" => Some(Self::Global),
            "project" => Some(Self::Project),
            "note" | "episode" => Some(Self::Note),
            _ => None,
        }
    }
}

impl fmt::Display for MemoryScope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Origin channel of a unified memory entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemorySource {
    #[default]
    Manual,
    Mcp,
    ImportClaude,
    ImportCodex,
    ImportAgy,
}

impl MemorySource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Manual => "manual",
            Self::Mcp => "mcp",
            Self::ImportClaude => "import_claude",
            Self::ImportCodex => "import_codex",
            Self::ImportAgy => "import_agy",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "manual" | "web" => Some(Self::Manual),
            "mcp" => Some(Self::Mcp),
            "import_claude" | "claude" => Some(Self::ImportClaude),
            "import_codex" | "codex" => Some(Self::ImportCodex),
            "import_agy" | "agy" | "gemini" => Some(Self::ImportAgy),
            _ => None,
        }
    }
}

impl fmt::Display for MemorySource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Dedup status computed during read-only legacy memory scanning.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryImportStatus {
    New,
    Duplicate,
    Updated,
}

impl MemoryImportStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::New => "new",
            Self::Duplicate => "duplicate",
            Self::Updated => "updated",
        }
    }
}

/// Persisted memory record stored in `starfane.db` (`memories` + `memories_fts`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryRecord {
    pub id: String,
    pub scope: MemoryScope,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    pub title: String,
    pub content: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    pub source: MemorySource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_agent: Option<AgentKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_hash: Option<String>,
    #[serde(default)]
    pub source_mtime_ms: u64,
    #[serde(default)]
    pub sync_locked: bool,
    #[serde(default)]
    pub pinned: bool,
    #[serde(default)]
    pub archived: bool,
    pub created_ms: u64,
    pub updated_ms: u64,
    #[serde(default)]
    pub last_accessed_ms: u64,
}

/// Input payload to save or upsert a unified memory record.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryCreateInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<MemoryScope>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    pub title: String,
    pub content: String,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub pinned: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<MemorySource>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_agent: Option<AgentKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_path: Option<String>,
}

/// Partial update payload for editing or pinning/archiving a memory entry.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryUpdateInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<MemoryScope>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tags: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pinned: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archived: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sync_locked: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_host: Option<String>,
}

/// Query parameters for FTS5 + structured filtering across `memories`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryQuery {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<MemoryScope>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<MemorySource>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(default)]
    pub include_archived: bool,
    #[serde(default = "default_true_bool")]
    pub include_global: bool,
    #[serde(default = "default_memory_limit")]
    pub limit: usize,
    #[serde(default)]
    pub offset: usize,
}

fn default_true_bool() -> bool {
    true
}

fn default_memory_limit() -> usize {
    50
}

impl Default for MemoryQuery {
    fn default() -> Self {
        Self {
            query: None,
            scope: None,
            project: None,
            tag: None,
            source: None,
            host: None,
            include_archived: false,
            include_global: true,
            limit: default_memory_limit(),
            offset: 0,
        }
    }
}

/// Search / list result item carrying relevance score.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MemorySearchHit {
    pub memory: MemoryRecord,
    #[serde(default)]
    pub score: f64,
}

/// Aggregate memory inventory and facets returned to the Web UI and MCP tools.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryStats {
    pub total: usize,
    pub active: usize,
    pub archived: usize,
    pub pinned: usize,
    #[serde(default)]
    pub sync_locked: usize,
    pub global_count: usize,
    pub project_count: usize,
    pub note_count: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub projects: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub by_source: BTreeMap<String, usize>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub by_host: BTreeMap<String, usize>,
}

/// Single candidate discovered by read-only scanning of Claude Code / Codex / AGY files.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryImportCandidate {
    pub candidate_id: String,
    pub source: MemorySource,
    pub source_agent: AgentKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_host: Option<String>,
    pub source_kind: String,
    #[serde(default)]
    pub is_rollout_summary: bool,
    pub scope: MemoryScope,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    pub title: String,
    pub content: String,
    pub preview: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    pub source_path: String,
    pub source_hash: String,
    pub updated_ms: u64,
    pub status: MemoryImportStatus,
    #[serde(default)]
    pub tombstoned: bool,
    #[serde(default)]
    pub sync_locked: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub existing_id: Option<String>,
}

/// Summary counters of a read-only legacy memory scan.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryImportScanCounts {
    pub total: usize,
    pub new_count: usize,
    pub duplicate_count: usize,
    pub updated_count: usize,
    pub claude_count: usize,
    pub codex_count: usize,
    pub agy_count: usize,
}

/// Preview report returned by `POST /api/memories/import/scan`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryImportScanReport {
    #[serde(default)]
    pub scanned_roots: Vec<String>,
    pub counts: MemoryImportScanCounts,
    #[serde(default)]
    pub candidates: Vec<MemoryImportCandidate>,
}

/// Confirmation request submitted to `POST /api/memories/import/apply`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryImportApplyRequest {
    #[serde(default)]
    pub candidate_ids: Vec<String>,
    #[serde(default)]
    pub overwrite_updated: bool,
}

/// Result returned after importing selected candidates into `starfane.db`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryImportApplyResult {
    pub inserted: usize,
    pub updated: usize,
    pub skipped_duplicate: usize,
    pub skipped_unselected: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub records: Vec<MemoryRecord>,
}

/// Live status of local native core-memory auto-sync (`~/.claude`, `~/.codex`, `~/.gemini`, `.agents/rules`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryAutoSyncStatus {
    pub enabled: bool,
    pub interval_secs: u64,
    pub last_sync_ms: u64,
    pub last_change_ms: u64,
    pub watched_candidates: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub synced_hosts: Vec<String>,
    pub inserted_total: usize,
    pub updated_total: usize,
    pub last_inserted: usize,
    pub last_updated: usize,
    pub locked_count: usize,
    pub tombstoned_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

/// Outcome of a single incremental local core-memory sync pass (`POST /api/memories/sync`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemorySyncResult {
    pub watched_candidates: usize,
    pub inserted: usize,
    pub updated: usize,
    pub unchanged: usize,
    pub skipped_locked: usize,
    pub skipped_tombstoned: usize,
    pub active_total: usize,
    pub synced_ms: u64,
}
