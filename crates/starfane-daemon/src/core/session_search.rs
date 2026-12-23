//! Cross-host session transcript full-text search (`GET /api/sessions/search`).
//!
//! Searches across all known sessions in `State.sessions` (local transcripts, Hub-mirrored
//! `remote-cache/` transcripts for SSH/Peer hosts, and `last_message` / `last_error` fallbacks)
//! using `core/transcript.rs` parsing and a bounded in-memory LRU document cache keyed by
//! `(path, mtime_ms, file_len)`.

use super::metrics::file_identity;
use super::transcript::{
    canonicalize_agy_transcript_path, resolve_transcript_path_with_home, TranscriptRole,
};
use super::{lock, Core};
use crate::remote_mirror::RemoteTranscriptMirror;
use serde::{Deserialize, Serialize};
use starfane_proto::{
    id, AgentKind, ApiError, HostId, SessionId, SessionRecord, SessionState, LOCAL_HOST_ID,
};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

/// Default maximum number of hits returned by `GET /api/sessions/search`.
pub const DEFAULT_SESSION_SEARCH_LIMIT: usize = 40;
/// Hard ceiling on `limit` for `GET /api/sessions/search`.
pub const MAX_SESSION_SEARCH_LIMIT: usize = 200;
/// Maximum query length in characters accepted for full-text search.
const MAX_QUERY_CHARS: usize = 512;
/// Maximum distinct whitespace-separated keywords per query.
const MAX_QUERY_TERMS: usize = 12;
/// Maximum cached parsed transcript documents in RAM.
const MAX_CACHED_SEARCH_DOCS: usize = 1024;
/// Soft RAM ceiling across all cached search documents (48 MiB).
const MAX_CACHED_SEARCH_BYTES: usize = 48 * 1024 * 1024;
/// Maximum hits emitted from a single session before diversifying across other sessions.
const PRIMARY_HITS_PER_SESSION: usize = 4;
/// Leading context characters preserved before the first match in a snippet.
const SNIPPET_BEFORE_CHARS: usize = 36;
/// Maximum total context characters in a snippet body (excluding leading/trailing ellipsis).
const SNIPPET_WINDOW_CHARS: usize = 140;
/// Maximum `.meta.json` files scanned in a remote host cache directory during fallback lookup.
const MAX_REMOTE_META_SCAN: usize = 256;

#[derive(Debug, Clone)]
pub struct SessionSearchParams {
    pub query: String,
    pub host_id: Option<String>,
    pub agent: Option<AgentKind>,
    pub custom_agent: Option<String>,
    pub include_ended: bool,
    pub limit: usize,
}

