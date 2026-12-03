//! Cross-agent unified memory service (`Claude Code` / `Codex` / `AGY`) backed by
//! `<state_dir>/starfane.db` (`memories` + CJK-aware `memories_fts` FTS5).
//!
//! Legacy importers strictly read `~/.claude`, `~/.codex`, and `~/.gemini` and NEVER
//! modify or delete source files on disk.

use crate::core::{lock, Core};
use crate::db::{
    compute_memory_content_hash, normalize_memory_tags, MemorySaveParams, MemorySourceLookup,
};
use starfane_proto::{
    id::now_ms, AgentKind, ApiError, ErrorCode, MemoryCreateInput, MemoryImportApplyResult,
    MemoryImportCandidate, MemoryImportScanCounts, MemoryImportScanReport, MemoryImportStatus,
    MemoryQuery, MemoryRecord, MemoryScope, MemorySearchHit, MemorySource, MemoryStats,
    MemoryUpdateInput, SessionId,
};
use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

const MAX_IMPORT_FILE_BYTES: u64 = 512 * 1024;
const MAX_IMPORT_SCAN_CANDIDATES: usize = 600;
const MCP_SEARCH_TOUCH_CAP: usize = 25;

impl Core {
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
        db.memory_save_or_upsert(&MemorySaveParams {
            scope,
            project,
            title,
            content,
            tags: input.tags,
            source: input.source.unwrap_or(MemorySource::Manual),
            source_agent: inferred_agent,
            source_path: input.source_path,
            pinned: input.pinned,
            now_ms: now_ms(),
            upsert_by_title,
            overwrite_same_path: false,
        })
        .map_err(|e| ApiError::internal(format!("save_memory: {e}")))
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
        let db = self
            .inner
            .store
            .db()
            .map_err(|e| ApiError::internal(e.to_string()))?;
        db.memory_update(clean_id, &patch, now_ms())
            .map_err(|e| ApiError::internal(format!("update_memory: {e}")))?
            .ok_or_else(|| ApiError::not_found(format!("memory not found: {clean_id}")))
    }

    /// Soft-archive or hard-delete a memory record by id.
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

    /// Strictly read-only scan of `~/.claude`, `~/.codex`, and `~/.gemini` legacy memory files.
    pub(crate) fn scan_legacy_memories(&self) -> Result<MemoryImportScanReport, ApiError> {
        let home = current_home_dir().ok_or_else(|| {
            ApiError::new(
                ErrorCode::Unavailable,
                "cannot resolve HOME directory for scan",
            )
        })?;
        let db = self
            .inner
            .store
            .db()
            .map_err(|e| ApiError::internal(e.to_string()))?;
        let lookup = db
            .memory_source_index()
            .map_err(|e| ApiError::internal(format!("memory_source_index: {e}")))?;
        scan_legacy_memories_in(&home, &lookup)
            .map_err(|e| ApiError::internal(format!("scan_legacy_memories: {e}")))
    }

    /// Import user-selected legacy candidates from a fresh read-only scan into `starfane.db`.
    /// Never modifies or removes source files on disk.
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
        let db = self
            .inner
            .store
            .db()
            .map_err(|e| ApiError::internal(e.to_string()))?;
        let lookup = db
            .memory_source_index()
            .map_err(|e| ApiError::internal(format!("memory_source_index: {e}")))?;
        let report = scan_legacy_memories_in(&home, &lookup)
            .map_err(|e| ApiError::internal(format!("rescan before import: {e}")))?;

        let mut res = MemoryImportApplyResult::default();
        let ts = now_ms();
        for cand in report.candidates {
            if !selected.contains(cand.candidate_id.as_str()) {
                res.skipped_unselected += 1;
                continue;
            }
            if cand.status == MemoryImportStatus::Duplicate {
                res.skipped_duplicate += 1;
                continue;
            }
            if cand.status == MemoryImportStatus::Updated && !overwrite_updated {
                res.skipped_unselected += 1;
                continue;
            }

            let was_updated = cand.status == MemoryImportStatus::Updated;
            let (rec, dedup) = db
                .memory_save_or_upsert(&MemorySaveParams {
                    scope: cand.scope,
                    project: cand.project.clone(),
                    title: cand.title.clone(),
                    content: cand.content.clone(),
                    tags: cand.tags.clone(),
                    source: cand.source,
                    source_agent: Some(cand.source_agent),
                    source_path: Some(cand.source_path.clone()),
                    pinned: cand.source_kind.ends_with("_rules"),
                    now_ms: ts,
                    upsert_by_title: false,
                    overwrite_same_path: overwrite_updated,
                })
                .map_err(|e| ApiError::internal(format!("import candidate {}: {e}", cand.title)))?;

            if dedup {
                res.skipped_duplicate += 1;
            } else if was_updated {
                res.updated += 1;
                res.records.push(rec);
            } else {
                res.inserted += 1;
                res.records.push(rec);
            }
        }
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

