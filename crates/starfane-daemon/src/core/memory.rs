//! Cross-agent unified memory service (`Claude Code` / `Codex` / `AGY`) backed by
//! `<state_dir>/starfane.db` (`memories` + CJK-aware `memories_fts` FTS5).
//!
//! Native local core memories (`~/.claude/projects/*/memory/*.md`, `~/.claude/CLAUDE.md`,
//! `~/.codex/memories*/memory_summary.md`, `~/.codex/AGENTS.md`, `~/.gemini/{AGENTS,GEMINI}.md`,
//! `~/.gemini/config/{AGENTS,GEMINI}.md`, `~/.gemini/config/rules/*.md`,
//! `~/.gemini/antigravity*/knowledge/**/*.md`, and `<repo>/.agents/rules/*.md`) are watched
//! strictly read-only via incremental `mtime_ms + content_hash` sync, respecting user archive/delete
//! tombstones and manual-edit locks (`sync_locked`), and NEVER modifying or deleting files on disk.

use crate::config::MemoryConfig;
use crate::core::{lock, Core};
use crate::db::{
    compute_memory_content_hash, normalize_memory_tags, MemorySaveParams, MemorySourceLookup,
    SqliteDb,
};
use starfane_proto::{
    id::now_ms, AgentKind, ApiError, DaemonEvent, ErrorCode, MemoryAutoSyncStatus,
    MemoryCreateInput, MemoryImportApplyResult, MemoryImportCandidate, MemoryImportScanCounts,
    MemoryImportScanReport, MemoryImportStatus, MemoryQuery, MemoryRecord, MemoryScope,
    MemorySearchHit, MemorySource, MemoryStats, MemorySyncResult, MemoryUpdateInput, SessionId,
};
use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::UNIX_EPOCH;
use tokio::sync::Notify;

const MAX_IMPORT_FILE_BYTES: u64 = 512 * 1024;
const MAX_IMPORT_SCAN_CANDIDATES: usize = 600;
const MCP_SEARCH_TOUCH_CAP: usize = 25;

#[derive(Debug, Clone, serde::Deserialize)]
pub struct RemoteMemoryFileBlob {
    pub path: String,
    pub mtime_ms: u64,
    pub content: String,
}

#[derive(Debug, Clone, serde::Deserialize)]
pub struct RemoteMemoryScanPayload {
    pub home: String,
    #[serde(default)]
    pub files: Vec<RemoteMemoryFileBlob>,
}

pub(crate) struct MemorySyncRuntime {
    pub active_count: usize,
    pub status: MemoryAutoSyncStatus,
    pub wake: Arc<Notify>,
}

impl MemorySyncRuntime {
    pub fn new(cfg: &MemoryConfig, initial_active_count: usize) -> Self {
        Self {
            active_count: initial_active_count,
            status: MemoryAutoSyncStatus {
                enabled: cfg.auto_sync,
                interval_secs: cfg.sync_interval_secs.max(10),
                ..Default::default()
            },
            wake: Arc::new(Notify::new()),
        }
    }
}

impl Core {
    pub(crate) fn memory_active_count(&self) -> usize {
        lock(&self.inner.memory_sync).active_count
    }

    pub(crate) fn memory_sync_status(&self) -> MemoryAutoSyncStatus {
        lock(&self.inner.memory_sync).status.clone()
    }

    pub(crate) fn memory_sync_wake(&self) -> Arc<Notify> {
        lock(&self.inner.memory_sync).wake.clone()
    }

    /// Coalesced wakeup for background local core-memory sync (e.g. after a local agent turn ends).
    pub(crate) fn request_local_memory_sync(&self) {
        let rt = lock(&self.inner.memory_sync);
        if rt.status.enabled {
            rt.wake.notify_one();
        }
    }

    pub(crate) fn refresh_memory_runtime_stats(&self, publish_sse: bool) {
        let Ok(db) = self.inner.store.db() else {
            return;
        };
        let Ok(stats) = db.memory_stats() else {
            return;
        };
        let tombstoned_count = db
            .memory_source_index()
            .map(|idx| idx.tombstones.len() + stats.archived)
            .unwrap_or(stats.archived);
        let (active_count, status_snap) = {
            let mut rt = lock(&self.inner.memory_sync);
            rt.active_count = stats.active;
            rt.status.locked_count = stats.sync_locked;
            rt.status.tombstoned_count = tombstoned_count;
            (rt.active_count, rt.status.clone())
        };
        if publish_sse {
            self.publish(|seq| DaemonEvent::Memories {
                seq,
                active_count,
                sync: status_snap,
            });
        }
    }

    /// Search or browse unified memories stored in `starfane.db`.
    pub(crate) fn list_or_search_memories(
        &self,
        mut query: MemoryQuery,
        caller_session: Option<&SessionId>,
        touch_accessed: bool,
    ) -> Result<(Vec<MemorySearchHit>, MemoryStats), ApiError> {
        if query
            .project
            .as_deref()
            .is_some_and(|p| p.trim().eq_ignore_ascii_case("current"))
        {
            query.project = caller_session.and_then(|sid| self.infer_project_for_session(sid));
        }
        let db = self
            .inner
            .store
            .db()
            .map_err(|e| ApiError::internal(e.to_string()))?;
        let hits = db
            .memory_search(&query)
            .map_err(|e| ApiError::internal(format!("memory_search: {e}")))?;
        if touch_accessed
            && query.query.as_deref().is_some_and(|s| !s.trim().is_empty())
            && !hits.is_empty()
        {
            let ids: Vec<String> = hits
                .iter()
                .take(MCP_SEARCH_TOUCH_CAP)
                .map(|h| h.memory.id.clone())
                .collect();
            let _ = db.memory_touch_accessed(&ids, now_ms());
        }
        let stats = db
            .memory_stats()
            .map_err(|e| ApiError::internal(format!("memory_stats: {e}")))?;
        {
            let mut rt = lock(&self.inner.memory_sync);
            rt.active_count = stats.active;
            rt.status.locked_count = stats.sync_locked;
        }
        Ok((hits, stats))
    }

    /// Save or upsert a memory into `starfane.db`.
    pub(crate) fn save_memory(
        &self,
        mut input: MemoryCreateInput,
        caller_session: Option<&SessionId>,
        caller_cwd_hint: Option<&str>,
        upsert_by_title: bool,
    ) -> Result<(MemoryRecord, bool), ApiError> {
        let title = input.title.trim().to_string();
        if title.is_empty() {
            return Err(ApiError::bad_request("memory `title` must not be empty"));
        }
        if title.chars().count() > 200 {
            return Err(ApiError::bad_request(
                "memory `title` exceeds 200 characters",
            ));
        }
        let content = input.content.trim().to_string();
        if content.is_empty() {
            return Err(ApiError::bad_request("memory `content` must not be empty"));
        }
        if content.len() > MAX_IMPORT_FILE_BYTES as usize {
            return Err(ApiError::bad_request(
                "memory `content` exceeds 512 KiB limit",
            ));
        }

        let mut inferred_agent = input.source_agent;
        let mut inferred_host = input
            .source_host
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("shared"))
            .map(str::to_string);
        let mut inferred_project = input
            .project
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        if let Some(sid) = caller_session {
            let st = lock(&self.inner.state);
            if let Some(s) = st.sessions.get(sid) {
                if inferred_agent.is_none() {
                    inferred_agent = Some(s.agent);
                }
                if inferred_host.is_none() {
                    inferred_host = Some(
                        s.host_id
                            .as_ref()
                            .map(|h| h.as_str().to_string())
                            .unwrap_or_else(|| "local".to_string()),
                    );
                }
                if inferred_project.is_none() {
                    inferred_project = project_from_session_record(s);
                }
            }
        }
        if inferred_project.is_none() {
            if let Some(cwd) = caller_cwd_hint {
                if let Some(home) = current_home_dir() {
                    inferred_project = infer_project_from_cwd_path(&home, cwd);
                }
            }
        }

        let scope = match input.scope {
            Some(sc) => sc,
            None => {
                if inferred_project.is_some() {
                    MemoryScope::Project
                } else {
                    MemoryScope::Note
                }
            }
        };
        let project = if scope == MemoryScope::Global {
            None
        } else {
            inferred_project
        };