impl SessionSearchParams {
    pub fn normalized_limit(&self) -> usize {
        if self.limit == 0 {
            DEFAULT_SESSION_SEARCH_LIMIT
        } else {
            self.limit.clamp(1, MAX_SESSION_SEARCH_LIMIT)
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSearchHit {
    pub session_id: SessionId,
    pub host_id: String,
    pub host_display_name: String,
    pub agent: AgentKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tmux_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tmux_target: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_subagent: bool,
    pub state: SessionState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// `"user"` or `"assistant"`.
    pub role: String,
    pub message_index: usize,
    pub snippet: String,
    /// Non-overlapping `[start, end)` UTF-16 code-unit spans within `snippet` for keyword highlighting.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub match_spans: Vec<[usize; 2]>,
    pub updated_ms: u64,
    pub match_count: usize,
    pub session_match_count: usize,
    /// `"transcript"`, `"remote_cache"`, or `"fallback"`.
    pub source: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSearchResponse {
    pub query: String,
    pub keywords: Vec<String>,
    pub total_hits: usize,
    pub sessions_searched: usize,
    pub took_ms: u64,
    pub hits: Vec<SessionSearchHit>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct SearchCacheKey {
    pub path: PathBuf,
    pub mtime_ms: u64,
    pub file_len: u64,
}

#[derive(Debug, Clone)]
pub(crate) struct SearchableTurn {
    pub message_index: usize,
    pub role: TranscriptRole,
    pub ts_ms: Option<u64>,
    pub clean_text: String,
    pub lower_text: String,
}

#[derive(Debug, Clone)]
pub(crate) struct CachedSearchDoc {
    pub mtime_ns: u128,
    pub full_mtime_ns: u128,
    pub full_file_len: u64,
    pub agent: AgentKind,
    pub turns: Vec<SearchableTurn>,
    pub approx_bytes: usize,
}

#[derive(Debug)]
struct LruDocEntry {
    key: SearchCacheKey,
    doc: Arc<CachedSearchDoc>,
    last_used: u64,
}

/// Bounded in-memory LRU cache keyed by `(path, mtime_ms, file_len)` (plus sub-ms `mtime_ns`
/// and AGY sibling `transcript_full.jsonl` identity validation).
#[derive(Debug)]
pub struct SessionSearchCache {
    entries: HashMap<PathBuf, LruDocEntry>,
    total_bytes: usize,
    access_seq: u64,
    max_docs: usize,
    max_bytes: usize,
}

impl Default for SessionSearchCache {
    fn default() -> Self {
        Self::with_capacity(MAX_CACHED_SEARCH_DOCS, MAX_CACHED_SEARCH_BYTES)
    }
}

impl SessionSearchCache {
    pub fn with_capacity(max_docs: usize, max_bytes: usize) -> Self {
        Self {
            entries: HashMap::new(),
            total_bytes: 0,
            access_seq: 0,
            max_docs: max_docs.max(1),
            max_bytes: max_bytes.max(4096),
        }
    }

    fn next_seq(&mut self) -> u64 {
        self.access_seq = self.access_seq.wrapping_add(1);
        self.access_seq
    }

    pub(crate) fn get_if_fresh(
        &mut self,
        key: &SearchCacheKey,
        mtime_ns: u128,
        full_mtime_ns: u128,
        full_file_len: u64,
        agent: AgentKind,
    ) -> Option<Arc<CachedSearchDoc>> {
        let seq = self.next_seq();
        let entry = self.entries.get_mut(&key.path)?;
        if entry.key == *key
            && entry.doc.mtime_ns == mtime_ns
            && entry.doc.full_mtime_ns == full_mtime_ns
            && entry.doc.full_file_len == full_file_len
            && entry.doc.agent == agent
        {
            entry.last_used = seq;
            return Some(Arc::clone(&entry.doc));
        }
        None
    }

    pub(crate) fn insert(&mut self, key: SearchCacheKey, doc: Arc<CachedSearchDoc>) {
        if let Some(prev) = self.entries.remove(&key.path) {
            self.total_bytes = self.total_bytes.saturating_sub(prev.doc.approx_bytes);
        }
        if doc.approx_bytes > self.max_bytes {
            return;
        }
        while !self.entries.is_empty()
            && (self.entries.len() >= self.max_docs
                || self.total_bytes.saturating_add(doc.approx_bytes) > self.max_bytes)
        {
            let Some(victim_path) = self
                .entries
                .iter()
                .min_by_key(|(_, e)| e.last_used)
                .map(|(p, _)| p.clone())
            else {
                break;
            };
            if let Some(removed) = self.entries.remove(&victim_path) {
                self.total_bytes = self.total_bytes.saturating_sub(removed.doc.approx_bytes);
            }
        }
        let seq = self.next_seq();
        self.total_bytes = self.total_bytes.saturating_add(doc.approx_bytes);
        self.entries.insert(
            key.path.clone(),
            LruDocEntry {
                key,
                doc,
                last_used: seq,
            },
        );
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries.len()
    }
}

fn global_search_cache() -> &'static Mutex<SessionSearchCache> {
    static CACHE: OnceLock<Mutex<SessionSearchCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(SessionSearchCache::default()))
}

/// Normalize whitespace runs (`\r`, `\n`, `\t`, multi-space) into single spaces for compact search/snippets.
pub(crate) fn collapse_whitespace(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut in_ws = false;
    for ch in raw.chars() {
        if ch.is_whitespace() {
            if !out.is_empty() {
                in_ws = true;
            }
        } else {
            if in_ws {
                out.push(' ');
                in_ws = false;
            }
            out.push(ch);
        }
    }
    out
}

/// Tokenize a user search query into unique lowercase terms (capped at `MAX_QUERY_TERMS`).
pub fn parse_query_keywords(raw_query: &str) -> Vec<String> {
    let trimmed = raw_query.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let bounded: String = trimmed.chars().take(MAX_QUERY_CHARS).collect();
    let mut terms = Vec::new();
    for part in bounded.split_whitespace() {
        let lower = part.to_lowercase();
        if !lower.is_empty() && !terms.contains(&lower) {
            terms.push(lower);
            if terms.len() >= MAX_QUERY_TERMS {
                break;
            }
        }
    }
    terms
}

#[derive(Debug, Clone, Copy)]
struct OrigCharMeta {
    byte_start: usize,
    byte_end: usize,
    utf16_len: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SnippetMatch {
    pub snippet: String,
    pub match_spans: Vec<[usize; 2]>,
    pub match_count: usize,
    pub exact_phrase: bool,
}

#[allow(clippy::too_many_arguments)]
fn build_snippet_from_byte_window(
    core_slice: &str,
    merged_bytes: &[(usize, usize)],
    win_start: usize,
    win_end: usize,
    has_prefix_ellipsis: bool,
    has_suffix_ellipsis: bool,
    match_count: usize,
    exact_phrase: bool,
) -> SnippetMatch {
    let mut snippet = String::with_capacity(core_slice.len() + 6);
    if has_prefix_ellipsis {
        snippet.push('…');
    }
    snippet.push_str(core_slice);
    if has_suffix_ellipsis {
        snippet.push('…');
    }

    let base_utf16 = usize::from(has_prefix_ellipsis);
    let mut match_spans: Vec<[usize; 2]> = Vec::new();
    let mut u16_pos = base_utf16;
    let mut iter = merged_bytes
        .iter()
        .copied()
        .filter(|&(ms, me)| me > win_start && ms < win_end)
        .map(|(ms, me)| (ms.max(win_start) - win_start, me.min(win_end) - win_start))
        .filter(|&(s, e)| e > s);
    let mut cur = iter.next();
    let mut active_start_u16: Option<usize> = None;

    for (b_idx, ch) in core_slice.char_indices() {
        let b_end = b_idx + ch.len_utf8();
        let next_u16 = u16_pos + ch.len_utf16();
        while let Some((rs, re)) = cur {
            if b_idx >= rs && active_start_u16.is_none() {
                active_start_u16 = Some(u16_pos);
            }
            if b_end >= re {
                if let Some(su16) = active_start_u16.take() {
                    if next_u16 > su16 {
                        match_spans.push([su16, next_u16]);
                    }
                }
                cur = iter.next();
                continue;
            }
            break;
        }
        u16_pos = next_u16;
    }

    SnippetMatch {
        snippet,
        match_spans,
        match_count,
        exact_phrase,
    }
}

/// Equal-byte-len local-window fast path: avoids allocating full-document character/byte maps
/// when `clean_text.len() == lt.len()` and every match/window codepoint aligns 1:1 with lowercase.
fn match_and_build_snippet_equal_bytes(
    clean_text: &str,
    lt: &str,
    keywords: &[String],
    normalized_phrase_lower: &str,
) -> Option<Option<SnippetMatch>> {
    if lt.len() != clean_text.len() {
        return None;
    }
    let mut raw_byte_ranges: Vec<(usize, usize)> = Vec::new();
    for kw in keywords {
        if kw.is_empty() {
            continue;
        }
        let mut found_for_kw = false;
        for (m_start, matched) in lt.match_indices(kw.as_str()) {
            let m_end = m_start + matched.len();
            if m_end == 0 || m_end > lt.len() {
                continue;
            }
            if !clean_text.is_char_boundary(m_start) || !clean_text.is_char_boundary(m_end) {
                return None;
            }
            raw_byte_ranges.push((m_start, m_end));
            found_for_kw = true;
        }
        if !found_for_kw {
            return Some(None);
        }
    }
    let match_count = raw_byte_ranges.len();
    if match_count == 0 {
        return Some(None);
    }
    let exact_phrase = !normalized_phrase_lower.is_empty() && lt.contains(normalized_phrase_lower);

    raw_byte_ranges.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| b.1.cmp(&a.1)));
    let mut merged: Vec<(usize, usize)> = Vec::with_capacity(raw_byte_ranges.len());
    for (s, e) in raw_byte_ranges {
        if let Some(last) = merged.last_mut() {
            if s <= last.1 {
                last.1 = last.1.max(e);
                continue;
            }
        }
        merged.push((s, e));
    }

    let first_start = merged[0].0;
    let mut win_start = 0usize;
    let mut chars_before = 0usize;
    for (b_idx, _) in lt[..first_start].char_indices().rev() {
        chars_before += 1;
        win_start = b_idx;
        if chars_before == SNIPPET_BEFORE_CHARS {
            break;
        }
    }
    if win_start > 0 {
        for (rel_idx, ch) in lt[win_start..first_start].char_indices().take(10) {
            if ch == ' ' || matches!(ch, '，' | '。' | '；' | '：' | ',' | '.' | ';') {
                win_start = (win_start + rel_idx + ch.len_utf8()).min(first_start);
                break;
            }
        }
    }
    let mut win_end = lt.len();
    for (win_chars, (rel_idx, _)) in lt[win_start..].char_indices().enumerate() {
        if win_chars == SNIPPET_WINDOW_CHARS {
            win_end = win_start + rel_idx;
            break;
        }
    }

    if !clean_text.is_char_boundary(win_start) || !clean_text.is_char_boundary(win_end) {
        return None;
    }
    let core_slice = clean_text.get(win_start..win_end)?;
    let lt_slice = lt.get(win_start..win_end)?;
    if core_slice.len() != lt_slice.len()
        || !core_slice.chars().zip(lt_slice.chars()).all(|(a, b)| {
            if a == b {
                return true;
            }
            let mut lc = a.to_lowercase();
            lc.next() == Some(b) && lc.next().is_none()
        })
    {
        return None;
    }
    if !clean_text.is_ascii()
        && clean_text[..win_start].chars().count() != lt[..win_start].chars().count()
    {
        return None;
    }

    let has_prefix_ellipsis = win_start > 0;
    let has_suffix_ellipsis = win_end < lt.len();
    Some(Some(build_snippet_from_byte_window(
        core_slice,
        &merged,
        win_start,
        win_end,
        has_prefix_ellipsis,
        has_suffix_ellipsis,
        match_count,
        exact_phrase,
    )))
}

/// Match all `keywords` case-insensitively against `clean_text` with 100% panic-free UTF-8
/// character boundary mapping and exact UTF-16 highlight offsets inside the centered `snippet`.
pub(crate) fn match_and_build_snippet(
    clean_text: &str,
    lower_text_hint: Option<&str>,
    keywords: &[String],
    normalized_phrase_lower: &str,
) -> Option<SnippetMatch> {
    if clean_text.is_empty() || keywords.is_empty() {
        return None;
    }
    if let Some(lt) = lower_text_hint {
        if !keywords.iter().all(|kw| lt.contains(kw.as_str())) {
            return None;
        }
        if let Some(fast) =
            match_and_build_snippet_equal_bytes(clean_text, lt, keywords, normalized_phrase_lower)
        {
            return fast;
        }
    }

    // Build character-aligned lowercase mapping so multi-byte CJK, emojis, and Unicode
    // case-expansion characters (e.g. `İ` -> `i\u{307}`, `ß`, `K` -> `k`) never slice mid-codepoint.
    let mut orig_chars: Vec<OrigCharMeta> = Vec::with_capacity(clean_text.len() / 2 + 1);
    let mut lower_full = String::with_capacity(clean_text.len());
    let mut lower_byte_to_char: Vec<usize> = Vec::with_capacity(clean_text.len());

    for (byte_start, ch) in clean_text.char_indices() {
        let char_idx = orig_chars.len();
        orig_chars.push(OrigCharMeta {
            byte_start,
            byte_end: byte_start + ch.len_utf8(),
            utf16_len: ch.len_utf16(),
        });
        for lc in ch.to_lowercase() {
            let prev_len = lower_full.len();
            lower_full.push(lc);
            let added = lower_full.len() - prev_len;
            lower_byte_to_char.resize(lower_byte_to_char.len() + added, char_idx);
        }
    }

    if orig_chars.is_empty() {
        return None;
    }

    let mut raw_char_ranges: Vec<(usize, usize)> = Vec::new();
    for kw in keywords {
        if kw.is_empty() {
            continue;
        }
        let mut found_for_kw = false;
        for (m_start, matched) in lower_full.match_indices(kw.as_str()) {
            let m_end = m_start + matched.len();
            if m_end == 0 || m_end > lower_byte_to_char.len() {
                continue;
            }
            let c_start = lower_byte_to_char[m_start];
            let c_end = lower_byte_to_char[m_end - 1] + 1;
            raw_char_ranges.push((c_start, c_end));
            found_for_kw = true;
        }
        if !found_for_kw {
            return None;
        }
    }

    let match_count = raw_char_ranges.len();
    if match_count == 0 {
        return None;
    }
    let exact_phrase =
        !normalized_phrase_lower.is_empty() && lower_full.contains(normalized_phrase_lower);

    raw_char_ranges.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| b.1.cmp(&a.1)));
    let mut merged: Vec<(usize, usize)> = Vec::with_capacity(raw_char_ranges.len());
    for (s, e) in raw_char_ranges {
        if let Some(last) = merged.last_mut() {
            if s <= last.1 {
                last.1 = last.1.max(e);
                continue;
            }
        }
        merged.push((s, e));
    }