/// Scan `~/.claude`, `~/.codex`, and `~/.gemini` purely read-only to produce a deduped import plan.
pub(crate) fn scan_legacy_memories_in(
    home: &Path,
    lookup: &MemorySourceLookup,
) -> io::Result<MemoryImportScanReport> {
    let mut scanned_roots = Vec::new();
    let mut candidates = Vec::new();
    let mut seen_canon_paths = HashSet::<PathBuf>::new();
    let mut seen_hashes = HashSet::<String>::new();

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
                    if candidates.len() >= MAX_IMPORT_SCAN_CANDIDATES {
                        break;
                    }
                    let fname = fp.file_name().and_then(|s| s.to_str()).unwrap_or("");
                    let Some(raw) = read_text_file_safe(&fp) else {
                        continue;
                    };
                    if fname == "MEMORY.md" && has_siblings && is_pure_claude_index_memory_md(&raw)
                    {
                        continue;
                    }
                    let parsed = parse_frontmatter_and_body(&raw);
                    if parsed.body.is_empty() {
                        continue;
                    }
                    let scope = match parsed.kind.as_deref() {
                        Some("user") | Some("feedback") | Some("global")
                            if inferred_proj.is_none() =>
                        {
                            MemoryScope::Global
                        }
                        Some("project") | Some("reference") if inferred_proj.is_some() => {
                            MemoryScope::Project
                        }
                        _ if inferred_proj.is_some() => MemoryScope::Project,
                        _ => MemoryScope::Global,
                    };
                    let title = parsed
                        .name
                        .clone()
                        .or(parsed.description.clone())
                        .unwrap_or_else(|| extract_heading_or_fallback(&parsed.body, &fp));
                    let mut tags = vec!["claude".to_string()];
                    if let Some(ref kind) = parsed.kind {
                        tags.push(kind.clone());
                    }
                    push_candidate(
                        &fp,
                        MemorySource::ImportClaude,
                        AgentKind::Claude,
                        "claude_memory",
                        false,
                        scope,
                        inferred_proj.clone(),
                        title,
                        parsed.body,
                        tags,
                        lookup,
                        &mut seen_canon_paths,
                        &mut seen_hashes,
                        &mut candidates,
                    );
                }
            }
        }
        let claude_md = claude_dir.join("CLAUDE.md");
        if let Some(raw) = read_text_file_safe(&claude_md) {
            let parsed = parse_frontmatter_and_body(&raw);
            if !parsed.body.is_empty() {
                push_candidate(
                    &claude_md,
                    MemorySource::ImportClaude,
                    AgentKind::Claude,
                    "claude_rules",
                    false,
                    MemoryScope::Global,
                    None,
                    "Claude 全局指令 (CLAUDE.md)".into(),
                    parsed.body,
                    vec!["global-rules".into(), "claude".into()],
                    lookup,
                    &mut seen_canon_paths,
                    &mut seen_hashes,
                    &mut candidates,
                );
            }
        }
    }

    // 2. Codex: ~/.codex/memories_v2/, ~/.codex/memories/, ~/.codex/AGENTS.md
    let codex_dir = home.join(".codex");
    if codex_dir.is_dir() {
        scanned_roots.push(codex_dir.display().to_string());
        for sub in ["memories_v2", "memories"] {
            let dir = codex_dir.join(sub);
            if !dir.is_dir() {
                continue;
            }
            let mut files = Vec::new();
            collect_markdown_files(&dir, 0, 3, &mut files);
            files.sort();
            for fp in files {
                if candidates.len() >= MAX_IMPORT_SCAN_CANDIDATES {
                    break;
                }
                let rel = fp.strip_prefix(&dir).unwrap_or(&fp);
                let rel_s = rel.to_string_lossy();
                // Skip raw_memories dump if memory_summary.md exists, to avoid noisy duplicates.
                if rel_s == "raw_memories.md" && dir.join("MEMORY.md").is_file() {
                    continue;
                }
                let Some(raw) = read_text_file_safe(&fp) else {
                    continue;
                };
                let is_rollout = rel_s.starts_with("rollout_summaries/");
                let (scope, project, title, body, tags) = if is_rollout {
                    parse_codex_rollout_summary(home, &fp, &raw)
                } else {
                    let parsed = parse_frontmatter_and_body(&raw);
                    let t = parsed
                        .name
                        .unwrap_or_else(|| extract_heading_or_fallback(&parsed.body, &fp));
                    let scope = if rel_s == "memory_summary.md" || rel_s == "MEMORY.md" {
                        MemoryScope::Global
                    } else {
                        MemoryScope::Note
                    };
                    (
                        scope,
                        None,
                        t,
                        parsed.body,
                        vec!["codex".into(), sub.into()],
                    )
                };
                if body.trim().is_empty() {
                    continue;
                }
                push_candidate(
                    &fp,
                    MemorySource::ImportCodex,
                    AgentKind::Codex,
                    if is_rollout {
                        "codex_rollout"
                    } else {
                        "codex_summary"
                    },
                    is_rollout,
                    scope,
                    project,
                    title,
                    body,
                    tags,
                    lookup,
                    &mut seen_canon_paths,
                    &mut seen_hashes,
                    &mut candidates,
                );
            }
        }
        let codex_agents = codex_dir.join("AGENTS.md");
        if let Some(raw) = read_text_file_safe(&codex_agents) {
            let parsed = parse_frontmatter_and_body(&raw);
            if !parsed.body.is_empty() {
                push_candidate(
                    &codex_agents,
                    MemorySource::ImportCodex,
                    AgentKind::Codex,
                    "codex_rules",
                    false,
                    MemoryScope::Global,
                    None,
                    "Codex 全局指令 (AGENTS.md)".into(),
                    parsed.body,
                    vec!["global-rules".into(), "codex".into()],
                    lookup,
                    &mut seen_canon_paths,
                    &mut seen_hashes,
                    &mut candidates,
                );
            }
        }
    }

    // 3. AGY / Gemini: ~/.gemini/antigravity-cli/knowledge/, ~/.gemini/antigravity/knowledge/, ~/.gemini/AGENTS.md
    let gemini_dir = home.join(".gemini");
    if gemini_dir.is_dir() {
        scanned_roots.push(gemini_dir.display().to_string());
        for knowledge_dir in [
            gemini_dir.join("antigravity-cli").join("knowledge"),
            gemini_dir.join("antigravity").join("knowledge"),
        ] {
            if !knowledge_dir.is_dir() {
                continue;
            }
            let mut files = Vec::new();
            collect_markdown_files(&knowledge_dir, 0, 4, &mut files);
            files.sort();
            for fp in files {
                if candidates.len() >= MAX_IMPORT_SCAN_CANDIDATES {
                    break;
                }
                let Some(raw) = read_text_file_safe(&fp) else {
                    continue;
                };
                let parsed = parse_frontmatter_and_body(&raw);
                if parsed.body.is_empty() {
                    continue;
                }
                let title = parsed
                    .name
                    .unwrap_or_else(|| extract_heading_or_fallback(&parsed.body, &fp));
                push_candidate(
                    &fp,
                    MemorySource::ImportAgy,
                    AgentKind::Agy,
                    "agy_knowledge",
                    false,
                    MemoryScope::Note,
                    None,
                    title,
                    parsed.body,
                    vec!["agy".into(), "knowledge".into()],
                    lookup,
                    &mut seen_canon_paths,
                    &mut seen_hashes,
                    &mut candidates,
                );
            }
        }
        let gemini_agents = gemini_dir.join("AGENTS.md");
        if let Some(raw) = read_text_file_safe(&gemini_agents) {
            let parsed = parse_frontmatter_and_body(&raw);
            if !parsed.body.is_empty() {
                push_candidate(
                    &gemini_agents,
                    MemorySource::ImportAgy,
                    AgentKind::Agy,
                    "agy_rules",
                    false,
                    MemoryScope::Global,
                    None,
                    "AGY 全局指令 (AGENTS.md)".into(),
                    parsed.body,
                    vec!["global-rules".into(), "agy".into()],
                    lookup,
                    &mut seen_canon_paths,
                    &mut seen_hashes,
                    &mut candidates,
                );
            }
        }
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

#[allow(clippy::too_many_arguments)]
fn push_candidate(
    path: &Path,
    source: MemorySource,
    source_agent: AgentKind,
    source_kind: &str,
    is_rollout_summary: bool,
    scope: MemoryScope,
    project: Option<String>,
    title: String,
    content: String,
    tags: Vec<String>,
    lookup: &MemorySourceLookup,
    seen_canon_paths: &mut HashSet<PathBuf>,
    seen_hashes: &mut HashSet<String>,
    candidates: &mut Vec<MemoryImportCandidate>,
) {
    let canon = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    if !seen_canon_paths.insert(canon) {
        return;
    }
    let content_hash = compute_memory_content_hash(&content);
    if !seen_hashes.insert(content_hash.clone()) {
        return;
    }
    let source_path = path.display().to_string();
    let (status, existing_id) = if let Some((id, existing_hash)) = lookup.by_path.get(&source_path)
    {
        if existing_hash.as_deref() == Some(content_hash.as_str()) {
            (MemoryImportStatus::Duplicate, Some(id.clone()))
        } else {
            (MemoryImportStatus::Updated, Some(id.clone()))
        }
    } else if let Some(id) = lookup.by_hash.get(&content_hash) {
        (MemoryImportStatus::Duplicate, Some(id.clone()))
    } else {
        (MemoryImportStatus::New, None)
    };

    candidates.push(MemoryImportCandidate {
        candidate_id: candidate_id_for(source, &source_path),
        source,
        source_agent,
        source_kind: source_kind.into(),
        is_rollout_summary,
        scope,
        project,
        title: truncate_chars(title.trim(), 160),
        preview: make_preview(&content),
        content,
        tags: normalize_memory_tags(&tags),
        source_path,
        source_hash: content_hash,
        updated_ms: mtime_ms_of(path),
        status,
        existing_id,
    });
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
    use std::collections::HashMap;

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

        let lookup = MemorySourceLookup {
            by_path: HashMap::new(),
            by_hash: HashMap::new(),
        };
        let report = scan_legacy_memories_in(&home, &lookup).unwrap();
        assert_eq!(report.counts.total, 4);
        assert_eq!(report.counts.new_count, 4);
        assert_eq!(report.counts.duplicate_count, 0);

        let claude_cand = report
            .candidates
            .iter()
            .find(|c| c.source_agent == AgentKind::Claude)
            .expect("claude candidate");
        assert_eq!(claude_cand.project.as_deref(), Some("unit-collect-teleop"));
        assert_eq!(claude_cand.scope, MemoryScope::Project);
        assert_eq!(claude_cand.title, "teleop-layout");

        let codex_cand = report
            .candidates
            .iter()
            .find(|c| c.source_agent == AgentKind::Codex)
            .expect("codex candidate");
        assert!(codex_cand.is_rollout_summary);
        assert_eq!(codex_cand.project.as_deref(), Some("unit-collect-teleop"));

        // Verify pure index MEMORY.md was skipped cleanly and source files remain intact.
        assert!(!report
            .candidates
            .iter()
            .any(|c| c.source_path.ends_with("/MEMORY.md")));
        assert_eq!(
            fs::read_to_string(claude_mem.join("teleop-layout.md")).unwrap(),
            claude_rule_body
        );

        let _ = fs::remove_dir_all(&home);
    }
}