        input.tags = normalize_memory_tags(&input.tags);
        let db = self
            .inner
            .store
            .db()
            .map_err(|e| ApiError::internal(e.to_string()))?;
        let out = db
            .memory_save_or_upsert(&MemorySaveParams {
                scope,
                project,
                title,
                content,
                tags: input.tags,
                source: input.source.unwrap_or(MemorySource::Manual),
                source_agent: inferred_agent,
                source_host: inferred_host,
                source_path: input.source_path,
                source_mtime_ms: 0,
                created_ms: None,
                pinned: input.pinned,
                now_ms: now_ms(),
                upsert_by_title,
                overwrite_same_path: false,
                respect_lock_and_archive: false,
                clear_tombstone: false,
            })
            .map_err(|e| ApiError::internal(format!("save_memory: {e}")))?;
        self.refresh_memory_runtime_stats(true);
        Ok(out)
    }

    /// Update an existing memory record by id.
    pub(crate) fn update_memory(
        &self,
        id: &str,
        patch: MemoryUpdateInput,
    ) -> Result<MemoryRecord, ApiError> {
        let clean_id = id.trim();
        if clean_id.is_empty() {
            return Err(ApiError::bad_request("memory `id` must not be empty"));
        }
        if let Some(ref title) = patch.title {
            let t = title.trim();
            if t.is_empty() {
                return Err(ApiError::bad_request("memory `title` must not be empty"));
            }
            if t.chars().count() > 200 {
                return Err(ApiError::bad_request(
                    "memory `title` exceeds 200 characters",
                ));
            }
        }
        if let Some(ref content) = patch.content {
            if content.trim().is_empty() {
                return Err(ApiError::bad_request("memory `content` must not be empty"));
            }
            if content.len() > MAX_IMPORT_FILE_BYTES as usize {
                return Err(ApiError::bad_request(
                    "memory `content` exceeds 512 KiB limit",
                ));
            }
        }
        let unlocked = patch.sync_locked == Some(false);
        let db = self
            .inner
            .store
            .db()
            .map_err(|e| ApiError::internal(e.to_string()))?;
        let updated = db
            .memory_update(clean_id, &patch, now_ms())
            .map_err(|e| ApiError::internal(format!("update_memory: {e}")))?
            .ok_or_else(|| ApiError::not_found(format!("memory not found: {clean_id}")))?;
        self.refresh_memory_runtime_stats(true);
        if unlocked && updated.source_path.is_some() {
            self.request_local_memory_sync();
        }
        Ok(updated)
    }

    /// Soft-archive or hard-delete a memory record by id (recording a tombstone on hard-delete of file-backed entries).
    pub(crate) fn forget_memory(
        &self,
        id: &str,
        hard_delete: bool,
    ) -> Result<serde_json::Value, ApiError> {
        let clean_id = id.trim();
        if clean_id.is_empty() {
            return Err(ApiError::bad_request("memory `id` must not be empty"));
        }
        let db = self
            .inner
            .store
            .db()
            .map_err(|e| ApiError::internal(e.to_string()))?;
        let Some((archived, deleted)) = db
            .memory_forget(clean_id, hard_delete, now_ms())
            .map_err(|e| ApiError::internal(format!("forget_memory: {e}")))?
        else {
            return Err(ApiError::not_found(format!("memory not found: {clean_id}")));
        };
        self.refresh_memory_runtime_stats(true);
        Ok(serde_json::json!({
            "id": clean_id,
            "archived": archived,
            "deleted": deleted,
        }))
    }

    /// Export selected memories to portable human-readable Markdown.
    pub(crate) fn export_memories_markdown(
        &self,
        scope: Option<MemoryScope>,
        project: Option<&str>,
        include_archived: bool,
    ) -> Result<String, ApiError> {
        let db = self
            .inner
            .store
            .db()
            .map_err(|e| ApiError::internal(e.to_string()))?;
        let items = db
            .memory_list_for_export(scope, project, include_archived)
            .map_err(|e| ApiError::internal(format!("export_memories: {e}")))?;
        Ok(format_memories_markdown(&items))
    }

    fn local_session_workspace_roots(&self) -> Vec<PathBuf> {
        let st = lock(&self.inner.state);
        let mut out = Vec::new();
        for s in st.sessions.values() {
            if !s.is_local_host() {
                continue;
            }
            if let Some(ref gr) = s.git_root {
                let t = gr.trim();
                if !t.is_empty() {
                    out.push(PathBuf::from(t));
                }
            } else if let Some(ref cwd) = s.cwd {
                let t = cwd.trim();
                if !t.is_empty() {
                    out.push(PathBuf::from(t));
                }
            }
        }
        out
    }

    /// Read-only incremental sync of local Claude Code, Codex, and AGY core memories into `starfane.db`.
    /// Excludes `rollout_summaries` and never modifies or deletes source files on disk.
    pub(crate) fn sync_local_native_memories(&self) -> Result<MemorySyncResult, ApiError> {
        let home = current_home_dir().ok_or_else(|| {
            ApiError::new(
                ErrorCode::Unavailable,
                "cannot resolve HOME directory for memory sync",
            )
        })?;
        let extra_roots = self.local_session_workspace_roots();
        let db = self
            .inner
            .store
            .db()
            .map_err(|e| ApiError::internal(e.to_string()))?;
        let ts = now_ms();
        match sync_native_core_memories_in(&home, &extra_roots, &db, ts) {
            Ok(res) => {
                let changed = res.inserted > 0 || res.updated > 0;
                let (active_count, status_snap) = {
                    let mut rt = lock(&self.inner.memory_sync);
                    rt.active_count = res.active_total;
                    rt.status.last_sync_ms = res.synced_ms;
                    rt.status.watched_candidates = res.watched_candidates;
                    rt.status.last_inserted = res.inserted;
                    rt.status.last_updated = res.updated;
                    rt.status.inserted_total =
                        rt.status.inserted_total.saturating_add(res.inserted);
                    rt.status.updated_total = rt.status.updated_total.saturating_add(res.updated);
                    rt.status.locked_count = res.skipped_locked;
                    rt.status.tombstoned_count = res.skipped_tombstoned;
                    if !rt.status.synced_hosts.iter().any(|h| h == "local") {
                        rt.status.synced_hosts.insert(0, "local".to_string());
                    }
                    rt.status.last_error = None;
                    if changed {
                        rt.status.last_change_ms = res.synced_ms;
                    }
                    (rt.active_count, rt.status.clone())
                };
                if changed {
                    self.publish(|seq| DaemonEvent::Memories {
                        seq,
                        active_count,
                        sync: status_snap,
                    });
                }
                Ok(res)
            }
            Err(e) => {
                let msg = format!("sync_local_native_memories: {e}");
                lock(&self.inner.memory_sync).status.last_error = Some(msg.clone());
                Err(ApiError::internal(msg))
            }
        }
    }

    /// Read-only incremental sync of local + online remote SSH hosts' core memories into `starfane.db`.
    pub(crate) async fn sync_all_native_memories(&self) -> Result<MemorySyncResult, ApiError> {
        let core_local = self.clone();
        let mut combined =
            tokio::task::spawn_blocking(move || core_local.sync_local_native_memories())
                .await
                .map_err(|e| ApiError::internal(e.to_string()))??;

        let mut synced_hosts = vec!["local".to_string()];
        let remote_targets: Vec<(String, Arc<dyn crate::nodes::NodeProvider>)> = self
            .inner
            .remote_nodes
            .iter()
            .filter(|(_, p)| p.circuit_status() == starfane_proto::HostStatus::Online)
            .map(|(hid, p)| (hid.as_str().to_string(), p.clone()))
            .collect();

        for (hid, provider) in remote_targets {
            let Ok(Some(payload)) = tokio::time::timeout(
                std::time::Duration::from_secs(6),
                provider.fetch_native_memories(),
            )
            .await
            else {
                continue;
            };
            let core_rem = self.clone();
            let hid_owned = hid.clone();
            if let Ok(Ok(rem_res)) =
                tokio::task::spawn_blocking(move || -> io::Result<MemorySyncResult> {
                    let db = core_rem.inner.store.db()?;
                    sync_remote_native_memories_in(
                        &hid_owned,
                        Path::new(&payload.home),
                        &payload.files,
                        &db,
                        now_ms(),
                    )
                })
                .await
            {
                synced_hosts.push(hid);
                combined.watched_candidates += rem_res.watched_candidates;
                combined.inserted += rem_res.inserted;
                combined.updated += rem_res.updated;
                combined.unchanged += rem_res.unchanged;
                combined.skipped_locked += rem_res.skipped_locked;
                combined.skipped_tombstoned += rem_res.skipped_tombstoned;
                combined.active_total = rem_res.active_total;
            }
        }

        let remote_changed = combined.inserted > 0 || combined.updated > 0;
        let (active_count, status_snap) = {
            let mut rt = lock(&self.inner.memory_sync);
            rt.active_count = combined.active_total;
            rt.status.watched_candidates = combined.watched_candidates;
            rt.status.synced_hosts = synced_hosts;
            rt.status.last_inserted = combined.inserted;
            rt.status.last_updated = combined.updated;
            if remote_changed {
                rt.status.last_change_ms = combined.synced_ms;
            }
            (rt.active_count, rt.status.clone())
        };
        if remote_changed {
            self.publish(|seq| DaemonEvent::Memories {
                seq,
                active_count,
                sync: status_snap,
            });
        }
        Ok(combined)
    }

    /// Strictly read-only scan of `~/.claude`, `~/.codex`, `~/.gemini`, and local `.agents/rules` files
    /// (including optional Codex rollout summaries for manual preview/import).
    pub(crate) fn scan_legacy_memories(&self) -> Result<MemoryImportScanReport, ApiError> {
        let home = current_home_dir().ok_or_else(|| {
            ApiError::new(
                ErrorCode::Unavailable,
                "cannot resolve HOME directory for scan",
            )
        })?;
        let extra_roots = self.local_session_workspace_roots();
        let db = self
            .inner
            .store
            .db()
            .map_err(|e| ApiError::internal(e.to_string()))?;
        let lookup = db
            .memory_source_index()
            .map_err(|e| ApiError::internal(format!("memory_source_index: {e}")))?;
        scan_legacy_memories_with_roots(&home, &extra_roots, &lookup)
            .map_err(|e| ApiError::internal(format!("scan_legacy_memories: {e}")))
    }

    /// Import user-selected legacy candidates from a fresh read-only scan into `starfane.db`.
    /// Explicitly importing a previously tombstoned/archived candidate clears its tombstone.
    pub(crate) fn apply_legacy_memory_import(
        &self,
        candidate_ids: &[String],
        overwrite_updated: bool,
    ) -> Result<MemoryImportApplyResult, ApiError> {
        let selected: HashSet<&str> = candidate_ids
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .collect();
        if selected.is_empty() {
            return Err(ApiError::bad_request(
                "select at least one memory candidate to import",
            ));
        }
        let home = current_home_dir().ok_or_else(|| {
            ApiError::new(
                ErrorCode::Unavailable,
                "cannot resolve HOME directory for import",
            )
        })?;
        let extra_roots = self.local_session_workspace_roots();
        let db = self
            .inner
            .store
            .db()
            .map_err(|e| ApiError::internal(e.to_string()))?;
        let lookup = db
            .memory_source_index()
            .map_err(|e| ApiError::internal(format!("memory_source_index: {e}")))?;
        let report = scan_legacy_memories_with_roots(&home, &extra_roots, &lookup)
            .map_err(|e| ApiError::internal(format!("rescan before import: {e}")))?;

        let mut res = MemoryImportApplyResult::default();
        let fallback_ts = now_ms();
        for cand in report.candidates {
            if !selected.contains(cand.candidate_id.as_str()) {
                res.skipped_unselected += 1;
                continue;
            }
            if cand.status == MemoryImportStatus::Duplicate && !cand.tombstoned {
                res.skipped_duplicate += 1;
                continue;
            }
            if cand.status == MemoryImportStatus::Updated && !overwrite_updated && !cand.tombstoned
            {
                res.skipped_unselected += 1;
                continue;
            }

            let was_updated = cand.status == MemoryImportStatus::Updated;
            let effective_ts = if cand.updated_ms > 0 {
                cand.updated_ms
            } else {
                fallback_ts
            };
            let (rec, dedup) = db
                .memory_save_or_upsert(&MemorySaveParams {
                    scope: cand.scope,
                    project: cand.project.clone(),
                    title: cand.title.clone(),
                    content: cand.content.clone(),
                    tags: cand.tags.clone(),
                    source: cand.source,
                    source_agent: Some(cand.source_agent),
                    source_host: Some(cand.source_host.clone().unwrap_or_else(|| "local".into())),
                    source_path: Some(cand.source_path.clone()),
                    source_mtime_ms: cand.updated_ms,
                    created_ms: Some(effective_ts),
                    pinned: cand.source_kind.ends_with("_rules"),
                    now_ms: if was_updated {
                        fallback_ts
                    } else {
                        effective_ts
                    },
                    upsert_by_title: false,
                    overwrite_same_path: overwrite_updated || cand.tombstoned,
                    respect_lock_and_archive: false,
                    clear_tombstone: true,
                })
                .map_err(|e| ApiError::internal(format!("import candidate {}: {e}", cand.title)))?;

            if dedup && !cand.tombstoned {
                res.skipped_duplicate += 1;
            } else if was_updated {
                res.updated += 1;
                res.records.push(rec);
            } else {
                res.inserted += 1;
                res.records.push(rec);
            }
        }
        self.refresh_memory_runtime_stats(true);
        Ok(res)
    }

    fn infer_project_for_session(&self, sid: &SessionId) -> Option<String> {
        let st = lock(&self.inner.state);
        st.sessions.get(sid).and_then(project_from_session_record)
    }
}