    let total_chars = orig_chars.len();
    let first_start = merged[0].0;
    let mut win_start = first_start.saturating_sub(SNIPPET_BEFORE_CHARS);
    if win_start > 0 {
        // Prefer snapping forward up to 10 chars onto a clean word/punctuation boundary.
        let snap_limit = (win_start + 10).min(first_start);
        for (idx, ch_span) in orig_chars
            .iter()
            .enumerate()
            .take(snap_limit)
            .skip(win_start)
        {
            let b0 = ch_span.byte_start;
            let b1 = ch_span.byte_end;
            let is_boundary = clean_text
                .get(b0..b1)
                .and_then(|s| s.chars().next())
                .is_some_and(|ch| {
                    ch == ' ' || matches!(ch, '，' | '。' | '；' | '：' | ',' | '.' | ';')
                });
            if is_boundary {
                win_start = (idx + 1).min(first_start);
                break;
            }
        }
    }
    let mut win_end = (win_start + SNIPPET_WINDOW_CHARS).min(total_chars);
    if win_end < total_chars && win_start > 0 && win_end - win_start < SNIPPET_WINDOW_CHARS {
        win_start = total_chars.saturating_sub(SNIPPET_WINDOW_CHARS);
        win_end = total_chars;
    }

    let slice_byte_start = orig_chars[win_start].byte_start;
    let slice_byte_end = if win_end > win_start {
        orig_chars[win_end - 1].byte_end
    } else {
        slice_byte_start
    };
    let core_slice = clean_text
        .get(slice_byte_start..slice_byte_end)
        .unwrap_or("");

    let has_prefix_ellipsis = win_start > 0;
    let has_suffix_ellipsis = win_end < total_chars;

    let mut snippet = String::with_capacity(core_slice.len() + 6);
    if has_prefix_ellipsis {
        snippet.push('…');
    }
    snippet.push_str(core_slice);
    if has_suffix_ellipsis {
        snippet.push('…');
    }

    // Compute prefix UTF-16 cumulative offsets within `[win_start..win_end]` (`'…'` is 1 UTF-16 unit).
    let base_utf16: usize = usize::from(has_prefix_ellipsis);
    let win_len = win_end.saturating_sub(win_start);
    let mut rel_utf16 = Vec::with_capacity(win_len + 1);
    let mut acc = base_utf16;
    rel_utf16.push(acc);
    for meta in &orig_chars[win_start..win_end] {
        acc += meta.utf16_len;
        rel_utf16.push(acc);
    }

    let mut match_spans = Vec::new();
    for &(ms, me) in &merged {
        if me <= win_start || ms >= win_end {
            continue;
        }
        let cs = ms.max(win_start) - win_start;
        let ce = me.min(win_end) - win_start;
        if ce > cs {
            match_spans.push([rel_utf16[cs], rel_utf16[ce]]);
        }
    }

    Some(SnippetMatch {
        snippet,
        match_spans,
        match_count,
        exact_phrase,
    })
}

fn sibling_agy_full_identity(path: &Path, agent: AgentKind) -> (u128, u64) {
    if agent != AgentKind::Agy {
        return (0, 0);
    }
    if path.file_name().and_then(|n| n.to_str()) != Some("transcript.jsonl") {
        return (0, 0);
    }
    let full = path.with_file_name("transcript_full.jsonl");
    file_identity(&full)
        .map(|(_, _, mtime_ns, flen)| (mtime_ns, flen))
        .unwrap_or((0, 0))
}

fn load_or_sync_search_doc(
    core: &Core,
    cache: &Mutex<SessionSearchCache>,
    agent: AgentKind,
    path: &Path,
    _now_ms: u64,
) -> Option<Arc<CachedSearchDoc>> {
    let (_dev, _ino, mtime_ns, file_len) = file_identity(path)?;
    let mtime_ms = (mtime_ns / 1_000_000) as u64;
    let (full_mtime_ns, full_file_len) = sibling_agy_full_identity(path, agent);
    let key = SearchCacheKey {
        path: path.to_path_buf(),
        mtime_ms,
        file_len,
    };

    if let Some(hit) = lock(cache).get_if_fresh(&key, mtime_ns, full_mtime_ns, full_file_len, agent)
    {
        return Some(hit);
    }

    let (raw_messages, start_seq) = core
        .inner
        .transcript_index
        .load_all_turns_for_search(agent, path)?;

    let mut turns = Vec::with_capacity(raw_messages.len());
    let mut approx_bytes = 64usize;
    for (idx, msg) in raw_messages.into_iter().enumerate() {
        if !matches!(msg.role, TranscriptRole::User | TranscriptRole::Assistant) {
            continue;
        }
        let clean = collapse_whitespace(&msg.text);
        if clean.is_empty() {
            continue;
        }
        let lower = clean.to_lowercase();
        approx_bytes = approx_bytes
            .saturating_add(clean.len())
            .saturating_add(lower.len())
            .saturating_add(32);
        turns.push(SearchableTurn {
            message_index: start_seq + idx,
            role: msg.role,
            ts_ms: msg.ts_ms,
            clean_text: clean,
            lower_text: lower,
        });
    }

    let doc = Arc::new(CachedSearchDoc {
        mtime_ns,
        full_mtime_ns,
        full_file_len,
        agent,
        turns,
        approx_bytes,
    });
    lock(cache).insert(key, Arc::clone(&doc));
    Some(doc)
}

fn sanitize_host_cache_dir_name(host_id: &str) -> String {
    let mut out = String::with_capacity(host_id.len());
    for ch in host_id.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.') {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    if out.is_empty() || out == "." || out == ".." {
        "_".to_string()
    } else {
        out
    }
}

fn resolve_remote_cached_transcript(
    state_dir: &Path,
    mirror: &RemoteTranscriptMirror,
    session: &SessionRecord,
) -> Option<PathBuf> {
    let host_id = session.effective_host_id();
    let remote_cache_root = state_dir.join("remote-cache");

    if let Some(tp) = session
        .transcript_path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let mirrored = mirror.local_mirror_path(host_id, session.agent, tp);
        let cand = if session.agent == AgentKind::Agy {
            canonicalize_agy_transcript_path(&mirrored)
        } else {
            mirrored
        };
        if cand.is_file() {
            return Some(cand);
        }
        let direct = PathBuf::from(tp);
        if direct.starts_with(&remote_cache_root) {
            let direct_cand = if session.agent == AgentKind::Agy {
                canonicalize_agy_transcript_path(&direct)
            } else {
                direct
            };
            if direct_cand.is_file() {
                return Some(direct_cand);
            }
        }
    }

    let host_dir = remote_cache_root.join(sanitize_host_cache_dir_name(host_id));
    if !host_dir.is_dir() {
        return None;
    }

    let raw_sid = session
        .session_id
        .as_str()
        .strip_prefix(&format!("{host_id}:"))
        .unwrap_or_else(|| session.session_id.as_str())
        .trim();
    let mut candidate_ids: Vec<&str> = Vec::new();
    if let Some(rid) = session
        .resume_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        candidate_ids.push(rid);
    }
    if !raw_sid.is_empty()
        && !raw_sid.starts_with("tmux-")
        && !raw_sid.contains('/')
        && !candidate_ids.contains(&raw_sid)
    {
        candidate_ids.push(raw_sid);
    }
    if candidate_ids.is_empty() {
        return None;
    }

    if session.agent == AgentKind::Agy {
        for cid in &candidate_ids {
            let agy_p = host_dir
                .join(format!("agy-{}", sanitize_host_cache_dir_name(cid)))
                .join("transcript.jsonl");
            if agy_p.is_file() {
                return Some(agy_p);
            }
        }
    }

    let entries = fs::read_dir(&host_dir).ok()?;
    for (scanned, entry) in entries.flatten().enumerate() {
        if scanned >= MAX_REMOTE_META_SCAN {
            break;
        }
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name.ends_with(".meta.json") {
            continue;
        }
        let Ok(raw_meta) = fs::read_to_string(&path) else {
            continue;
        };
        let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw_meta) else {
            continue;
        };
        let Some(remote_path) = val.get("remote_path").and_then(|v| v.as_str()) else {
            continue;
        };
        if candidate_ids.iter().any(|cid| {
            remote_path.ends_with(&format!("/{cid}.jsonl"))
                || remote_path.contains(&format!("/{cid}/"))
                || remote_path.contains(&format!("-{cid}.jsonl"))
        }) {
            let stem = name.trim_end_matches(".meta.json");
            let jsonl = host_dir.join(format!("{stem}.jsonl"));
            if jsonl.is_file() {
                return Some(jsonl);
            }
        }
    }
    None
}