fn current_home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
}

fn project_from_session_record(s: &starfane_proto::SessionRecord) -> Option<String> {
    let raw = s.git_root.as_deref().or(s.cwd.as_deref())?;
    let home = current_home_dir();
    match home {
        Some(h) => infer_project_from_cwd_path(&h, raw),
        None => infer_project_from_cwd_path(Path::new("/nonexistent-home"), raw),
    }
}

pub(crate) fn infer_project_from_cwd_path(home: &Path, cwd: &str) -> Option<String> {
    let trimmed = cwd.trim().trim_end_matches('/');
    if trimmed.is_empty() || trimmed == "/" {
        return None;
    }
    let home_str = home.to_string_lossy();
    let home_clean = home_str.trim_end_matches('/');
    if !home_clean.is_empty() && trimmed == home_clean {
        return None;
    }
    if let Some(work_rel) = trimmed
        .strip_prefix(&format!("{home_clean}/Work/"))
        .or_else(|| trimmed.strip_prefix("/mnt/nas-workspace/"))
    {
        let repo = work_rel.split('/').next().unwrap_or("").trim();
        if !repo.is_empty() {
            return Some(repo.to_string());
        }
    }
    if let Some(rest) = trimmed.strip_prefix(&format!("{home_clean}/")) {
        let top = rest.split('/').next().unwrap_or("").trim();
        if !top.is_empty() && top != "Work" && !top.starts_with('.') {
            return Some(top.to_string());
        }
    }
    Path::new(trimmed)
        .file_name()
        .and_then(|s| s.to_str())
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "Work")
        .map(str::to_string)
}

/// Decode Claude Code's `-Users-<user>-Work-<repo>` folder slug without mangling
/// hyphenated repository names like `unit-collect-teleop` or `object-centric-diffusion`.
pub(crate) fn infer_project_from_claude_slug(home: &Path, slug: &str) -> Option<String> {
    let home_canon = home
        .to_string_lossy()
        .trim_end_matches('/')
        .replace(['/', '.'], "-");
    let rest = if slug == home_canon {
        return None;
    } else if let Some(after) = slug.strip_prefix(&format!("{home_canon}-")) {
        after
    } else if let Some(idx) = slug.find("-Work-") {
        &slug[idx + "-Work-".len()..]
    } else {
        slug
    };

    let clean_work = rest.strip_prefix("Work-").unwrap_or(rest).trim();
    if clean_work.is_empty() || clean_work.starts_with('.') {
        return None;
    }
    let work_dir = home.join("Work").join(clean_work);
    if work_dir.is_dir() {
        return Some(clean_work.to_string());
    }
    // Check nested Work dirs if present (e.g. `Work/foo/bar` encoded as `foo-bar`).
    if let Ok(rd) = fs::read_dir(home.join("Work")) {
        let mut best: Option<String> = None;
        for ent in rd.flatten() {
            if let Some(name) = ent.file_name().to_str() {
                if (clean_work == name || clean_work.starts_with(&format!("{name}-")))
                    && best.as_ref().is_none_or(|b| name.len() > b.len())
                {
                    best = Some(name.to_string());
                }
            }
        }
        if let Some(found) = best {
            return Some(found);
        }
    }
    Some(clean_work.to_string())
}

#[derive(Default)]
struct ParsedFrontmatter {
    name: Option<String>,
    description: Option<String>,
    kind: Option<String>,
    body: String,
}

fn parse_frontmatter_and_body(raw: &str) -> ParsedFrontmatter {
    let normalized = raw.replace("\r\n", "\n");
    let trimmed = normalized.trim_start_matches('\u{feff}');
    if let Some(after_start) = trimmed.strip_prefix("---\n") {
        if let Some(end_idx) = after_start.find("\n---") {
            let fm = &after_start[..end_idx];
            let rest = &after_start[end_idx + "\n---".len()..];
            let body = rest.trim_start_matches('\n').trim().to_string();
            let mut parsed = ParsedFrontmatter {
                body,
                ..Default::default()
            };
            for line in fm.lines() {
                let t = line.trim();
                if let Some((k, v)) = t.split_once(':') {
                    let key = k.trim().to_ascii_lowercase();
                    let val = v
                        .trim()
                        .trim_matches('"')
                        .trim_matches('\'')
                        .trim()
                        .to_string();
                    if val.is_empty() {
                        continue;
                    }
                    match key.as_str() {
                        "name" | "title" => parsed.name = Some(val),
                        "description" | "summary" => parsed.description = Some(val),
                        "type" | "scope" => parsed.kind = Some(val),
                        _ => {}
                    }
                }
            }
            return parsed;
        }
    }
    ParsedFrontmatter {
        body: normalized.trim().to_string(),
        ..Default::default()
    }
}

fn is_pure_claude_index_memory_md(content: &str) -> bool {
    let mut non_empty = 0usize;
    let mut link_bullets = 0usize;
    for line in content.lines() {
        let t = line.trim();
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        non_empty += 1;
        if (t.starts_with("- ") || t.starts_with("* ")) && t.contains(".md)") {
            link_bullets += 1;
        }
    }
    non_empty > 0 && link_bullets * 10 >= non_empty * 8
}