#[derive(Debug, Clone)]
struct CandidateSession {
    session: SessionRecord,
    host_id: String,
    host_display_name: String,
    claimed_by_other: bool,
}

#[derive(Debug)]
struct ScoredSessionHits {
    best_score: u64,
    best_updated_ms: u64,
    hits: Vec<(u64, SessionSearchHit)>,
}

fn state_rank_bonus(state: SessionState) -> u64 {
    match state {
        SessionState::Working | SessionState::NeedsPermission | SessionState::NeedsInput => 300,
        SessionState::Idle | SessionState::Starting => 200,
        SessionState::Error => 180,
        SessionState::Suspended | SessionState::Unknown => 100,
        SessionState::Ended => 0,
    }
}

impl Core {
    /// Execute a cross-host full-text search across all known sessions in `State.sessions`.
    pub async fn search_sessions(
        &self,
        params: SessionSearchParams,
    ) -> Result<SessionSearchResponse, ApiError> {
        self.search_sessions_with_cache(params, global_search_cache())
            .await
    }

    pub(crate) async fn search_sessions_with_cache(
        &self,
        params: SessionSearchParams,
        cache: &'static Mutex<SessionSearchCache>,
    ) -> Result<SessionSearchResponse, ApiError> {
        let started = Instant::now();
        let clean_query = params
            .query
            .trim()
            .chars()
            .take(MAX_QUERY_CHARS)
            .collect::<String>();
        let keywords = parse_query_keywords(&clean_query);
        let limit = params.normalized_limit();

        if keywords.is_empty() {
            return Ok(SessionSearchResponse {
                query: clean_query,
                keywords: Vec::new(),
                total_hits: 0,
                sessions_searched: 0,
                took_ms: 0,
                hits: Vec::new(),
            });
        }

        let host_filter = params
            .host_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        // Fast snapshot of candidate sessions & host display names without doing any disk I/O under `Mutex<State>`.
        let candidates: Vec<CandidateSession> = {
            let st = lock(&self.inner.state);
            let local_claim_refs =
                super::discover::snapshot_claim_refs_for_host(&st, LOCAL_HOST_ID);
            let mut out = Vec::with_capacity(st.sessions.len());
            for s in st.sessions.values() {
                if !params.include_ended && s.state == SessionState::Ended {
                    continue;
                }
                if let Some(ref custom_id) = params.custom_agent {
                    if !s.effective_agent_id().eq_ignore_ascii_case(custom_id) {
                        continue;
                    }
                } else if let Some(ag) = params.agent {
                    if s.custom_agent.is_some() || s.agent != ag {
                        continue;
                    }
                }
                let hid = s.effective_host_id();
                if let Some(ref want_host) = host_filter {
                    if !hid.eq_ignore_ascii_case(want_host) {
                        continue;
                    }
                }
                let hid_obj = HostId::new(hid);
                let host_display = st
                    .host_display_names
                    .get(&hid_obj)
                    .cloned()
                    .or_else(|| st.hosts.get(&hid_obj).map(|h| h.display_name.clone()))
                    .or_else(|| s.host_display_name.clone())
                    .filter(|d| !d.trim().is_empty())
                    .unwrap_or_else(|| {
                        if hid == LOCAL_HOST_ID {
                            "本机 (local)".to_string()
                        } else {
                            hid.to_string()
                        }
                    });
                let claimed_by_other = s.is_local_host()
                    && s.discovered_only
                    && !s.is_subagent
                    && s.transcript_path.as_deref().is_some_and(|tp| {
                        super::discover::is_transcript_claimed_in_refs(
                            &local_claim_refs,
                            &s.session_id,
                            s.pane.as_ref(),
                            s.agent,
                            tp,
                        )
                    });
                out.push(CandidateSession {
                    session: s.clone(),
                    host_id: hid.to_string(),
                    host_display_name: host_display,
                    claimed_by_other,
                });
            }
            out
        };

        let core = self.clone();
        let home_dir = self.effective_home_dir();
        let state_dir = self.inner.state_dir.clone();

        tokio::task::spawn_blocking(move || {
            let now_ms = id::now_ms();
            let mirror = RemoteTranscriptMirror::new(state_dir.clone());
            let phrase_lower = collapse_whitespace(&clean_query).to_lowercase();
            let sessions_searched = candidates.len();
            let mut total_hits = 0usize;
            let mut session_groups: Vec<ScoredSessionHits> = Vec::new();
            let mut seen_paths_by_root: HashSet<(String, PathBuf)> = HashSet::new();

            for cand in candidates {
                let s = &cand.session;
                let fallback_ts = s.last_event_ms.max(s.state_since_ms);
                let eff_cwd = s.cwd.clone().or_else(|| s.git_root.clone());

                let mut resolved_doc: Option<(Arc<CachedSearchDoc>, &'static str)> = None;
                if !s.agent.is_shell() && !cand.claimed_by_other {
                    let candidate_file = if s.is_local_host() {
                        resolve_transcript_path_with_home(home_dir.as_deref(), s)
                            .filter(|path| !core.is_legacy_transcript_pre_birth(s, path))
                            .map(|path| (path, "transcript"))
                    } else {
                        resolve_remote_cached_transcript(&state_dir, &mirror, s)
                            .map(|path| (path, "remote_cache"))
                    };
                    if let Some((path, src_tag)) = candidate_file {
                        let dedup_key = (cand.host_id.clone(), path.clone());
                        if seen_paths_by_root.insert(dedup_key) {
                            resolved_doc =
                                load_or_sync_search_doc(&core, cache, s.agent, &path, now_ms)
                                    .filter(|doc| !doc.turns.is_empty())
                                    .map(|doc| (doc, src_tag));
                        }
                    }
                }

                let mut raw_hits: Vec<(u64, SessionSearchHit)> = Vec::new();

                if let Some((doc, src_kind)) = resolved_doc {
                    for turn in &doc.turns {
                        let Some(m) = match_and_build_snippet(
                            &turn.clean_text,
                            Some(&turn.lower_text),
                            &keywords,
                            &phrase_lower,
                        ) else {
                            continue;
                        };
                        let role_str = match turn.role {
                            TranscriptRole::User => "user",
                            TranscriptRole::Assistant => "assistant",
                            TranscriptRole::System => continue,
                        };
                        let upd = turn.ts_ms.unwrap_or(fallback_ts);
                        let score = state_rank_bonus(s.state)
                            + if m.exact_phrase { 500 } else { 0 }
                            + (m.match_count.min(20) as u64) * 25
                            + if turn.role == TranscriptRole::User {
                                20
                            } else {
                                0
                            };
                        raw_hits.push((
                            score,
                            SessionSearchHit {
                                session_id: s.session_id.clone(),
                                host_id: cand.host_id.clone(),
                                host_display_name: cand.host_display_name.clone(),
                                agent: s.agent,
                                custom_agent: s.custom_agent.clone(),
                                tmux_label: s.tmux_label.clone(),
                                tmux_target: s.tmux_target.clone(),
                                is_subagent: s.is_subagent,
                                state: s.state,
                                cwd: eff_cwd.clone(),
                                role: role_str.to_string(),
                                message_index: turn.message_index,
                                snippet: m.snippet,
                                match_spans: m.match_spans,
                                updated_ms: upd,
                                match_count: m.match_count,
                                session_match_count: 0,
                                source: src_kind.to_string(),
                            },
                        ));
                    }
                } else {
                    // Fallback when transcript file is absent or empty: search `last_message` / `last_error`.
                    let mut fallback_texts: Vec<&str> = Vec::new();
                    if let Some(lm) = s
                        .last_message
                        .as_deref()
                        .map(str::trim)
                        .filter(|t| !t.is_empty())
                    {
                        fallback_texts.push(lm);
                    }
                    if let Some(le) = s
                        .last_error
                        .as_deref()
                        .map(str::trim)
                        .filter(|t| !t.is_empty() && !fallback_texts.contains(t))
                    {
                        fallback_texts.push(le);
                    }
                    for fb in fallback_texts {
                        let clean = collapse_whitespace(fb);
                        if let Some(m) =
                            match_and_build_snippet(&clean, None, &keywords, &phrase_lower)
                        {
                            let score = state_rank_bonus(s.state)
                                + if m.exact_phrase { 450 } else { 0 }
                                + (m.match_count.min(20) as u64) * 20;
                            raw_hits.push((
                                score,
                                SessionSearchHit {
                                    session_id: s.session_id.clone(),
                                    host_id: cand.host_id.clone(),
                                    host_display_name: cand.host_display_name.clone(),
                                    agent: s.agent,
                                    custom_agent: s.custom_agent.clone(),
                                    tmux_label: s.tmux_label.clone(),
                                    tmux_target: s.tmux_target.clone(),
                                    is_subagent: s.is_subagent,
                                    state: s.state,
                                    cwd: eff_cwd.clone(),
                                    role: "assistant".to_string(),
                                    message_index: 0,
                                    snippet: m.snippet,
                                    match_spans: m.match_spans,
                                    updated_ms: fallback_ts,
                                    match_count: m.match_count,
                                    session_match_count: 0,
                                    source: "fallback".to_string(),
                                },
                            ));
                        }
                    }
                }

                if raw_hits.is_empty() {
                    continue;
                }

                let sess_count = raw_hits.len();
                total_hits = total_hits.saturating_add(sess_count);
                for (_, h) in &mut raw_hits {
                    h.session_match_count = sess_count;
                }
                // Sort hits within a session: highest score first, then newest message first.
                raw_hits.sort_by(|a, b| {
                    b.0.cmp(&a.0)
                        .then_with(|| b.1.updated_ms.cmp(&a.1.updated_ms))
                        .then_with(|| b.1.message_index.cmp(&a.1.message_index))
                });
                let best_score = raw_hits[0].0;
                let best_updated_ms = raw_hits
                    .iter()
                    .map(|(_, h)| h.updated_ms)
                    .max()
                    .unwrap_or(fallback_ts);
                session_groups.push(ScoredSessionHits {
                    best_score,
                    best_updated_ms,
                    hits: raw_hits,
                });
            }

            // Rank sessions by best hit score, then recency.
            session_groups.sort_by(|a, b| {
                b.best_score
                    .cmp(&a.best_score)
                    .then_with(|| b.best_updated_ms.cmp(&a.best_updated_ms))
            });

            // Pass 1: take up to `PRIMARY_HITS_PER_SESSION` from each matching session so one noisy
            // session cannot starve other matching sessions. Pass 2 fills remaining capacity if room.
            let mut selected: Vec<SessionSearchHit> = Vec::with_capacity(limit.min(total_hits));
            let mut overflow: Vec<(u64, SessionSearchHit)> = Vec::new();
            for grp in session_groups {
                for (idx, (sc, hit)) in grp.hits.into_iter().enumerate() {
                    if idx < PRIMARY_HITS_PER_SESSION && selected.len() < limit {
                        selected.push(hit);
                    } else if idx >= PRIMARY_HITS_PER_SESSION {
                        overflow.push((sc, hit));
                    }
                }
            }
            if selected.len() < limit && !overflow.is_empty() {
                overflow.sort_by(|a, b| {
                    b.0.cmp(&a.0)
                        .then_with(|| b.1.updated_ms.cmp(&a.1.updated_ms))
                        .then_with(|| b.1.message_index.cmp(&a.1.message_index))
                });
                let rem = limit - selected.len();
                selected.extend(overflow.into_iter().take(rem).map(|(_, h)| h));
            }

            let took_ms = started.elapsed().as_millis() as u64;
            Ok(SessionSearchResponse {
                query: clean_query,
                keywords,
                total_hits,
                sessions_searched,
                took_ms,
                hits: selected,
            })
        })
        .await
        .map_err(|e| ApiError::internal(format!("session search join failed: {e}")))?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use starfane_proto::{Confidence, PaneResolution};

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

    fn dummy_session(id: &str, agent: AgentKind, host_id: Option<&str>) -> SessionRecord {
        SessionRecord {
            session_id: SessionId::new(id),
            agent,
            custom_agent: None,
            pane: None,
            pane_resolution: PaneResolution::Unknown,
            cwd: Some("/workspace/demo".into()),
            git_root: Some("/workspace/demo".into()),
            model: None,
            effort: None,
            state: SessionState::Idle,
            state_since_ms: 1_700_000_000_000,
            last_event_id: None,
            last_event_ms: 1_700_000_005_000,
            last_message: None,
            last_error: None,
            parent_session_id: None,
            is_subagent: false,
            subagent_count: 0,
            active_subagents: 0,
            stage: None,
            unread_inbox: 0,
            confidence: Confidence::Exact,
            tmux_target: Some("dev:1.1".into()),
            tmux_label: Some("dev-main".into()),
            discovered_only: false,
            transcript_path: None,
            metrics: None,
            host_id: host_id.map(HostId::new),
            host_display_name: None,
            mux_kind: Some("tmux".into()),
            resume_id: None,
            suspended_at_ms: None,
            recovery: None,
            service_tier: None,
            agy_orchestrator: None,
            rollover_from: None,
            rollover_to: None,
        }
    }

    #[test]
    fn snippet_multibyte_cjk_emoji_and_case_expansion_never_panic_and_align_utf16() {
        let raw = "前置说明 🚀 İSTANBUL 跨主机核心记忆同步到 starfane.db 并支持 ß 与全文检索！后缀补充文本用于验证截断省略号逻辑是否精准对齐字符边界。";
        let clean = collapse_whitespace(raw);
        let kws = parse_query_keywords("记忆 STARFANE.DB");
        let m = match_and_build_snippet(&clean, None, &kws, "记忆 starfane.db")
            .expect("should match multi-keyword CJK + ASCII");
        assert_eq!(m.match_count, 2);
        assert_eq!(m.match_spans.len(), 2);

        let u16_units: Vec<u16> = m.snippet.encode_utf16().collect();
        let seg0 =
            String::from_utf16(&u16_units[m.match_spans[0][0]..m.match_spans[0][1]]).unwrap();
        let seg1 =
            String::from_utf16(&u16_units[m.match_spans[1][0]..m.match_spans[1][1]]).unwrap();
        assert_eq!(seg0, "记忆");
        assert_eq!(seg1.to_lowercase(), "starfane.db");
    }

    #[test]
    fn search_cache_evicts_lru_entries_within_bounds() {
        let mut cache = SessionSearchCache::with_capacity(2, 64 * 1024);
        let mk_doc = |txt: &str| {
            Arc::new(CachedSearchDoc {
                mtime_ns: 100,
                full_mtime_ns: 0,
                full_file_len: 0,
                agent: AgentKind::Claude,
                turns: vec![SearchableTurn {
                    message_index: 0,
                    role: TranscriptRole::User,
                    ts_ms: Some(1),
                    clean_text: txt.to_string(),
                    lower_text: txt.to_lowercase(),
                }],
                approx_bytes: 128,
            })
        };
        let k1 = SearchCacheKey {
            path: PathBuf::from("/tmp/a.jsonl"),
            mtime_ms: 1,
            file_len: 10,
        };
        let k2 = SearchCacheKey {
            path: PathBuf::from("/tmp/b.jsonl"),
            mtime_ms: 1,
            file_len: 10,
        };
        let k3 = SearchCacheKey {
            path: PathBuf::from("/tmp/c.jsonl"),
            mtime_ms: 1,
            file_len: 10,
        };
        cache.insert(k1.clone(), mk_doc("alpha"));
        cache.insert(k2.clone(), mk_doc("beta"));
        // Touch k1 so k2 becomes the LRU victim.
        assert!(cache
            .get_if_fresh(&k1, 100, 0, 0, AgentKind::Claude)
            .is_some());
        cache.insert(k3.clone(), mk_doc("gamma"));
        assert_eq!(cache.len(), 2);
        assert!(cache
            .get_if_fresh(&k1, 100, 0, 0, AgentKind::Claude)
            .is_some());
        assert!(cache
            .get_if_fresh(&k2, 100, 0, 0, AgentKind::Claude)
            .is_none());
        assert!(cache
            .get_if_fresh(&k3, 100, 0, 0, AgentKind::Claude)
            .is_some());
    }

    #[tokio::test]
    async fn cross_host_search_covers_local_remote_mirror_and_fallback_fast() {
        let root = std::env::temp_dir().join(format!("starfane-ssearch-{}", id::new_id("T")));
        fs::create_dir_all(&root).unwrap();
        let core = test_core(&root);
        core.set_home_dir_override(Some(root.clone()));

        // 1. Local AGY session transcript
        let agy_dir = root.join(".gemini/antigravity-cli/brain/local-agy-1/.system_generated/logs");
        fs::create_dir_all(&agy_dir).unwrap();
        let agy_tr = agy_dir.join("transcript.jsonl");
        fs::write(
            &agy_tr,
            concat!(
                r#"{"step_index":0,"type":"USER_INPUT","created_at":"2026-12-03T10:00:00Z","content":"请帮我排查 EasyTier 跨主机延迟问题"}"#,
                "\n",
                r#"{"step_index":1,"type":"PLANNER_RESPONSE","created_at":"2026-12-03T10:00:05Z","content":"已定位到 EasyTier 路由表配置，RTT 降至 4ms。"}"#,
                "\n",
            ),
        )
        .unwrap();
        let mut s_local = dummy_session("local-agy-1", AgentKind::Agy, None);
        s_local.transcript_path = Some(agy_tr.to_string_lossy().into_owned());

        // 2. Remote SSH mirrored Claude transcript in `<state_dir>/remote-cache/`
        let mirror = RemoteTranscriptMirror::new(root.join("state"));
        let remote_path = "/home/ubuntu/.claude/projects/-work-api/rem-claude-1.jsonl";
        let mirrored_local = mirror.local_mirror_path("gpu-box", AgentKind::Claude, remote_path);
        fs::create_dir_all(mirrored_local.parent().unwrap()).unwrap();
        fs::write(
            &mirrored_local,
            concat!(
                r#"{"type":"user","timestamp":"2026-12-03T11:00:00Z","message":{"role":"user","content":"检查远端 EasyTier 网卡状态"}}"#,
                "\n",
                r#"{"type":"assistant","timestamp":"2026-12-03T11:00:03Z","message":{"id":"m1","role":"assistant","content":[{"type":"text","text":"gpu-box 上 EasyTier 隧道稳定在线。"}]}}"#,
                "\n",
            ),
        )
        .unwrap();
        let mut s_remote =
            dummy_session("gpu-box:rem-claude-1", AgentKind::Claude, Some("gpu-box"));
        s_remote.host_display_name = Some("GPU 节点".into());
        s_remote.transcript_path = Some(remote_path.into());

        // 3. Peer session without local transcript file -> falls back to `last_message`
        let mut s_fallback = dummy_session("mac-mini:peer-1", AgentKind::Codex, Some("mac-mini"));
        s_fallback.host_display_name = Some("Mac Mini".into());
        s_fallback.last_message = Some("EasyTier 组网已完成自动握手".into());

        // 4. Ended session (excluded unless `include_ended = true`)
        let mut s_ended = dummy_session("ended-1", AgentKind::Codex, None);
        s_ended.state = SessionState::Ended;
        s_ended.last_message = Some("旧会话 EasyTier 记录".into());

        {
            let mut st = lock(&core.inner.state);
            st.sessions.insert(s_local.session_id.clone(), s_local);
            st.sessions.insert(s_remote.session_id.clone(), s_remote);
            st.sessions
                .insert(s_fallback.session_id.clone(), s_fallback);
            st.sessions.insert(s_ended.session_id.clone(), s_ended);
        }

        let res = core
            .search_sessions(SessionSearchParams {
                query: "easytier".into(),
                host_id: None,
                agent: None,
                custom_agent: None,
                include_ended: false,
                limit: 40,
            })
            .await
            .unwrap();

        assert_eq!(res.sessions_searched, 3);
        assert_eq!(res.total_hits, 5); // 2 in local AGY + 2 in remote Claude + 1 in fallback Codex
        assert!(res
            .hits
            .iter()
            .any(|h| h.host_id == "local" && h.source == "transcript"));
        assert!(res.hits.iter().any(|h| h.host_id == "gpu-box"
            && h.host_display_name == "GPU 节点"
            && h.source == "remote_cache"));
        assert!(res
            .hits
            .iter()
            .any(|h| h.host_id == "mac-mini" && h.source == "fallback"));

        // Repeated warm query should hit the in-memory cache in well under 15ms.
        let t0 = Instant::now();
        let warm = core
            .search_sessions(SessionSearchParams {
                query: "EasyTier 路由".into(),
                host_id: None,
                agent: None,
                custom_agent: None,
                include_ended: false,
                limit: 40,
            })
            .await
            .unwrap();
        assert!(t0.elapsed().as_millis() < 50);
        assert_eq!(warm.total_hits, 1);
        assert_eq!(warm.hits[0].session_id.as_str(), "local-agy-1");
        assert_eq!(warm.hits[0].role, "assistant");
        assert_eq!(warm.hits[0].message_index, 1);

        // Including ended sessions surfaces `ended-1`.
        let with_ended = core
            .search_sessions(SessionSearchParams {
                query: "EasyTier".into(),
                host_id: None,
                agent: Some(AgentKind::Codex),
                custom_agent: None,
                include_ended: true,
                limit: 40,
            })
            .await
            .unwrap();
        assert_eq!(with_ended.total_hits, 2);

        // Custom CLI adapter (`agent == Claude` + `custom_agent == Some("opencode")`) must NOT
        // bleed into `agent: Some(AgentKind::Claude)` searches, and must match `custom_agent: Some("opencode")`.
        let mut s_custom = dummy_session("custom-oc-1", AgentKind::Claude, None);
        s_custom.custom_agent = Some("opencode".into());
        s_custom.last_message = Some("OpenCode EasyTier 适配器测试".into());
        {
            let mut st = lock(&core.inner.state);
            st.sessions.insert(s_custom.session_id.clone(), s_custom);
        }
        let claude_only = core
            .search_sessions(SessionSearchParams {
                query: "EasyTier".into(),
                host_id: None,
                agent: Some(AgentKind::Claude),
                custom_agent: None,
                include_ended: false,
                limit: 40,
            })
            .await
            .unwrap();
        assert!(
            claude_only
                .hits
                .iter()
                .all(|h| h.session_id.as_str() != "custom-oc-1"),
            "custom_agent session must not bleed into built-in Claude filter"
        );
        let oc_only = core
            .search_sessions(SessionSearchParams {
                query: "EasyTier".into(),
                host_id: None,
                agent: None,
                custom_agent: Some("opencode".into()),
                include_ended: false,
                limit: 40,
            })
            .await
            .unwrap();
        assert_eq!(oc_only.total_hits, 1);
        assert_eq!(oc_only.hits[0].session_id.as_str(), "custom-oc-1");
        assert_eq!(oc_only.hits[0].custom_agent.as_deref(), Some("opencode"));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn equal_byte_snippet_fast_path_matches_full_text_across_ascii_cjk_and_turkish_i() {
        for (sample, query, phrase) in [
            (
                "prefix context around Starfane SessionSearch performance optimization and suffix tail words here for window validation",
                "sessionsearch optimization",
                "sessionsearch performance",
            ),
            (
                "前置说明 🚀 跨主机核心记忆同步到 STARFANE.DB 并支持全文检索！后缀补充文本用于验证截断省略号逻辑是否精准对齐字符边界。",
                "记忆 starfane.db",
                "记忆",
            ),
            (
                "Turkish uppercase İSTANBUL expands byte length while ß stays equal and starfane.db highlights cleanly",
                "starfane.db highlights",
                "starfane.db",
            ),
        ] {
            let clean = collapse_whitespace(sample);
            let lt = clean.to_lowercase();
            let kws = parse_query_keywords(query);
            let slow = match_and_build_snippet(&clean, None, &kws, phrase);
            let fast = match_and_build_snippet(&clean, Some(&lt), &kws, phrase);
            assert_eq!(fast, slow, "mismatch for sample {sample:?}");
        }
    }
}