fn extract_heading_or_fallback(body: &str, file_path: &Path) -> String {
    for line in body.lines() {
        let t = line.trim();
        if let Some(h) = t
            .strip_prefix("# ")
            .or_else(|| t.strip_prefix("## "))
            .or_else(|| t.strip_prefix("### "))
        {
            let clean = h.trim();
            if !clean.is_empty() {
                return truncate_chars(clean, 120);
            }
        }
    }
    let stem = file_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("memory");
    stem.replace(['-', '_'], " ")
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for (idx, ch) in s.chars().enumerate() {
        if idx >= max_chars {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}

fn make_preview(content: &str) -> String {
    let compact: Vec<&str> = content
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .take(4)
        .collect();
    truncate_chars(&compact.join(" "), 240)
}

fn mtime_ms_of(path: &Path) -> u64 {
    fs::metadata(path)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

fn candidate_id_for(source: MemorySource, source_path: &str) -> String {
    // Stable FNV-1a across processes.
    let mut x: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in source.as_str().as_bytes() {
        x ^= u64::from(b);
        x = x.wrapping_mul(0x0100_0000_01b3);
    }
    x ^= u64::from(b':');
    x = x.wrapping_mul(0x0100_0000_01b3);
    for &b in source_path.as_bytes() {
        x ^= u64::from(b);
        x = x.wrapping_mul(0x0100_0000_01b3);
    }
    format!("imp-{x:016x}")
}

fn read_text_file_safe(path: &Path) -> Option<String> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_IMPORT_FILE_BYTES {
        return None;
    }
    let bytes = fs::read(path).ok()?;
    if bytes.contains(&0) {
        return None;
    }
    let text = String::from_utf8(bytes).ok()?;
    if text.trim().is_empty() {
        return None;
    }
    Some(text)
}

#[derive(Debug, Clone)]
enum DiscoveredFileParser {
    ClaudeTopic {
        inferred_project: Option<String>,
        skip_if_pure_index: bool,
    },
    FixedGlobalRule {
        title: String,
        tags: Vec<String>,
    },
    CodexSummary {
        tags: Vec<String>,
    },
    CodexRollout,
    CodexTaskCatalog,
    AgyRuleOrKnowledge {
        scope: MemoryScope,
        project: Option<String>,
        tags: Vec<String>,
    },
}

#[derive(Debug, Clone)]
struct DiscoveredMemoryFile {
    path: PathBuf,
    source: MemorySource,
    source_agent: AgentKind,
    source_kind: &'static str,
    is_rollout_summary: bool,
    pinned_default: bool,
    parser: DiscoveredFileParser,
}

#[derive(Debug, Clone)]
struct ParsedMemoryCandidateData {
    scope: MemoryScope,
    project: Option<String>,
    title: String,
    content: String,
    tags: Vec<String>,
}

fn collect_local_workspace_roots(home: &Path, extra_roots: &[PathBuf]) -> Vec<PathBuf> {
    let mut seen = HashSet::<PathBuf>::new();
    let mut roots = Vec::new();
    let mut push_dir = |p: PathBuf| {
        if !p.is_dir() {
            return;
        }
        let canon = fs::canonicalize(&p).unwrap_or_else(|_| p.clone());
        if seen.insert(canon) {
            roots.push(p);
        }
    };

    let work_dir = home.join("Work");
    if let Ok(rd) = fs::read_dir(&work_dir) {
        let mut entries: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
        entries.sort();
        for p in entries {
            push_dir(p);
        }
    }
    let anyverse = home.join("anyverse");
    if anyverse.is_dir() {
        push_dir(anyverse);
    }
    for r in extra_roots {
        push_dir(r.clone());
    }
    roots
}

fn is_codex_internal_scratch(rel_path: &str) -> bool {
    let norm = rel_path.replace('\\', "/");
    if matches!(
        norm.as_str(),
        "raw_memories.md" | "phase2_workspace_diff.md"
    ) {
        return true;
    }
    norm.starts_with("extensions/") && norm.ends_with("/instructions.md")
}

fn discover_native_memory_files(
    home: &Path,
    extra_workspace_roots: &[PathBuf],
    include_rollouts: bool,
) -> (Vec<String>, Vec<DiscoveredMemoryFile>) {
    let mut scanned_roots = Vec::new();
    let mut files_out = Vec::new();
    let mut seen_canon = HashSet::<PathBuf>::new();

    let mut push_file = |spec: DiscoveredMemoryFile| {
        if files_out.len() >= MAX_IMPORT_SCAN_CANDIDATES {
            return;
        }
        let Ok(meta) = fs::metadata(&spec.path) else {
            return;
        };
        if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_IMPORT_FILE_BYTES {
            return;
        }
        let canon = fs::canonicalize(&spec.path).unwrap_or_else(|_| spec.path.clone());
        if seen_canon.insert(canon) {
            files_out.push(spec);
        }
    };

    // 1. Claude Code: ~/.claude/projects/*/memory/*.md + ~/.claude/CLAUDE.md
    let claude_dir = home.join(".claude");
    if claude_dir.is_dir() {
        scanned_roots.push(claude_dir.display().to_string());
        let projects_dir = claude_dir.join("projects");
        if let Ok(proj_entries) = fs::read_dir(&projects_dir) {
            let mut proj_dirs: Vec<PathBuf> = proj_entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.is_dir())
                .collect();
            proj_dirs.sort();
            for pdir in proj_dirs {
                let slug = pdir.file_name().and_then(|s| s.to_str()).unwrap_or("");
                let inferred_proj = infer_project_from_claude_slug(home, slug);
                let mem_dir = pdir.join("memory");
                if !mem_dir.is_dir() {
                    continue;
                }
                let mut md_files = Vec::new();
                if let Ok(entries) = fs::read_dir(&mem_dir) {
                    for ent in entries.flatten() {
                        let fp = ent.path();
                        if fp.extension().and_then(|e| e.to_str()) == Some("md") {
                            md_files.push(fp);
                        }
                    }
                }
                md_files.sort();
                let has_siblings = md_files
                    .iter()
                    .any(|p| p.file_name().and_then(|n| n.to_str()) != Some("MEMORY.md"));
                for fp in md_files {
                    let is_index_name =
                        fp.file_name().and_then(|n| n.to_str()) == Some("MEMORY.md");
                    push_file(DiscoveredMemoryFile {
                        path: fp,
                        source: MemorySource::ImportClaude,
                        source_agent: AgentKind::Claude,
                        source_kind: "claude_memory",
                        is_rollout_summary: false,
                        pinned_default: false,
                        parser: DiscoveredFileParser::ClaudeTopic {
                            inferred_project: inferred_proj.clone(),
                            skip_if_pure_index: is_index_name && has_siblings,
                        },
                    });
                }
            }
        }
        push_file(DiscoveredMemoryFile {
            path: claude_dir.join("CLAUDE.md"),
            source: MemorySource::ImportClaude,
            source_agent: AgentKind::Claude,
            source_kind: "claude_rules",
            is_rollout_summary: false,
            pinned_default: true,
            parser: DiscoveredFileParser::FixedGlobalRule {
                title: "Claude 全局指令 (CLAUDE.md)".into(),
                tags: vec!["global-rules".into(), "claude".into()],
            },
        });
    }

    // 2. Codex CLI: newest ~/.codex/memories*/memory_summary.md + ~/.codex/AGENTS.md
    //    (plus optional rollout_summaries/*.md when `include_rollouts == true`).
    let codex_dir = home.join(".codex");
    if codex_dir.is_dir() {
        scanned_roots.push(codex_dir.display().to_string());

        let mut newest_summary: Option<(u64, PathBuf, &'static str)> = None;
        for sub in ["memories", "memories_v2"] {
            let summary_fp = codex_dir.join(sub).join("memory_summary.md");
            if summary_fp.is_file() {
                let mt = mtime_ms_of(&summary_fp);
                if newest_summary
                    .as_ref()
                    .is_none_or(|(best, _, _)| mt > *best)
                {
                    newest_summary = Some((mt, summary_fp, sub));
                }
            }
        }
        if let Some((_, summary_fp, sub)) = newest_summary {
            push_file(DiscoveredMemoryFile {
                path: summary_fp,
                source: MemorySource::ImportCodex,
                source_agent: AgentKind::Codex,
                source_kind: "codex_summary",
                is_rollout_summary: false,
                pinned_default: false,
                parser: DiscoveredFileParser::CodexSummary {
                    tags: vec!["codex".into(), "auto-memory".into(), sub.into()],
                },
            });
        }

        push_file(DiscoveredMemoryFile {
            path: codex_dir.join("AGENTS.md"),
            source: MemorySource::ImportCodex,
            source_agent: AgentKind::Codex,
            source_kind: "codex_rules",
            is_rollout_summary: false,
            pinned_default: true,
            parser: DiscoveredFileParser::FixedGlobalRule {
                title: "Codex 全局指令 (AGENTS.md)".into(),
                tags: vec!["global-rules".into(), "codex".into()],
            },
        });

        if include_rollouts {
            for sub in ["memories_v2", "memories"] {
                let dir = codex_dir.join(sub);
                if !dir.is_dir() {
                    continue;
                }
                let mut sub_files = Vec::new();
                collect_markdown_files(&dir, 0, 3, &mut sub_files);
                sub_files.sort();
                for fp in sub_files {
                    let rel = fp.strip_prefix(&dir).unwrap_or(&fp);
                    let rel_s = rel.to_string_lossy();
                    if rel_s == "memory_summary.md" || is_codex_internal_scratch(&rel_s) {
                        continue;
                    }
                    if rel_s.starts_with("rollout_summaries/") {
                        push_file(DiscoveredMemoryFile {
                            path: fp,
                            source: MemorySource::ImportCodex,
                            source_agent: AgentKind::Codex,
                            source_kind: "codex_rollout",
                            is_rollout_summary: true,
                            pinned_default: false,
                            parser: DiscoveredFileParser::CodexRollout,
                        });
                    } else if rel_s == "MEMORY.md" {
                        push_file(DiscoveredMemoryFile {
                            path: fp,
                            source: MemorySource::ImportCodex,
                            source_agent: AgentKind::Codex,
                            source_kind: "codex_rollout",
                            is_rollout_summary: true,
                            pinned_default: false,
                            parser: DiscoveredFileParser::CodexTaskCatalog,
                        });
                    }
                }
            }
        }
    }

    // 3. AGY / Antigravity:
    //    - ~/.gemini/{AGENTS,GEMINI}.md & ~/.gemini/config/{AGENTS,GEMINI}.md
    //    - ~/.gemini/config/rules/*.md (excludes ~/.gemini/config/plugins/)
    //    - ~/.gemini/antigravity-cli/knowledge/**/*.md & ~/.gemini/antigravity/knowledge/**/*.md
    //    - <local_workspace>/.agents/{AGENTS.md,GEMINI.md,rules/*.md}
    let gemini_dir = home.join(".gemini");
    if gemini_dir.is_dir() {
        scanned_roots.push(gemini_dir.display().to_string());
        for (rel, label) in [
            ("AGENTS.md", "AGY 全局指令 (AGENTS.md)"),
            ("GEMINI.md", "AGY 全局指令 (GEMINI.md)"),
            ("config/AGENTS.md", "AGY 全局配置规则 (config/AGENTS.md)"),
            ("config/GEMINI.md", "AGY 全局配置规则 (config/GEMINI.md)"),
        ] {
            push_file(DiscoveredMemoryFile {
                path: gemini_dir.join(rel),
                source: MemorySource::ImportAgy,
                source_agent: AgentKind::Agy,
                source_kind: "agy_rules",
                is_rollout_summary: false,
                pinned_default: true,
                parser: DiscoveredFileParser::FixedGlobalRule {
                    title: label.into(),
                    tags: vec!["global-rules".into(), "agy".into()],
                },
            });
        }

        let cfg_rules_dir = gemini_dir.join("config").join("rules");
        if cfg_rules_dir.is_dir() {
            let mut rfiles = Vec::new();
            collect_markdown_files(&cfg_rules_dir, 0, 2, &mut rfiles);
            rfiles.sort();
            for fp in rfiles {
                push_file(DiscoveredMemoryFile {
                    path: fp,
                    source: MemorySource::ImportAgy,
                    source_agent: AgentKind::Agy,
                    source_kind: "agy_rules",
                    is_rollout_summary: false,
                    pinned_default: false,
                    parser: DiscoveredFileParser::AgyRuleOrKnowledge {
                        scope: MemoryScope::Global,
                        project: None,
                        tags: vec!["agy".into(), "rule".into()],
                    },
                });
            }
        }

        for knowledge_dir in [
            gemini_dir.join("antigravity-cli").join("knowledge"),
            gemini_dir.join("antigravity").join("knowledge"),
        ] {
            if !knowledge_dir.is_dir() {
                continue;
            }
            let mut kfiles = Vec::new();
            collect_markdown_files(&knowledge_dir, 0, 4, &mut kfiles);
            kfiles.sort();
            for fp in kfiles {
                push_file(DiscoveredMemoryFile {
                    path: fp,
                    source: MemorySource::ImportAgy,
                    source_agent: AgentKind::Agy,
                    source_kind: "agy_knowledge",
                    is_rollout_summary: false,
                    pinned_default: false,
                    parser: DiscoveredFileParser::AgyRuleOrKnowledge {
                        scope: MemoryScope::Note,
                        project: None,
                        tags: vec!["agy".into(), "knowledge".into()],
                    },
                });
            }
        }
    }

    for repo in collect_local_workspace_roots(home, extra_workspace_roots) {
        let proj = infer_project_from_cwd_path(home, &repo.to_string_lossy());
        for agent_dir_name in [".agents", ".agent"] {
            let adir = repo.join(agent_dir_name);
            if !adir.is_dir() {
                continue;
            }
            for top_rule in ["AGENTS.md", "GEMINI.md"] {
                let fp = adir.join(top_rule);
                if fp.is_file() {
                    push_file(DiscoveredMemoryFile {
                        path: fp,
                        source: MemorySource::ImportAgy,
                        source_agent: AgentKind::Agy,
                        source_kind: "agy_project_rule",
                        is_rollout_summary: false,
                        pinned_default: false,
                        parser: DiscoveredFileParser::AgyRuleOrKnowledge {
                            scope: if proj.is_some() {
                                MemoryScope::Project
                            } else {
                                MemoryScope::Note
                            },
                            project: proj.clone(),
                            tags: vec!["agy".into(), "project-rule".into()],
                        },
                    });
                }
            }
            let rules_sub = adir.join("rules");
            if rules_sub.is_dir() {
                let mut pfiles = Vec::new();
                collect_markdown_files(&rules_sub, 0, 2, &mut pfiles);
                pfiles.sort();
                for fp in pfiles {
                    push_file(DiscoveredMemoryFile {
                        path: fp,
                        source: MemorySource::ImportAgy,
                        source_agent: AgentKind::Agy,
                        source_kind: "agy_project_rule",
                        is_rollout_summary: false,
                        pinned_default: false,
                        parser: DiscoveredFileParser::AgyRuleOrKnowledge {
                            scope: if proj.is_some() {
                                MemoryScope::Project
                            } else {
                                MemoryScope::Note
                            },
                            project: proj.clone(),
                            tags: vec!["agy".into(), "project-rule".into()],
                        },
                    });
                }
            }
        }
    }

    (scanned_roots, files_out)
}

fn parse_discovered_memory_file(
    home: &Path,
    spec: &DiscoveredMemoryFile,
    raw: &str,
) -> Option<ParsedMemoryCandidateData> {
    match &spec.parser {
        DiscoveredFileParser::ClaudeTopic {
            inferred_project,
            skip_if_pure_index,
        } => {
            if *skip_if_pure_index && is_pure_claude_index_memory_md(raw) {
                return None;
            }
            let parsed = parse_frontmatter_and_body(raw);
            if parsed.body.is_empty() {
                return None;
            }
            let scope = match parsed.kind.as_deref() {
                Some("user") | Some("feedback") | Some("global") if inferred_project.is_none() => {
                    MemoryScope::Global
                }
                Some("project") | Some("reference") if inferred_project.is_some() => {
                    MemoryScope::Project
                }
                _ if inferred_project.is_some() => MemoryScope::Project,
                _ => MemoryScope::Global,
            };
            let title = parsed
                .name
                .or(parsed.description)
                .unwrap_or_else(|| extract_heading_or_fallback(&parsed.body, &spec.path));
            let mut tags = vec!["claude".to_string(), "auto-memory".to_string()];
            if let Some(kind) = parsed.kind {
                tags.push(kind);
            }
            Some(ParsedMemoryCandidateData {
                scope,
                project: if scope == MemoryScope::Global {
                    None
                } else {
                    inferred_project.clone()
                },
                title,
                content: parsed.body,
                tags,
            })
        }
        DiscoveredFileParser::FixedGlobalRule { title, tags } => {
            let parsed = parse_frontmatter_and_body(raw);
            if parsed.body.is_empty() {
                return None;
            }
            Some(ParsedMemoryCandidateData {
                scope: MemoryScope::Global,
                project: None,
                title: title.clone(),
                content: parsed.body,
                tags: tags.clone(),
            })
        }
        DiscoveredFileParser::CodexSummary { tags } => {
            let parsed = parse_frontmatter_and_body(raw);
            let clean_body = parsed
                .body
                .strip_prefix("v1\n")
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(&parsed.body)
                .to_string();
            if clean_body.is_empty() {
                return None;
            }
            Some(ParsedMemoryCandidateData {
                scope: MemoryScope::Global,
                project: None,
                title: "Codex 自动归纳记忆摘要 (memory_summary.md)".into(),
                content: clean_body,
                tags: tags.clone(),
            })
        }
        DiscoveredFileParser::CodexRollout => {
            let (scope, project, title, body, tags) =
                parse_codex_rollout_summary(home, &spec.path, raw);
            if body.trim().is_empty() {
                return None;
            }
            Some(ParsedMemoryCandidateData {
                scope,
                project,
                title,
                content: body,
                tags,
            })
        }
        DiscoveredFileParser::CodexTaskCatalog => {
            let parsed = parse_frontmatter_and_body(raw);
            if parsed.body.is_empty() {
                return None;
            }
            Some(ParsedMemoryCandidateData {
                scope: MemoryScope::Note,
                project: None,
                title: "Codex 任务归档索引 (MEMORY.md)".into(),
                content: parsed.body,
                tags: vec!["codex".into(), "rollout-summary".into()],
            })
        }
        DiscoveredFileParser::AgyRuleOrKnowledge {
            scope,
            project,
            tags,
        } => {
            let parsed = parse_frontmatter_and_body(raw);
            if parsed.body.is_empty() {
                return None;
            }
            let title = parsed
                .name
                .or(parsed.description)
                .unwrap_or_else(|| extract_heading_or_fallback(&parsed.body, &spec.path));
            Some(ParsedMemoryCandidateData {
                scope: *scope,
                project: if *scope == MemoryScope::Global {
                    None
                } else {
                    project.clone()
                },
                title,
                content: parsed.body,
                tags: tags.clone(),
            })
        }
    }
}

/// Incremental read-only sync of local core memories (`!is_rollout_summary`) into `starfane.db`.
pub(crate) fn sync_native_core_memories_in(
    home: &Path,
    extra_workspace_roots: &[PathBuf],
    db: &SqliteDb,
    synced_ms: u64,
) -> io::Result<MemorySyncResult> {
    let lookup = db.memory_source_index()?;
    let (_, specs) = discover_native_memory_files(home, extra_workspace_roots, false);
    let mut res = MemorySyncResult {
        synced_ms,
        ..Default::default()
    };
    let mut seen_hashes_this_pass = HashSet::<String>::new();

    for spec in specs {
        if spec.is_rollout_summary {
            continue;
        }
        let source_path = spec.path.display().to_string();
        if lookup.tombstones.contains(&source_path) {
            res.watched_candidates += 1;
            res.skipped_tombstoned += 1;
            continue;
        }
        let existing = lookup.by_path.get(&source_path);
        if let Some(ent) = existing {
            if ent.archived {
                res.watched_candidates += 1;
                res.skipped_tombstoned += 1;
                continue;
            }
            if ent.sync_locked {
                res.watched_candidates += 1;
                res.skipped_locked += 1;
                continue;
            }
        }

        let file_mtime_ms = mtime_ms_of(&spec.path);
        if let Some(ent) = existing {
            if file_mtime_ms > 0 && ent.source_mtime_ms == file_mtime_ms {
                res.watched_candidates += 1;
                res.unchanged += 1;
                continue;
            }
        }

        let Some(raw) = read_text_file_safe(&spec.path) else {
            continue;
        };
        let Some(parsed) = parse_discovered_memory_file(home, &spec, &raw) else {
            continue;
        };
        res.watched_candidates += 1;

        let content_hash = compute_memory_content_hash(&parsed.content);
        if !seen_hashes_this_pass.insert(content_hash.clone()) {
            res.unchanged += 1;
            continue;
        }

        if let Some(ent) = existing {
            if ent.source_hash.as_deref() == Some(content_hash.as_str()) {
                if file_mtime_ms > 0 && ent.source_mtime_ms != file_mtime_ms {
                    let _ = db.memory_touch_source_mtime(&ent.id, file_mtime_ms);
                }
                res.unchanged += 1;
                continue;
            }
        }

        let effective_ts = if file_mtime_ms > 0 {
            file_mtime_ms
        } else {
            synced_ms
        };
        let was_existing = existing.is_some();
        match db.memory_save_or_upsert(&MemorySaveParams {
            scope: parsed.scope,
            project: parsed.project,
            title: truncate_chars(parsed.title.trim(), 160),
            content: parsed.content,
            tags: parsed.tags,
            source: spec.source,
            source_agent: Some(spec.source_agent),
            source_host: Some("local".into()),
            source_path: Some(source_path),
            source_mtime_ms: file_mtime_ms,
            created_ms: Some(effective_ts),
            pinned: spec.pinned_default,
            now_ms: effective_ts,
            upsert_by_title: false,
            overwrite_same_path: true,
            respect_lock_and_archive: true,
            clear_tombstone: false,
        }) {
            Ok((rec, dedup)) => {
                if rec.archived {
                    res.skipped_tombstoned += 1;
                } else if rec.sync_locked {
                    res.skipped_locked += 1;
                } else if dedup {
                    res.unchanged += 1;
                } else if was_existing {
                    res.updated += 1;
                } else {
                    res.inserted += 1;
                }
            }
            Err(_) => {
                res.skipped_tombstoned += 1;
            }
        }
    }

    res.active_total = db.memory_stats().map(|s| s.active).unwrap_or(0);
    Ok(res)
}

fn classify_remote_memory_spec(
    remote_home: &Path,
    file_path: &Path,
    has_claude_siblings: bool,
) -> Option<DiscoveredMemoryFile> {
    let rel = file_path.strip_prefix(remote_home).ok()?;
    let rel_s = rel.to_string_lossy().replace('\\', "/");
    if rel_s == ".claude/CLAUDE.md" {
        return Some(DiscoveredMemoryFile {
            path: file_path.to_path_buf(),
            source: MemorySource::ImportClaude,
            source_agent: AgentKind::Claude,
            source_kind: "claude_rules",
            is_rollout_summary: false,
            pinned_default: true,
            parser: DiscoveredFileParser::FixedGlobalRule {
                title: "Claude 全局指令 (CLAUDE.md)".into(),
                tags: vec!["global-rules".into(), "claude".into()],
            },
        });
    }
    if let Some(rest) = rel_s.strip_prefix(".claude/projects/") {
        if let Some((slug, tail)) = rest.split_once("/memory/") {
            if !tail.contains('/') && tail.ends_with(".md") {
                let inferred_proj = infer_project_from_claude_slug(remote_home, slug);
                return Some(DiscoveredMemoryFile {
                    path: file_path.to_path_buf(),
                    source: MemorySource::ImportClaude,
                    source_agent: AgentKind::Claude,
                    source_kind: "claude_memory",
                    is_rollout_summary: false,
                    pinned_default: false,
                    parser: DiscoveredFileParser::ClaudeTopic {
                        inferred_project: inferred_proj,
                        skip_if_pure_index: tail == "MEMORY.md" && has_claude_siblings,
                    },
                });
            }
        }
    }
    if rel_s == ".codex/AGENTS.md" {
        return Some(DiscoveredMemoryFile {
            path: file_path.to_path_buf(),
            source: MemorySource::ImportCodex,
            source_agent: AgentKind::Codex,
            source_kind: "codex_rules",
            is_rollout_summary: false,
            pinned_default: true,
            parser: DiscoveredFileParser::FixedGlobalRule {
                title: "Codex 全局指令 (AGENTS.md)".into(),
                tags: vec!["global-rules".into(), "codex".into()],
            },
        });
    }
    if rel_s == ".codex/memories/memory_summary.md"
        || rel_s == ".codex/memories_v2/memory_summary.md"
    {
        let sub = if rel_s.contains("memories_v2") {
            "memories_v2"
        } else {
            "memories"
        };
        return Some(DiscoveredMemoryFile {
            path: file_path.to_path_buf(),
            source: MemorySource::ImportCodex,
            source_agent: AgentKind::Codex,
            source_kind: "codex_summary",
            is_rollout_summary: false,
            pinned_default: false,
            parser: DiscoveredFileParser::CodexSummary {
                tags: vec!["codex".into(), "auto-memory".into(), sub.into()],
            },
        });
    }
    for (gem_rel, label) in [
        (".gemini/AGENTS.md", "AGY 全局指令 (AGENTS.md)"),
        (".gemini/GEMINI.md", "AGY 全局指令 (GEMINI.md)"),
        (
            ".gemini/config/AGENTS.md",
            "AGY 全局配置规则 (config/AGENTS.md)",
        ),
        (
            ".gemini/config/GEMINI.md",
            "AGY 全局配置规则 (config/GEMINI.md)",
        ),
    ] {
        if rel_s == gem_rel {
            return Some(DiscoveredMemoryFile {
                path: file_path.to_path_buf(),
                source: MemorySource::ImportAgy,
                source_agent: AgentKind::Agy,
                source_kind: "agy_rules",
                is_rollout_summary: false,
                pinned_default: true,
                parser: DiscoveredFileParser::FixedGlobalRule {
                    title: label.into(),
                    tags: vec!["global-rules".into(), "agy".into()],
                },
            });
        }
    }
    if rel_s.starts_with(".gemini/config/rules/") && rel_s.ends_with(".md") {
        return Some(DiscoveredMemoryFile {
            path: file_path.to_path_buf(),
            source: MemorySource::ImportAgy,
            source_agent: AgentKind::Agy,
            source_kind: "agy_rules",
            is_rollout_summary: false,
            pinned_default: false,
            parser: DiscoveredFileParser::AgyRuleOrKnowledge {
                scope: MemoryScope::Global,
                project: None,
                tags: vec!["agy".into(), "rule".into()],
            },
        });
    }
    if (rel_s.starts_with(".gemini/antigravity-cli/knowledge/")
        || rel_s.starts_with(".gemini/antigravity/knowledge/"))
        && rel_s.ends_with(".md")
    {
        return Some(DiscoveredMemoryFile {
            path: file_path.to_path_buf(),
            source: MemorySource::ImportAgy,
            source_agent: AgentKind::Agy,
            source_kind: "agy_knowledge",
            is_rollout_summary: false,
            pinned_default: false,
            parser: DiscoveredFileParser::AgyRuleOrKnowledge {
                scope: MemoryScope::Note,
                project: None,
                tags: vec!["agy".into(), "knowledge".into()],
            },
        });
    }
    None
}

pub(crate) fn sync_remote_native_memories_in(
    host_id: &str,
    remote_home: &Path,
    blobs: &[RemoteMemoryFileBlob],
    db: &SqliteDb,
    synced_ms: u64,
) -> io::Result<MemorySyncResult> {
    let lookup = db.memory_source_index()?;
    let mut res = MemorySyncResult {
        synced_ms,
        ..Default::default()
    };
    let mut seen_hashes = HashSet::<String>::new();

    // Detect Claude project memory dirs that contain non-index topic files.
    let mut claude_dirs_with_siblings = HashSet::<PathBuf>::new();
    for b in blobs {
        let p = Path::new(&b.path);
        if p.file_name().and_then(|n| n.to_str()) != Some("MEMORY.md") {
            if let Some(parent) = p.parent() {
                claude_dirs_with_siblings.insert(parent.to_path_buf());
            }
        }
    }

    for blob in blobs {
        if blob.content.trim().is_empty() || blob.content.len() > MAX_IMPORT_FILE_BYTES as usize {
            continue;
        }
        let fp = Path::new(&blob.path);
        let has_sib = fp
            .parent()
            .is_some_and(|d| claude_dirs_with_siblings.contains(d));
        let Some(spec) = classify_remote_memory_spec(remote_home, fp, has_sib) else {
            continue;
        };
        let qualified_path = format!("{host_id}:{}", blob.path);
        if lookup.tombstones.contains(&qualified_path) {
            res.watched_candidates += 1;
            res.skipped_tombstoned += 1;
            continue;
        }
        let existing = lookup.by_path.get(&qualified_path);
        if let Some(ent) = existing {
            if ent.archived {
                res.watched_candidates += 1;
                res.skipped_tombstoned += 1;
                continue;
            }
            if ent.sync_locked {
                res.watched_candidates += 1;
                res.skipped_locked += 1;
                continue;
            }
            if blob.mtime_ms > 0 && ent.source_mtime_ms == blob.mtime_ms {
                res.watched_candidates += 1;
                res.unchanged += 1;
                continue;
            }
        }
        let Some(parsed) = parse_discovered_memory_file(remote_home, &spec, &blob.content) else {
            continue;
        };
        res.watched_candidates += 1;
        let content_hash = compute_memory_content_hash(&parsed.content);
        if !seen_hashes.insert(content_hash.clone()) {
            res.unchanged += 1;
            continue;
        }
        if let Some(ent) = existing {
            if ent.source_hash.as_deref() == Some(content_hash.as_str()) {
                if blob.mtime_ms > 0 && ent.source_mtime_ms != blob.mtime_ms {
                    let _ = db.memory_touch_source_mtime(&ent.id, blob.mtime_ms);
                }
                res.unchanged += 1;
                continue;
            }
        }
        let effective_ts = if blob.mtime_ms > 0 {
            blob.mtime_ms
        } else {
            synced_ms
        };
        let was_existing = existing.is_some();
        match db.memory_save_or_upsert(&MemorySaveParams {
            scope: parsed.scope,
            project: parsed.project,
            title: truncate_chars(parsed.title.trim(), 160),
            content: parsed.content,
            tags: parsed.tags,
            source: spec.source,
            source_agent: Some(spec.source_agent),
            source_host: Some(host_id.to_string()),
            source_path: Some(qualified_path),
            source_mtime_ms: blob.mtime_ms,
            created_ms: Some(effective_ts),
            pinned: spec.pinned_default,
            now_ms: effective_ts,
            upsert_by_title: false,
            overwrite_same_path: true,
            respect_lock_and_archive: true,
            clear_tombstone: false,
        }) {
            Ok((rec, dedup)) => {
                if rec.archived {
                    res.skipped_tombstoned += 1;
                } else if rec.sync_locked {
                    res.skipped_locked += 1;
                } else if dedup {
                    res.unchanged += 1;
                } else if was_existing {
                    res.updated += 1;
                } else {
                    res.inserted += 1;
                }
            }
            Err(_) => {
                res.skipped_tombstoned += 1;
            }
        }
    }
    res.active_total = db.memory_stats().map(|s| s.active).unwrap_or(0);
    Ok(res)
}

/// Scan `~/.claude`, `~/.codex`, and `~/.gemini` purely read-only to produce a deduped import plan.
#[cfg(test)]
pub(crate) fn scan_legacy_memories_in(
    home: &Path,
    lookup: &MemorySourceLookup,
) -> io::Result<MemoryImportScanReport> {
    scan_legacy_memories_with_roots(home, &[], lookup)
}

pub(crate) fn scan_legacy_memories_with_roots(
    home: &Path,
    extra_workspace_roots: &[PathBuf],
    lookup: &MemorySourceLookup,
) -> io::Result<MemoryImportScanReport> {
    let (scanned_roots, specs) = discover_native_memory_files(home, extra_workspace_roots, true);
    let mut candidates = Vec::new();
    let mut seen_hashes = HashSet::<String>::new();

    for spec in specs {
        if candidates.len() >= MAX_IMPORT_SCAN_CANDIDATES {
            break;
        }
        let Some(raw) = read_text_file_safe(&spec.path) else {
            continue;
        };
        let Some(parsed) = parse_discovered_memory_file(home, &spec, &raw) else {
            continue;
        };
        let content_hash = compute_memory_content_hash(&parsed.content);
        if !seen_hashes.insert(content_hash.clone()) {
            continue;
        }
        let source_path = spec.path.display().to_string();
        let in_tombstones = lookup.tombstones.contains(&source_path);
        let (status, existing_id, tombstoned, sync_locked) =
            if let Some(ent) = lookup.by_path.get(&source_path) {
                let tomb = in_tombstones || ent.archived;
                let st = if ent.source_hash.as_deref() == Some(content_hash.as_str()) {
                    MemoryImportStatus::Duplicate
                } else {
                    MemoryImportStatus::Updated
                };
                (st, Some(ent.id.clone()), tomb, ent.sync_locked)
            } else if in_tombstones {
                (MemoryImportStatus::New, None, true, false)
            } else if let Some(id) = lookup.by_hash.get(&content_hash) {
                (
                    MemoryImportStatus::Duplicate,
                    Some(id.clone()),
                    false,
                    false,
                )
            } else {
                (MemoryImportStatus::New, None, false, false)
            };

        candidates.push(MemoryImportCandidate {
            candidate_id: candidate_id_for(spec.source, &source_path),
            source: spec.source,
            source_agent: spec.source_agent,
            source_host: Some("local".into()),
            source_kind: spec.source_kind.into(),
            is_rollout_summary: spec.is_rollout_summary,
            scope: parsed.scope,
            project: parsed.project,
            title: truncate_chars(parsed.title.trim(), 160),
            preview: make_preview(&parsed.content),
            content: parsed.content,
            tags: normalize_memory_tags(&parsed.tags),
            source_path,
            source_hash: content_hash,
            updated_ms: mtime_ms_of(&spec.path),
            status,
            tombstoned,
            sync_locked,
            existing_id,
        });
    }

    // Sort core non-rollout items and new items toward the top for pleasant review.
    candidates.sort_by(|a, b| {
        let status_rank = |s: MemoryImportStatus| match s {
            MemoryImportStatus::New => 0u8,
            MemoryImportStatus::Updated => 1u8,
            MemoryImportStatus::Duplicate => 2u8,
        };
        status_rank(a.status)
            .cmp(&status_rank(b.status))
            .then_with(|| a.tombstoned.cmp(&b.tombstoned))
            .then_with(|| a.is_rollout_summary.cmp(&b.is_rollout_summary))
            .then_with(|| b.updated_ms.cmp(&a.updated_ms))
            .then_with(|| a.title.cmp(&b.title))
    });

    let mut counts = MemoryImportScanCounts {
        total: candidates.len(),
        ..Default::default()
    };
    for c in &candidates {
        match c.status {
            MemoryImportStatus::New => counts.new_count += 1,
            MemoryImportStatus::Duplicate => counts.duplicate_count += 1,
            MemoryImportStatus::Updated => counts.updated_count += 1,
        }
        match c.source_agent {
            AgentKind::Claude => counts.claude_count += 1,
            AgentKind::Codex => counts.codex_count += 1,
            AgentKind::Agy => counts.agy_count += 1,
            AgentKind::Shell => {}
        }
    }

    Ok(MemoryImportScanReport {
        scanned_roots,
        counts,
        candidates,
    })
}

fn collect_markdown_files(dir: &Path, depth: usize, max_depth: usize, out: &mut Vec<PathBuf>) {
    if depth > max_depth {
        return;
    }
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    for ent in rd.flatten() {
        let p = ent.path();
        let name = ent.file_name();
        let name_s = name.to_string_lossy();
        if name_s.starts_with('.')
            || name_s == ".codex-baseline"
            || name_s == ".git"
            || name_s.ends_with(".lock")
        {
            continue;
        }
        let Ok(ft) = ent.file_type() else {
            continue;
        };
        if ft.is_dir() {
            collect_markdown_files(&p, depth + 1, max_depth, out);
        } else if ft.is_file() {
            let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("");
            if ext.eq_ignore_ascii_case("md") || ext.eq_ignore_ascii_case("txt") {
                out.push(p);
            }
        }
    }
}

fn parse_codex_rollout_summary(
    home: &Path,
    path: &Path,
    raw: &str,
) -> (MemoryScope, Option<String>, String, String, Vec<String>) {
    let normalized = raw.replace("\r\n", "\n");
    let mut cwd_val: Option<String> = None;
    let mut body_lines: Vec<&str> = Vec::new();
    let mut in_header = true;
    for line in normalized.lines() {
        let t = line.trim();
        if in_header {
            if t.is_empty() {
                in_header = false;
                continue;
            }
            if let Some((k, v)) = t.split_once(':') {
                let key = k.trim();
                if matches!(key, "thread_id" | "updated_at" | "rollout_path" | "cwd") {
                    if key == "cwd" {
                        cwd_val = Some(v.trim().to_string());
                    }
                    continue;
                }
            }
            in_header = false;
        }
        body_lines.push(line);
    }
    let body = body_lines.join("\n").trim().to_string();
    let body = if body.is_empty() {
        normalized.trim().to_string()
    } else {
        body
    };
    let project = cwd_val
        .as_deref()
        .and_then(|c| infer_project_from_cwd_path(home, c));
    let title = extract_heading_or_fallback(&body, path);
    let scope = if project.is_some() {
        MemoryScope::Project
    } else {
        MemoryScope::Note
    };
    (
        scope,
        project,
        title,
        body,
        vec!["codex".into(), "rollout-summary".into()],
    )
}

fn format_memories_markdown(items: &[MemoryRecord]) -> String {
    let mut out = String::from(
        "# Starfane Unified Memories\n\n> Exported from `<state_dir>/starfane.db` (read-only snapshot)\n\n",
    );
    if items.is_empty() {
        out.push_str("_No memories stored yet._\n");
        return out;
    }
    for m in items {
        let proj = m.project.as_deref().unwrap_or("-");
        let tags = if m.tags.is_empty() {
            "-".to_string()
        } else {
            m.tags.join(", ")
        };
        let pin = if m.pinned { " · pinned" } else { "" };
        out.push_str(&format!(
            "## {}{}\n\n- **id**: `{}` | **scope**: `{}` | **project**: `{}` | **source**: `{}` | **tags**: {}\n\n{}\n\n---\n\n",
            m.title,
            pin,
            m.id,
            m.scope.as_str(),
            proj,
            m.source.as_str(),
            tags,
            m.content.trim()
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_temp_home(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "starfane-mem-import-{tag}-{}",
            starfane_proto::id::new_id("H")
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn scans_claude_codex_agy_read_only_with_slug_and_dedup() {
        let home = mk_temp_home("scan");
        let work_repo = home.join("Work/unit-collect-teleop");
        fs::create_dir_all(&work_repo).unwrap();

        let home_slug = home.to_string_lossy().replace(['/', '.'], "-");
        let claude_mem = home
            .join(".claude/projects")
            .join(format!("{home_slug}-Work-unit-collect-teleop/memory"));
        fs::create_dir_all(&claude_mem).unwrap();
        let claude_rule_body = "---\nname: teleop-layout\ndescription: layout note\ntype: project\n---\n\nAlways sync bags to /data/teleop.\n";
        fs::write(claude_mem.join("teleop-layout.md"), claude_rule_body).unwrap();
        fs::write(
            claude_mem.join("MEMORY.md"),
            "- [Teleop layout](teleop-layout.md) — sync bags\n",
        )
        .unwrap();

        let codex_mem = home.join(".codex/memories");
        fs::create_dir_all(codex_mem.join("extensions/skysight")).unwrap();
        fs::write(
            codex_mem.join("memory_summary.md"),
            "v1\n\n## User Profile\nWorks on robotics.\n",
        )
        .unwrap();
        // Scratch / extension system prompt files MUST be ignored.
        fs::write(codex_mem.join("raw_memories.md"), "huge raw dump").unwrap();
        fs::write(codex_mem.join("phase2_workspace_diff.md"), "diff dump").unwrap();
        fs::write(
            codex_mem.join("extensions/skysight/instructions.md"),
            "# Internal extension prompt",
        )
        .unwrap();

        let codex_roll = home.join(".codex/memories_v2/rollout_summaries");
        fs::create_dir_all(&codex_roll).unwrap();
        fs::write(
            codex_roll.join("r1.md"),
            "thread_id: t1\ncwd: /tmp/unit-collect-teleop\n\n## Fix calibration bug\nCalibrate extrinsics.\n",
        )
        .unwrap();
        // Legacy copy with identical content should be deduped against memories_v2.
        let codex_legacy = home.join(".codex/memories/rollout_summaries");
        fs::create_dir_all(&codex_legacy).unwrap();
        fs::write(
            codex_legacy.join("r1.md"),
            "thread_id: t1\ncwd: /tmp/unit-collect-teleop\n\n## Fix calibration bug\nCalibrate extrinsics.\n",
        )
        .unwrap();

        let agy_know = home.join(".gemini/antigravity-cli/knowledge/tips");
        fs::create_dir_all(&agy_know).unwrap();
        fs::write(
            agy_know.join("remote.md"),
            "# Remote Build Rule\nUse mac-xiling for release deploys.\n",
        )
        .unwrap();
        fs::write(home.join(".gemini/AGENTS.md"), "Keep local target clean.\n").unwrap();
        let proj_agy_rules = work_repo.join(".agents/rules");
        fs::create_dir_all(&proj_agy_rules).unwrap();
        fs::write(
            proj_agy_rules.join("bag-sync.md"),
            "---\ntrigger: always_on\nname: Bag Sync Guard\n---\n\nVerify bag checksums.\n",
        )
        .unwrap();

        let lookup = MemorySourceLookup::default();
        let report = scan_legacy_memories_in(&home, &lookup).unwrap();
        assert_eq!(report.counts.total, 6);
        assert_eq!(report.counts.new_count, 6);
        assert_eq!(report.counts.duplicate_count, 0);

        let claude_cand = report
            .candidates
            .iter()
            .find(|c| c.source_agent == AgentKind::Claude)
            .expect("claude candidate");
        assert_eq!(claude_cand.project.as_deref(), Some("unit-collect-teleop"));
        assert_eq!(claude_cand.scope, MemoryScope::Project);
        assert_eq!(claude_cand.title, "teleop-layout");

        let codex_summary = report
            .candidates
            .iter()
            .find(|c| c.source_kind == "codex_summary")
            .expect("codex summary candidate");
        assert!(!codex_summary.is_rollout_summary);
        assert_eq!(codex_summary.scope, MemoryScope::Global);

        let codex_roll_cand = report
            .candidates
            .iter()
            .find(|c| c.source_kind == "codex_rollout")
            .expect("codex rollout candidate");
        assert!(codex_roll_cand.is_rollout_summary);
        assert_eq!(
            codex_roll_cand.project.as_deref(),
            Some("unit-collect-teleop")
        );

        let agy_proj = report
            .candidates
            .iter()
            .find(|c| c.source_kind == "agy_project_rule")
            .expect("agy project rule");
        assert_eq!(agy_proj.project.as_deref(), Some("unit-collect-teleop"));
        assert_eq!(agy_proj.title, "Bag Sync Guard");

        // Verify pure index MEMORY.md and internal scratch files were skipped cleanly.
        assert!(!report
            .candidates
            .iter()
            .any(|c| c.source_path.ends_with("/MEMORY.md")
                || c.source_path.ends_with("raw_memories.md")
                || c.source_path.ends_with("phase2_workspace_diff.md")
                || c.source_path.ends_with("instructions.md")));
        assert_eq!(
            fs::read_to_string(claude_mem.join("teleop-layout.md")).unwrap(),
            claude_rule_body
        );

        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn incremental_sync_respects_rollout_exclusion_edit_lock_and_tombstones() {
        let home = mk_temp_home("autosync");
        let db = SqliteDb::open(home.join("starfane.db")).unwrap();
        let work_repo = home.join("Work/sparc");
        fs::create_dir_all(&work_repo).unwrap();

        let home_slug = home.to_string_lossy().replace(['/', '.'], "-");
        let claude_mem = home
            .join(".claude/projects")
            .join(format!("{home_slug}-Work-sparc/memory"));
        fs::create_dir_all(&claude_mem).unwrap();
        let claude_fp = claude_mem.join("stage3.md");
        fs::write(
            &claude_fp,
            "---\nname: stage3-rule\ntype: project\n---\n\nInitial Claude memory v1.\n",
        )
        .unwrap();

        let codex_mem = home.join(".codex/memories");
        fs::create_dir_all(codex_mem.join("rollout_summaries")).unwrap();
        let codex_summary_fp = codex_mem.join("memory_summary.md");
        fs::write(&codex_summary_fp, "v1\n\n## User Profile\nSummary v1.\n").unwrap();
        fs::write(
            codex_mem.join("rollout_summaries/r1.md"),
            "thread_id: t1\n\n## Ignored rollout\nShould not auto-sync.\n",
        )
        .unwrap();

        let agy_fp = home.join(".gemini/AGENTS.md");
        fs::create_dir_all(agy_fp.parent().unwrap()).unwrap();
        fs::write(&agy_fp, "Global AGY rule v1.\n").unwrap();

        // 1. Initial sync inserts 3 core files and excludes rollout_summaries.
        let r1 = sync_native_core_memories_in(&home, &[], &db, 10_000).unwrap();
        assert_eq!(r1.inserted, 3);
        assert_eq!(r1.updated, 0);
        assert_eq!(r1.active_total, 3);

        // 2. Second pass with unchanged mtime fast-skips all 3 files.
        let r2 = sync_native_core_memories_in(&home, &[], &db, 11_000).unwrap();
        assert_eq!(r2.inserted, 0);
        assert_eq!(r2.updated, 0);
        assert_eq!(r2.unchanged, 3);

        // 3. Pin Claude memory in Starfane, then simulate Claude auto-updating the file on disk.
        let hits = db
            .memory_search(&MemoryQuery {
                query: Some("Initial".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(hits.len(), 1);
        let claude_id = hits[0].memory.id.clone();
        db.memory_update(
            &claude_id,
            &MemoryUpdateInput {
                pinned: Some(true),
                ..Default::default()
            },
            12_000,
        )
        .unwrap();
        // Force source_mtime_ms=1 so even within the same filesystem second the change is detected.
        db.memory_touch_source_mtime(&claude_id, 1).unwrap();
        fs::write(
            &claude_fp,
            "---\nname: stage3-rule\ntype: project\n---\n\nAuto-updated Claude memory v2.\n",
        )
        .unwrap();
        let r3 = sync_native_core_memories_in(&home, &[], &db, 13_000).unwrap();
        assert_eq!(r3.updated, 1);
        let refreshed = db
            .memory_search(&MemoryQuery {
                query: Some("Auto-updated".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(refreshed.len(), 1);
        assert!(
            refreshed[0].memory.pinned,
            "pinned flag must survive disk update"
        );
        assert!(!refreshed[0].memory.sync_locked);

        // 4. Editing body in Starfane locks the record against future disk overwrites; unlocking restores sync.
        let edited = db
            .memory_update(
                &claude_id,
                &MemoryUpdateInput {
                    content: Some("User curated override in Web UI.".into()),
                    ..Default::default()
                },
                14_000,
            )
            .unwrap()
            .unwrap();
        assert!(edited.sync_locked);
        db.memory_touch_source_mtime(&claude_id, 1).unwrap();
        fs::write(
            &claude_fp,
            "---\nname: stage3-rule\ntype: project\n---\n\nClaude disk v3 should not overwrite.\n",
        )
        .unwrap();
        let r4 = sync_native_core_memories_in(&home, &[], &db, 15_000).unwrap();
        assert_eq!(r4.updated, 0);
        assert_eq!(r4.skipped_locked, 1);

        // Unlock -> next sync picks up disk v3.
        db.memory_update(
            &claude_id,
            &MemoryUpdateInput {
                sync_locked: Some(false),
                ..Default::default()
            },
            16_000,
        )
        .unwrap();
        let r5 = sync_native_core_memories_in(&home, &[], &db, 17_000).unwrap();
        assert_eq!(r5.updated, 1);

        // 5. Soft-archive & hard-delete both prevent resurrection on subsequent sync passes.
        let codex_id = db
            .memory_search(&MemoryQuery {
                source: Some(MemorySource::ImportCodex),
                ..Default::default()
            })
            .unwrap()[0]
            .memory
            .id
            .clone();
        db.memory_forget(&codex_id, false, 18_000).unwrap();
        fs::write(&codex_summary_fp, "v1\n\n## User Profile\nSummary v2.\n").unwrap();
        db.memory_touch_source_mtime(&codex_id, 1).unwrap();

        let agy_id = db
            .memory_search(&MemoryQuery {
                source: Some(MemorySource::ImportAgy),
                ..Default::default()
            })
            .unwrap()[0]
            .memory
            .id
            .clone();
        db.memory_forget(&agy_id, true, 18_500).unwrap();
        fs::write(&agy_fp, "Global AGY rule v2.\n").unwrap();

        let r6 = sync_native_core_memories_in(&home, &[], &db, 19_000).unwrap();
        assert_eq!(r6.inserted, 0);
        assert_eq!(r6.updated, 0);
        assert_eq!(r6.skipped_tombstoned, 2);
        assert_eq!(r6.active_total, 1);

        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn remote_memory_sync_attributes_host_and_filters_by_host() {
        let dir = std::env::temp_dir().join(format!("sf-rem-mem-{}", now_ms()));
        fs::create_dir_all(&dir).unwrap();
        let db = SqliteDb::open(dir.join("starfane.db")).unwrap();

        let blobs = vec![
            RemoteMemoryFileBlob {
                path: "/Users/xiling/.claude/CLAUDE.md".into(),
                mtime_ms: 5_000,
                content: "# Remote Claude Rule\nAlways run tests on mac-xiling.\n".into(),
            },
            RemoteMemoryFileBlob {
                path: "/Users/xiling/.codex/memories_v2/memory_summary.md".into(),
                mtime_ms: 6_000,
                content: "v1\n\n## Summary\nRemote Codex memory on xiling.\n".into(),
            },
        ];

        let r1 = sync_remote_native_memories_in(
            "mac-xiling",
            Path::new("/Users/xiling"),
            &blobs,
            &db,
            10_000,
        )
        .unwrap();
        assert_eq!(r1.inserted, 2);
        assert_eq!(r1.active_total, 2);

        // Save a shared manual memory (`source_host = None`) and a local memory (`source_host = "local"`).
        db.memory_save_or_upsert(&MemorySaveParams {
            scope: MemoryScope::Global,
            project: None,
            title: "Shared team convention".into(),
            content: "Shared across all machines.".into(),
            tags: vec!["team".into()],
            source: MemorySource::Manual,
            source_agent: None,
            source_host: None,
            source_path: None,
            source_mtime_ms: 0,
            created_ms: None,
            pinned: false,
            now_ms: 11_000,
            upsert_by_title: false,
            overwrite_same_path: false,
            respect_lock_and_archive: false,
            clear_tombstone: false,
        })
        .unwrap();

        let stats = db.memory_stats().unwrap();
        assert_eq!(stats.by_host.get("mac-xiling"), Some(&2));
        assert_eq!(stats.by_host.get("shared"), Some(&1));

        let xiling_hits = db
            .memory_search(&MemoryQuery {
                host: Some("mac-xiling".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(xiling_hits.len(), 2);
        assert!(xiling_hits
            .iter()
            .all(|h| h.memory.source_host.as_deref() == Some("mac-xiling")));

        let shared_hits = db
            .memory_search(&MemoryQuery {
                host: Some("shared".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(shared_hits.len(), 1);
        assert_eq!(shared_hits[0].memory.source_host, None);

        let _ = fs::remove_dir_all(&dir);
    }
}
