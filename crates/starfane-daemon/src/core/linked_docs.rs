//! Conversation-scoped linked document extractor and async title resolution abstraction layer.
//!
//! Design:
//! 1. **Layer 1 (`DocLinkMatcher` / `DocMatcherRegistry`)**: Pure local URL + prose matching over visible
//!    `User`/`Assistant` transcript turns (never `System`, never `Plan`, never `tools`, never fenced code blocks).
//!    Supports Feishu/Lark, WeCom/Tencent Docs, DingTalk Docs, Notion, Yuque, Google Docs/Drive,
//!    Confluence (`*.atlassian.net`), and custom `[[docs.custom_domains]]` rules.
//! 2. **Layer 2 (`DocTitleResolver` / `DocTitleCache`)**: Opt-in async title resolution ONLY for providers
//!    with an active configured resolver (e.g. Feishu via `lark-cli` when `[feishu]`, an enabled
//!    `[[notifiers]] kind = "feishu"`, or `[docs.feishu_resolver]` is configured). When no resolver is
//!    active for a doc's provider/kind, `resolvable` stays `false` so clients trigger zero extra refetches.

use super::transcript::{TranscriptMessage, TranscriptMessageKind, TranscriptRole};
use crate::config::{CustomDocDomainConfig, DocsConfig};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use tokio::process::Command;

pub const MAX_LINKED_DOCS: usize = 20;
const DOC_TITLE_CACHE_CAP: usize = 512;
const DOC_TITLE_POS_TTL_MS: u64 = 24 * 3600 * 1000;
const DOC_TITLE_NEG_TTL_MS: u64 = 10 * 60 * 1000;
const DOC_TITLE_FETCH_TIMEOUT_SECS: u64 = 6;
const DOC_TITLE_RESOLVE_BATCH: usize = 4;

fn is_false(b: &bool) -> bool {
    !*b
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinkedDocRef {
    pub url: String,
    pub provider: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_label: Option<String>,
    pub kind: String,
    pub token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default)]
    pub last_turn_idx: usize,
    #[serde(default)]
    pub mention_count: usize,
    #[serde(default, skip_serializing_if = "is_false")]
    pub resolvable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatchedDocLink {
    pub url: String,
    pub provider: String,
    pub provider_label: Option<String>,
    pub kind: String,
    pub host: String,
    pub token: String,
    pub url_title: Option<String>,
}

pub trait DocLinkMatcher: Send + Sync {
    fn provider_id(&self) -> &str;
    fn match_url(&self, host: &str, segs: &[&str]) -> Option<MatchedDocLink>;
}

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

pub trait DocTitleResolver: Send + Sync {
    fn provider_id(&self) -> &str;
    fn can_resolve(&self, doc: &LinkedDocRef) -> bool;
    fn fetch_title<'a>(&'a self, doc: &'a LinkedDocRef) -> BoxFuture<'a, Option<String>>;
}

// ---------------------------------------------------------------------------
// Built-in matchers + registry
// ---------------------------------------------------------------------------

#[derive(Debug, Default)]
struct FeishuMatcher;

impl DocLinkMatcher for FeishuMatcher {
    fn provider_id(&self) -> &str {
        "feishu"
    }

    fn match_url(&self, host: &str, segs: &[&str]) -> Option<MatchedDocLink> {
        let first = host.split('.').next().unwrap_or("");
        if matches!(
            first,
            "accounts" | "open" | "passport" | "login" | "applink" | "sf3-cn" | "lf3-cn"
        ) {
            return None;
        }
        let host_ok = ["feishu.cn", "larkoffice.com", "larksuite.com"]
            .iter()
            .any(|d| host == *d || host.ends_with(&format!(".{d}")));
        if !host_ok {
            return None;
        }
        let (kind, canon_prefix, tok) = match segs {
            ["docx", tok, ..] => ("doc", "docx", *tok),
            ["docs", tok, ..] => ("doc", "docs", *tok),
            ["wiki", tok, ..] if !matches!(*tok, "settings" | "space" | "spaces") => {
                ("wiki", "wiki", *tok)
            }
            ["sheets", tok, ..] => ("sheet", "sheets", *tok),
            ["base", tok, ..] | ["bitable", tok, ..] => ("base", "base", *tok),
            ["mindnotes", tok, ..] => ("mindnote", "mindnotes", *tok),
            ["slides", tok, ..] => ("slides", "slides", *tok),
            ["board", tok, ..] => ("board", "board", *tok),
            ["minutes", tok, ..] => ("minutes", "minutes", *tok),
            ["file", tok, ..] => ("file", "file", *tok),
            ["drive", "folder", tok, ..] => ("folder", "drive/folder", *tok),
            _ => return None,
        };
        if !is_valid_ascii_token(tok, 8, 64) {
            return None;
        }
        Some(MatchedDocLink {
            url: format!("https://{host}/{canon_prefix}/{tok}"),
            provider: "feishu".into(),
            provider_label: None,
            kind: kind.into(),
            host: host.into(),
            token: tok.into(),
            url_title: None,
        })
    }
}

#[derive(Debug, Default)]
struct TencentDocMatcher;

impl DocLinkMatcher for TencentDocMatcher {
    fn provider_id(&self) -> &str {
        "tencent"
    }

    fn match_url(&self, host: &str, segs: &[&str]) -> Option<MatchedDocLink> {
        if !matches!(host, "docs.qq.com" | "doc.weixin.qq.com") {
            return None;
        }
        let (kind, canon_prefix, tok) = match segs {
            ["doc", tok, ..] => ("doc", "doc", *tok),
            ["sheet", tok, ..] => ("sheet", "sheet", *tok),
            ["slide", tok, ..] => ("slides", "slide", *tok),
            ["form", tok, ..] => ("base", "form", *tok),
            ["smartsheet", tok, ..] => ("base", "smartsheet", *tok),
            ["mind", tok, ..] => ("mindnote", "mind", *tok),
            ["flowchart", tok, ..] => ("board", "flowchart", *tok),
            ["pdf", tok, ..] => ("file", "pdf", *tok),
            ["file", tok, ..] => ("file", "file", *tok),
            ["desktop", "mydoc", "folder", tok, ..] => ("folder", "desktop/mydoc/folder", *tok),
            _ => return None,
        };
        if matches!(tok, "index" | "home" | "login" | "desktop")
            || !is_valid_ascii_token(tok, 6, 80)
        {
            return None;
        }
        Some(MatchedDocLink {
            url: format!("https://{host}/{canon_prefix}/{tok}"),
            provider: "tencent".into(),
            provider_label: None,
            kind: kind.into(),
            host: host.into(),
            token: tok.into(),
            url_title: None,
        })
    }
}

#[derive(Debug, Default)]
struct DingTalkMatcher;

impl DocLinkMatcher for DingTalkMatcher {
    fn provider_id(&self) -> &str {
        "dingtalk"
    }

    fn match_url(&self, host: &str, segs: &[&str]) -> Option<MatchedDocLink> {
        if !matches!(host, "alidocs.dingtalk.com" | "docs.dingtalk.com") {
            return None;
        }
        let (kind, canon_prefix, tok) = match segs {
            ["i", "nodes", tok, ..] => ("doc", "i/nodes", *tok),
            ["i", "p", tok, ..] => ("doc", "i/p", *tok),
            ["document", tok, ..] => ("doc", "document", *tok),
            ["i", "spaces", tok, ..] => ("wiki", "i/spaces", *tok),
            ["sheet", tok, ..] => ("sheet", "sheet", *tok),
            _ => return None,
        };
        if !is_valid_ascii_token(tok, 6, 80) {
            return None;
        }
        Some(MatchedDocLink {
            url: format!("https://{host}/{canon_prefix}/{tok}"),
            provider: "dingtalk".into(),
            provider_label: None,
            kind: kind.into(),
            host: host.into(),
            token: tok.into(),
            url_title: None,
        })
    }
}

#[derive(Debug, Default)]
struct NotionMatcher;

impl DocLinkMatcher for NotionMatcher {
    fn provider_id(&self) -> &str {
        "notion"
    }

    fn match_url(&self, host: &str, segs: &[&str]) -> Option<MatchedDocLink> {
        let host_ok =
            matches!(host, "notion.so" | "www.notion.so") || host.ends_with(".notion.site");
        if !host_ok || segs.is_empty() {
            return None;
        }
        if matches!(
            segs[0].to_ascii_lowercase().as_str(),
            "login"
                | "signup"
                | "product"
                | "pricing"
                | "enterprise"
                | "about"
                | "help"
                | "templates"
                | "integrations"
                | "blog"
                | "customers"
                | "security"
        ) {
            return None;
        }
        for (idx, seg) in segs.iter().enumerate().rev() {
            if let Some((slug, hex32)) = parse_notion_id_segment(seg) {
                let canon_path = segs[..=idx].join("/");
                let url_title = slug.and_then(|s| {
                    let decoded = decode_url_slug(&s);
                    clean_extracted_title(&decoded, 80)
                });
                return Some(MatchedDocLink {
                    url: format!("https://{host}/{canon_path}"),
                    provider: "notion".into(),
                    provider_label: None,
                    kind: "doc".into(),
                    host: host.into(),
                    token: hex32,
                    url_title,
                });
            }
        }
        None
    }
}

fn parse_notion_id_segment(seg: &str) -> Option<(Option<String>, String)> {
    if seg.len() == 32 && seg.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Some((None, seg.to_ascii_lowercase()));
    }
    if seg.len() > 33 {
        let split_at = seg.len() - 33;
        if seg.is_char_boundary(split_at) && seg.as_bytes()[split_at] == b'-' {
            let tail = &seg[split_at + 1..];
            if tail.len() == 32 && tail.bytes().all(|b| b.is_ascii_hexdigit()) {
                let head = seg[..split_at].trim();
                let slug = (!head.is_empty()).then(|| head.to_string());
                return Some((slug, tail.to_ascii_lowercase()));
            }
        }
    }
    None
}

#[derive(Debug, Default)]
struct YuqueMatcher;

impl DocLinkMatcher for YuqueMatcher {
    fn provider_id(&self) -> &str {
        "yuque"
    }

    fn match_url(&self, host: &str, segs: &[&str]) -> Option<MatchedDocLink> {
        let first = host.split('.').next().unwrap_or("");
        if matches!(first, "accounts" | "passport" | "cdn" | "open") {
            return None;
        }
        let host_ok = matches!(host, "yuque.com" | "www.yuque.com") || host.ends_with(".yuque.com");
        if !host_ok || segs.len() < 3 {
            return None;
        }
        let (org, book, slug) = (segs[0], segs[1], segs[2]);
        if matches!(
            org.to_ascii_lowercase().as_str(),
            "login"
                | "register"
                | "dashboard"
                | "explore"
                | "settings"
                | "about"
                | "help"
                | "api"
                | "r"
                | "attachments"
        ) || matches!(book, "settings" | "members" | "dashboard")
            || matches!(slug, "edit" | "settings")
        {
            return None;
        }
        if !is_valid_yuque_seg(org) || !is_valid_yuque_seg(book) || !is_valid_yuque_seg(slug) {
            return None;
        }
        let url_title = clean_extracted_title(&format!("{book}/{slug}"), 80);
        Some(MatchedDocLink {
            url: format!("https://{host}/{org}/{book}/{slug}"),
            provider: "yuque".into(),
            provider_label: None,
            kind: "wiki".into(),
            host: host.into(),
            token: format!("{org}/{book}/{slug}"),
            url_title,
        })
    }
}

fn is_valid_yuque_seg(s: &str) -> bool {
    (1..=96).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

#[derive(Debug, Default)]
struct GoogleDocsMatcher;

impl DocLinkMatcher for GoogleDocsMatcher {
    fn provider_id(&self) -> &str {
        "google"
    }

    fn match_url(&self, host: &str, segs: &[&str]) -> Option<MatchedDocLink> {
        if !matches!(host, "docs.google.com" | "drive.google.com") {
            return None;
        }
        let is_digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
        let owned: Option<Vec<&str>>;
        let body: &[&str] = if segs.len() >= 3 && segs[0] == "u" && is_digits(segs[1]) {
            &segs[2..]
        } else if segs.len() >= 4 && segs[1] == "u" && is_digits(segs[2]) {
            let mut v = Vec::with_capacity(segs.len() - 2);
            v.push(segs[0]);
            v.extend_from_slice(&segs[3..]);
            owned = Some(v);
            owned.as_deref().unwrap_or(segs)
        } else {
            segs
        };
        let (kind, canon_prefix, tok) = if host == "docs.google.com" {
            match body {
                ["document", "d", "e", tok, ..] => ("doc", "document/d/e", *tok),
                ["document", "d", tok, ..] => ("doc", "document/d", *tok),
                ["spreadsheets", "d", "e", tok, ..] => ("sheet", "spreadsheets/d/e", *tok),
                ["spreadsheets", "d", tok, ..] => ("sheet", "spreadsheets/d", *tok),
                ["presentation", "d", "e", tok, ..] => ("slides", "presentation/d/e", *tok),
                ["presentation", "d", tok, ..] => ("slides", "presentation/d", *tok),
                ["forms", "d", "e", tok, ..] => ("base", "forms/d/e", *tok),
                ["forms", "d", tok, ..] => ("base", "forms/d", *tok),
                ["drawings", "d", tok, ..] => ("board", "drawings/d", *tok),
                _ => return None,
            }
        } else {
            match body {
                ["drive", "folders", tok, ..] => ("folder", "drive/folders", *tok),
                ["file", "d", tok, ..] => ("file", "file/d", *tok),
                _ => return None,
            }
        };
        if !is_valid_ascii_token(tok, 12, 120) {
            return None;
        }
        Some(MatchedDocLink {
            url: format!("https://{host}/{canon_prefix}/{tok}"),
            provider: "google".into(),
            provider_label: None,
            kind: kind.into(),
            host: host.into(),
            token: tok.into(),
            url_title: None,
        })
    }
}

#[derive(Debug, Default)]
struct ConfluenceMatcher;

impl DocLinkMatcher for ConfluenceMatcher {
    fn provider_id(&self) -> &str {
        "confluence"
    }

    fn match_url(&self, host: &str, segs: &[&str]) -> Option<MatchedDocLink> {
        if !host.ends_with(".atlassian.net") {
            return None;
        }
        match segs {
            ["wiki", "spaces", space, "pages", page_id, rest @ ..]
                if page_id.len() >= 4 && page_id.bytes().all(|b| b.is_ascii_digit()) =>
            {
                let slug = rest.first().copied().filter(|s| !s.is_empty());
                let canon_url = match slug {
                    Some(s) => format!("https://{host}/wiki/spaces/{space}/pages/{page_id}/{s}"),
                    None => format!("https://{host}/wiki/spaces/{space}/pages/{page_id}"),
                };
                let url_title = slug
                    .map(|s| decode_url_slug(&s.replace('+', " ")))
                    .and_then(|d| clean_extracted_title(&d, 80))
                    .or_else(|| clean_extracted_title(space, 80));
                Some(MatchedDocLink {
                    url: canon_url,
                    provider: "confluence".into(),
                    provider_label: None,
                    kind: "wiki".into(),
                    host: host.into(),
                    token: (*page_id).to_string(),
                    url_title,
                })
            }
            ["wiki", "x", short_id, ..] if is_valid_ascii_token(short_id, 4, 40) => {
                Some(MatchedDocLink {
                    url: format!("https://{host}/wiki/x/{short_id}"),
                    provider: "confluence".into(),
                    provider_label: None,
                    kind: "wiki".into(),
                    host: host.into(),
                    token: (*short_id).to_string(),
                    url_title: None,
                })
            }
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
struct CustomDomainMatcher {
    provider: String,
    host_pattern: String,
    prefix_segs: Vec<String>,
    kind: String,
    label: Option<String>,
}

impl CustomDomainMatcher {
    fn from_config(cfg: &CustomDocDomainConfig) -> Option<Self> {
        let host_pattern = cfg.host.trim().to_ascii_lowercase();
        let provider = cfg.provider.trim().to_ascii_lowercase();
        if host_pattern.is_empty() || provider.is_empty() {
            return None;
        }
        let prefix_segs: Vec<String> = cfg
            .path_prefix
            .split('/')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
            .collect();
        let kind = {
            let k = cfg.kind.trim().to_ascii_lowercase();
            if k.is_empty() {
                "doc".to_string()
            } else {
                k
            }
        };
        let label = {
            let l = cfg.label.trim();
            (!l.is_empty()).then(|| l.to_string())
        };
        Some(Self {
            provider,
            host_pattern,
            prefix_segs,
            kind,
            label,
        })
    }

    fn host_matches(&self, host: &str) -> bool {
        if let Some(suffix) = self.host_pattern.strip_prefix("*.") {
            host.ends_with(&format!(".{suffix}"))
        } else {
            host == self.host_pattern
        }
    }
}

impl DocLinkMatcher for CustomDomainMatcher {
    fn provider_id(&self) -> &str {
        &self.provider
    }

    fn match_url(&self, host: &str, segs: &[&str]) -> Option<MatchedDocLink> {
        if !self.host_matches(host) || segs.len() <= self.prefix_segs.len() {
            return None;
        }
        for (idx, p) in self.prefix_segs.iter().enumerate() {
            if segs[idx] != p.as_str() {
                return None;
            }
        }
        let tail = &segs[self.prefix_segs.len()..];
        if tail.is_empty()
            || matches!(
                tail[0].to_ascii_lowercase().as_str(),
                "login" | "auth" | "oauth" | "signin" | "sso"
            )
        {
            return None;
        }
        let joined_path = segs.join("/");
        let mut token = tail.join("/");
        if token.len() > 160 {
            token.truncate(160);
        }
        let url_title = tail
            .last()
            .map(|s| decode_url_slug(&s.replace('+', " ")))
            .and_then(|d| {
                if d.eq_ignore_ascii_case(&token) && is_valid_ascii_token(&d, 8, 64) {
                    None
                } else {
                    clean_extracted_title(&d, 80)
                }
            });
        Some(MatchedDocLink {
            url: format!("https://{host}/{joined_path}"),
            provider: self.provider.clone(),
            provider_label: self.label.clone(),
            kind: self.kind.clone(),
            host: host.into(),
            token,
            url_title,
        })
    }
}

/// Ordered registry of enabled document URL matchers.
#[derive(Clone)]
pub struct DocMatcherRegistry {
    enabled: bool,
    matchers: Vec<Arc<dyn DocLinkMatcher>>,
}

impl std::fmt::Debug for DocMatcherRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let ids: Vec<&str> = self.matchers.iter().map(|m| m.provider_id()).collect();
        f.debug_struct("DocMatcherRegistry")
            .field("enabled", &self.enabled)
            .field("providers", &ids)
            .finish()
    }
}

impl Default for DocMatcherRegistry {
    fn default() -> Self {
        Self::from_config(&DocsConfig::default())
    }
}

impl DocMatcherRegistry {
    pub fn disabled() -> Self {
        Self {
            enabled: false,
            matchers: Vec::new(),
        }
    }

    pub fn from_config(cfg: &DocsConfig) -> Self {
        if !cfg.enabled {
            return Self::disabled();
        }
        let allow: Option<HashSet<String>> = (!cfg.providers.is_empty()).then(|| {
            cfg.providers
                .iter()
                .map(|p| p.trim().to_ascii_lowercase())
                .filter(|p| !p.is_empty())
                .collect()
        });
        let mut matchers: Vec<Arc<dyn DocLinkMatcher>> = Vec::new();
        for rule in &cfg.custom_domains {
            if let Some(m) = CustomDomainMatcher::from_config(rule) {
                if allow
                    .as_ref()
                    .is_none_or(|set| set.contains(m.provider_id()))
                {
                    matchers.push(Arc::new(m));
                }
            }
        }
        let builtins: [Arc<dyn DocLinkMatcher>; 7] = [
            Arc::new(FeishuMatcher),
            Arc::new(TencentDocMatcher),
            Arc::new(DingTalkMatcher),
            Arc::new(NotionMatcher),
            Arc::new(YuqueMatcher),
            Arc::new(GoogleDocsMatcher),
            Arc::new(ConfluenceMatcher),
        ];
        for m in builtins {
            if allow
                .as_ref()
                .is_none_or(|set| set.contains(m.provider_id()))
            {
                matchers.push(m);
            }
        }
        Self {
            enabled: !matchers.is_empty(),
            matchers,
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    pub fn match_url(&self, host: &str, segs: &[&str]) -> Option<MatchedDocLink> {
        if !self.enabled {
            return None;
        }
        for m in &self.matchers {
            if let Some(hit) = m.match_url(host, segs) {
                return Some(hit);
            }
        }
        None
    }

    pub(crate) fn extract_from_messages<'a>(
        &self,
        msgs: impl Iterator<Item = (usize, &'a TranscriptMessage)>,
    ) -> Vec<LinkedDocRef> {
        if !self.enabled {
            return Vec::new();
        }
        let mut acc: HashMap<(String, String, String, String), (LinkedDocRef, u8)> = HashMap::new();
        for (turn_idx, msg) in msgs {
            if msg.role == TranscriptRole::System || msg.kind == Some(TranscriptMessageKind::Plan) {
                continue;
            }
            if !msg.text.is_empty() {
                let visible = strip_fenced_code_blocks(&msg.text);
                if !visible.is_empty() {
                    scan_text_with_registry(self, &visible, turn_idx, &mut acc);
                }
            }
        }
        let mut out: Vec<LinkedDocRef> = acc.into_values().map(|(r, _)| r).collect();
        out.sort_by(|a, b| {
            b.last_turn_idx
                .cmp(&a.last_turn_idx)
                .then_with(|| b.mention_count.cmp(&a.mention_count))
                .then_with(|| a.url.cmp(&b.url))
        });
        out.truncate(MAX_LINKED_DOCS);
        out
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct LinkedDocsFold {
    registry_ptr: usize,
    acc: HashMap<(String, String, String, String), (LinkedDocRef, u8)>,
    scanned_turns: usize,
    cached: Vec<LinkedDocRef>,
    dirty: bool,
}

impl LinkedDocsFold {
    pub(crate) fn invalidate(&mut self) {
        self.acc.clear();
        self.scanned_turns = 0;
        self.cached.clear();
        self.dirty = true;
    }

    pub(crate) fn scanned_turns(&self) -> usize {
        self.scanned_turns
    }

    pub(crate) fn extract_incremental<'a>(
        &mut self,
        total_turns: usize,
        mut msg_at: impl FnMut(usize) -> &'a TranscriptMessage,
        reg: &DocMatcherRegistry,
    ) -> Vec<LinkedDocRef> {
        if !reg.enabled {
            return Vec::new();
        }
        let ptr = reg as *const DocMatcherRegistry as usize;
        if self.registry_ptr != ptr || self.dirty || self.scanned_turns > total_turns {
            self.acc.clear();
            self.cached.clear();
            self.scanned_turns = 0;
            self.registry_ptr = ptr;
            self.dirty = false;
        }
        if self.scanned_turns < total_turns {
            for turn_idx in self.scanned_turns..total_turns {
                let msg = msg_at(turn_idx);
                if msg.role == TranscriptRole::System
                    || msg.kind == Some(TranscriptMessageKind::Plan)
                {
                    continue;
                }
                if !msg.text.is_empty() {
                    let visible = strip_fenced_code_blocks(&msg.text);
                    if !visible.is_empty() {
                        scan_text_with_registry(reg, &visible, turn_idx, &mut self.acc);
                    }
                }
            }
            self.scanned_turns = total_turns;
            let mut out: Vec<LinkedDocRef> = self.acc.values().map(|(r, _)| r.clone()).collect();
            out.sort_by(|a, b| {
                b.last_turn_idx
                    .cmp(&a.last_turn_idx)
                    .then_with(|| b.mention_count.cmp(&a.mention_count))
                    .then_with(|| a.url.cmp(&b.url))
            });
            out.truncate(MAX_LINKED_DOCS);
            self.cached = out;
        }
        self.cached.clone()
    }
}

// ---------------------------------------------------------------------------
// Prose extraction + fenced code block stripping
// ---------------------------------------------------------------------------

fn is_valid_ascii_token(tok: &str, min_len: usize, max_len: usize) -> bool {
    (min_len..=max_len).contains(&tok.len())
        && tok
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn decode_url_slug(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut decoded_bytes = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                decoded_bytes.push((h << 4) | l);
                i += 3;
                continue;
            }
        }
        decoded_bytes.push(if bytes[i] == b'-' || bytes[i] == b'_' {
            b' '
        } else {
            bytes[i]
        });
        i += 1;
    }
    String::from_utf8_lossy(&decoded_bytes).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn looks_like_url(s: &str) -> bool {
    let low = s.trim().to_ascii_lowercase();
    low.starts_with("http://") || low.starts_with("https://") || low.contains("://")
}

fn is_generic_doc_label(s: &str) -> bool {
    let low = s.trim().to_ascii_lowercase();
    matches!(
        low.as_str(),
        "链接"
            | "文档"
            | "飞书文档"
            | "文档链接"
            | "飞书文档链接"
            | "云文档"
            | "云文档链接"
            | "文档地址"
            | "文档网址"
            | "链接地址"
            | "访问地址"
            | "访问链接"
            | "在线地址"
            | "在线链接"
            | "飞书链接"
            | "飞书地址"
            | "原文"
            | "原文链接"
            | "原链接"
            | "源文档"
            | "参考文档"
            | "参考链接"
            | "相关文档"
            | "目标文档"
            | "文档入口"
            | "入口链接"
            | "原文档"
            | "此文档"
            | "该文档"
            | "地址"
            | "网址"
            | "表格"
            | "飞书表格"
            | "多维表"
            | "多维表格"
            | "知识库"
            | "目录"
            | "文件夹"
            | "云文件"
            | "画板"
            | "幻灯片"
            | "妙记"
            | "腾讯文档"
            | "企微文档"
            | "企微"
            | "钉钉文档"
            | "钉钉"
            | "飞书"
            | "语雀"
            | "这里"
            | "点此查看"
            | "查看文档"
            | "打开文档"
            | "link"
            | "url"
            | "doc"
            | "docs"
            | "document"
            | "doc url"
            | "document url"
            | "doc link"
            | "document link"
            | "feishu link"
            | "lark link"
            | "notion"
            | "yuque"
            | "google"
            | "confluence"
            | "google doc"
            | "google docs"
            | "sheet"
            | "sheets"
            | "wiki"
            | "folder"
            | "base"
            | "board"
            | "slides"
            | "feishu"
            | "lark"
            | "here"
    )
}

fn is_generic_prompt_phrase(s: &str) -> bool {
    let t = s.trim();
    t.contains("看下")
        || t.contains("看看")
        || t.contains("打开")
        || t.starts_with("还有")
        || t.starts_with("请")
        || t.starts_with("帮我")
        || t.starts_with("这个")
        || matches!(t, "如下" | "见" | "详见" | "参考" | "地址" | "链接" | "url")
}

pub(crate) fn clean_extracted_title(raw: &str, max_chars: usize) -> Option<String> {
    let mut s = raw
        .replace(['\r', '\n', '\t'], " ")
        .trim()
        .trim_matches(|c| matches!(c, '*' | '_' | '`' | '"' | '\'' | '“' | '”' | '《' | '》'))
        .trim()
        .to_string();
    while s.contains("  ") {
        s = s.replace("  ", " ");
    }
    if s.is_empty() || looks_like_url(&s) || is_generic_doc_label(&s) {
        return None;
    }
    if s.chars().count() > max_chars {
        let mut truncated: String = s.chars().take(max_chars.saturating_sub(1)).collect();
        truncated.push('…');
        s = truncated;
    }
    Some(s)
}

fn extract_doc_title_near(text: &str, scheme_start: usize) -> Option<(String, u8)> {
    let line_start = text[..scheme_start].rfind('\n').map_or(0, |p| p + 1);
    let before = &text[line_start..scheme_start];

    // 1. Markdown `[Title](url)` or `[Title](<url>)`
    let md_inner_before = before
        .strip_suffix("](<")
        .or_else(|| before.strip_suffix("]("));
    if let Some(head) = md_inner_before {
        if let Some(open_sq) = head.rfind('[') {
            let candidate = &head[open_sq + 1..];
            if !candidate.contains(']') {
                if let Some(clean) = clean_extracted_title(candidate, 80) {
                    return Some((clean, 2));
                }
            }
        }
    }

    // 2. Immediate `《Title》` before URL on the same line
    if let Some(close_g) = before.rfind('》') {
        let tail_gap = &before[close_g + '》'.len_utf8()..];
        let gap_ok = tail_gap.chars().count() <= 16
            && tail_gap.chars().all(|c| {
                c.is_whitespace() || matches!(c, ':' | '：' | '-' | '*' | '`' | '[' | '(')
            });
        if gap_ok {
            if let Some(open_g) = before[..close_g].rfind('《') {
                let candidate = &before[open_g + '《'.len_utf8()..close_g];
                if let Some(clean) = clean_extracted_title(candidate, 80) {
                    if clean.chars().count() >= 2 && !is_generic_prompt_phrase(&clean) {
                        return Some((clean, 1));
                    }
                }
            }
        }
    }

    // 3. Inline `• **Title**：url` or `Title: url` before URL on the same line
    let trimmed_before = before.trim_end();
    if let Some(without_colon) = trimmed_before
        .strip_suffix('：')
        .or_else(|| trimmed_before.strip_suffix(':'))
    {
        let seg_start = without_colon
            .rfind(['|', ';', '；', '。', ','])
            .map_or(0, |p| {
                p + without_colon[p..].chars().next().map_or(1, char::len_utf8)
            });
        let mut seg = without_colon[seg_start..].trim();
        loop {
            let prev = seg;
            for bullet in ["- ", "* ", "• ", "+ "] {
                if let Some(rest) = seg.strip_prefix(bullet) {
                    seg = rest.trim_start();
                }
            }
            seg = seg
                .trim_matches(|c| matches!(c, '*' | '_' | '`' | '#' | ' '))
                .trim();
            if seg == prev {
                break;
            }
        }
        for pfx in [
            "文档：",
            "文档:",
            "飞书文档：",
            "飞书文档:",
            "参考：",
            "参考:",
        ] {
            if let Some(rest) = seg.strip_prefix(pfx) {
                seg = rest.trim();
            }
        }
        if let Some(clean) = clean_extracted_title(seg, 80) {
            let cnt = clean.chars().count();
            if (2..=60).contains(&cnt) && !is_generic_prompt_phrase(&clean) {
                return Some((clean, 1));
            }
        }
    }
    None
}

fn fence_marker(line: &str) -> Option<(u8, usize)> {
    let trimmed = line.trim_start_matches([' ', '\t']);
    let bytes = trimmed.as_bytes();
    let ch = *bytes.first()?;
    if ch != b'`' && ch != b'~' {
        return None;
    }
    let len = bytes.iter().take_while(|&&b| b == ch).count();
    (len >= 3).then_some((ch, len))
}

fn strip_fenced_code_blocks(text: &str) -> Cow<'_, str> {
    if !text.contains("```") && !text.contains("~~~") {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut active_fence: Option<(u8, usize)> = None;
    for line in text.split_inclusive('\n') {
        let stripped_nl = line.trim_end_matches(['\r', '\n']);
        if let Some((fch, flen)) = active_fence {
            if let Some((cch, clen)) = fence_marker(stripped_nl) {
                let rest = stripped_nl
                    .trim_start_matches([' ', '\t'])
                    .trim_start_matches(char::from(cch));
                if cch == fch && clen >= flen && rest.trim().is_empty() {
                    active_fence = None;
                }
            }
            continue;
        }
        if let Some((fch, flen)) = fence_marker(stripped_nl) {
            active_fence = Some((fch, flen));
            continue;
        }
        out.push_str(line);
    }
    Cow::Owned(out)
}

fn scan_text_with_registry(
    registry: &DocMatcherRegistry,
    text: &str,
    turn_idx: usize,
    acc: &mut HashMap<(String, String, String, String), (LinkedDocRef, u8)>,
) {
    if !text.contains("://") {
        return;
    }
    let bytes = text.as_bytes();
    for (colon_idx, _) in text.match_indices("://") {
        let scheme_start = if colon_idx >= 5
            && bytes[colon_idx - 5..colon_idx].eq_ignore_ascii_case(b"https")
        {
            colon_idx - 5
        } else if colon_idx >= 4 && bytes[colon_idx - 4..colon_idx].eq_ignore_ascii_case(b"http") {
            colon_idx - 4
        } else {
            continue;
        };
        if scheme_start > 0 && bytes[scheme_start - 1].is_ascii_alphanumeric() {
            continue;
        }
        let after_scheme = colon_idx + 3;
        let mut url_end = after_scheme;
        while url_end < bytes.len() {
            let b = bytes[url_end];
            if !b.is_ascii()
                || b <= 0x20
                || b == 0x7F
                || matches!(b, b')' | b']' | b'>' | b'"' | b'\'' | b'`' | b'<')
            {
                break;
            }
            url_end += 1;
        }
        while url_end > after_scheme
            && matches!(bytes[url_end - 1], b'.' | b',' | b';' | b':' | b'!' | b'?')
        {
            url_end -= 1;
        }
        if url_end <= after_scheme {
            continue;
        }
        let rest = &text[after_scheme..url_end];
        let (authority, path_and_query) = match rest.find(['/', '?', '#']) {
            Some(pos) => (&rest[..pos], &rest[pos..]),
            None => (rest, ""),
        };
        let host = authority
            .split(':')
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        let path_only = path_and_query.split(['?', '#']).next().unwrap_or("");
        let segs: Vec<&str> = path_only.split('/').filter(|s| !s.is_empty()).collect();
        let Some(matched) = registry.match_url(&host, &segs) else {
            continue;
        };
        let mut extracted = extract_doc_title_near(text, scheme_start)
            .filter(|(t, _)| !t.eq_ignore_ascii_case(&matched.token));
        if extracted.is_none() {
            if let Some(ref url_t) = matched.url_title {
                if !url_t.eq_ignore_ascii_case(&matched.token) {
                    extracted = Some((url_t.clone(), 0));
                }
            }
        }
        let key = (
            matched.provider.clone(),
            matched.host.clone(),
            matched.kind.clone(),
            matched.token.clone(),
        );
        match acc.get_mut(&key) {
            Some((existing, strength)) => {
                existing.last_turn_idx = existing.last_turn_idx.max(turn_idx);
                existing.mention_count = existing.mention_count.saturating_add(1);
                if let Some((new_title, new_strength)) = extracted {
                    if new_strength > *strength || existing.title.is_none() {
                        existing.title = Some(new_title);
                        *strength = new_strength;
                    }
                }
            }
            None => {
                let (title, strength) = match extracted {
                    Some((t, s)) => (Some(t), s),
                    None => (None, 0),
                };
                acc.insert(
                    key,
                    (
                        LinkedDocRef {
                            url: matched.url,
                            provider: matched.provider,
                            provider_label: matched.provider_label,
                            kind: matched.kind,
                            token: matched.token,
                            title,
                            last_turn_idx: turn_idx,
                            mention_count: 1,
                            resolvable: false,
                        },
                        strength,
                    ),
                );
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Opt-in async DocTitleResolver + bounded cache
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct FeishuLarkCliResolver {
    pub lark_cli: String,
    pub profile: Option<String>,
}

impl DocTitleResolver for FeishuLarkCliResolver {
    fn provider_id(&self) -> &str {
        "feishu"
    }

    fn can_resolve(&self, doc: &LinkedDocRef) -> bool {
        if doc.provider != "feishu" || !is_valid_ascii_token(&doc.token, 8, 64) {
            return false;
        }
        match doc.kind.as_str() {
            // Only `/docx/` URLs support `/open-apis/docx/v1/documents/{id}` (legacy `/docs/` does not).
            "doc" => doc.url.contains("/docx/"),
            "wiki" | "sheet" | "base" => true,
            _ => false,
        }
    }

    fn fetch_title<'a>(&'a self, doc: &'a LinkedDocRef) -> BoxFuture<'a, Option<String>> {
        Box::pin(async move {
            let cli = self.lark_cli.trim();
            if cli.is_empty() || !self.can_resolve(doc) {
                return None;
            }
            let mut cmd = Command::new(cli);
            cmd.kill_on_drop(true);
            if let Some(ref p) = self.profile {
                let trimmed = p.trim();
                if !trimmed.is_empty() {
                    cmd.args(["--profile", trimmed]);
                }
            }
            let tok = &doc.token;
            match doc.kind.as_str() {
                "doc" => {
                    cmd.args([
                        "api",
                        "GET",
                        &format!("/open-apis/docx/v1/documents/{tok}"),
                        "--as",
                        "user",
                    ]);
                }
                "wiki" => {
                    let params_json = serde_json::json!({ "token": tok }).to_string();
                    cmd.args([
                        "api",
                        "GET",
                        "/open-apis/wiki/v2/spaces/get_node",
                        "--params",
                        &params_json,
                        "--as",
                        "user",
                    ]);
                }
                "sheet" => {
                    cmd.args([
                        "api",
                        "GET",
                        &format!("/open-apis/sheets/v3/spreadsheets/{tok}"),
                        "--as",
                        "user",
                    ]);
                }
                "base" => {
                    cmd.args([
                        "api",
                        "GET",
                        &format!("/open-apis/bitable/v1/apps/{tok}"),
                        "--as",
                        "user",
                    ]);
                }
                _ => return None,
            }
            let out = tokio::time::timeout(
                std::time::Duration::from_secs(DOC_TITLE_FETCH_TIMEOUT_SECS),
                cmd.output(),
            )
            .await
            .ok()?
            .ok()?;
            if !out.status.success() {
                return None;
            }
            let stdout = String::from_utf8_lossy(&out.stdout);
            parse_feishu_doc_title_json(&doc.kind, &stdout)
        })
    }
}

pub(crate) fn parse_feishu_doc_title_json(kind: &str, stdout: &str) -> Option<String> {
    let trimmed = stdout.trim();
    let val: Value = serde_json::from_str(trimmed)
        .or_else(|_| {
            let start = trimmed.find('{').ok_or(())?;
            serde_json::from_str(&trimmed[start..]).map_err(|_| ())
        })
        .ok()?;
    if val.get("ok").and_then(Value::as_bool) == Some(false) {
        return None;
    }
    if val
        .get("code")
        .and_then(Value::as_i64)
        .is_some_and(|c| c != 0)
    {
        return None;
    }
    let data = val.get("data").unwrap_or(&val);
    let raw = match kind {
        "doc" | "docx" => data
            .get("document")
            .or_else(|| val.get("document"))
            .and_then(|d| d.get("title")),
        "wiki" => data
            .get("node")
            .or_else(|| val.get("node"))
            .and_then(|n| n.get("title")),
        "sheet" | "sheets" => data
            .get("spreadsheet")
            .or_else(|| val.get("spreadsheet"))
            .and_then(|s| s.get("title")),
        "base" => data
            .get("app")
            .or_else(|| val.get("app"))
            .and_then(|a| a.get("name")),
        _ => None,
    }?;
    clean_extracted_title(raw.as_str()?, 120)
}

#[derive(Debug, Clone)]
struct CachedDocTitle {
    title: Option<String>,
    fetched_ms: u64,
    in_flight: bool,
}

#[derive(Debug)]
pub(crate) struct DocTitleCache {
    entries: Mutex<HashMap<String, CachedDocTitle>>,
    sem: Arc<tokio::sync::Semaphore>,
}

impl Default for DocTitleCache {
    fn default() -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
            sem: Arc::new(tokio::sync::Semaphore::new(2)),
        }
    }
}

impl DocTitleCache {
    pub(crate) fn apply_and_collect_missing(
        &self,
        docs: &mut [LinkedDocRef],
        resolvers: &[Arc<dyn DocTitleResolver>],
        now_ms: u64,
    ) -> Vec<(Arc<dyn DocTitleResolver>, LinkedDocRef)> {
        let mut missing = Vec::new();
        let mut seen_keys = HashSet::new();
        let mut guard = self.entries.lock().unwrap_or_else(|p| p.into_inner());
        for doc in docs.iter_mut() {
            if doc.title.is_some() {
                doc.resolvable = false;
                continue;
            }
            let Some(resolver) = resolvers
                .iter()
                .find(|r| r.provider_id() == doc.provider && r.can_resolve(doc))
                .cloned()
            else {
                doc.resolvable = false;
                continue;
            };
            let key = format!("{}:{}:{}", doc.provider, doc.kind, doc.token);
            if let Some(cached) = guard.get(&key) {
                if cached.in_flight {
                    doc.resolvable = true;
                    continue;
                }
                let ttl = if cached.title.is_some() {
                    DOC_TITLE_POS_TTL_MS
                } else {
                    DOC_TITLE_NEG_TTL_MS
                };
                if now_ms.saturating_sub(cached.fetched_ms) < ttl {
                    if let Some(ref t) = cached.title {
                        doc.title = Some(t.clone());
                    }
                    doc.resolvable = false;
                    continue;
                }
            }
            if missing.len() < DOC_TITLE_RESOLVE_BATCH && seen_keys.insert(key.clone()) {
                if guard.len() >= DOC_TITLE_CACHE_CAP && !guard.contains_key(&key) {
                    evict_oldest_doc_title(&mut guard);
                }
                guard.insert(
                    key,
                    CachedDocTitle {
                        title: None,
                        fetched_ms: now_ms,
                        in_flight: true,
                    },
                );
                doc.resolvable = true;
                missing.push((resolver, doc.clone()));
            } else {
                doc.resolvable = false;
            }
        }
        missing
    }

    pub(crate) fn spawn_resolve_missing(
        self: &Arc<Self>,
        jobs: Vec<(Arc<dyn DocTitleResolver>, LinkedDocRef)>,
    ) {
        if jobs.is_empty() {
            return;
        }
        for (resolver, doc) in jobs {
            let cache = Arc::clone(self);
            tokio::spawn(async move {
                struct InFlightClear {
                    cache: Arc<DocTitleCache>,
                    key: String,
                    done: bool,
                }
                impl Drop for InFlightClear {
                    fn drop(&mut self) {
                        if !self.done {
                            let mut guard =
                                self.cache.entries.lock().unwrap_or_else(|p| p.into_inner());
                            if let Some(entry) = guard.get_mut(&self.key) {
                                entry.in_flight = false;
                            }
                        }
                    }
                }
                let key = format!("{}:{}:{}", doc.provider, doc.kind, doc.token);
                let mut reset_guard = InFlightClear {
                    cache: Arc::clone(&cache),
                    key: key.clone(),
                    done: false,
                };
                let Ok(_permit) = cache.sem.clone().acquire_owned().await else {
                    return;
                };
                let fetched = resolver.fetch_title(&doc).await;
                let now_ms = starfane_proto::id::now_ms();
                let mut guard = cache.entries.lock().unwrap_or_else(|p| p.into_inner());
                if guard.len() >= DOC_TITLE_CACHE_CAP && !guard.contains_key(&key) {
                    evict_oldest_doc_title(&mut guard);
                }
                guard.insert(
                    key,
                    CachedDocTitle {
                        title: fetched,
                        fetched_ms: now_ms,
                        in_flight: false,
                    },
                );
                reset_guard.done = true;
            });
        }
    }
}

fn evict_oldest_doc_title(map: &mut HashMap<String, CachedDocTitle>) {
    if let Some(oldest_key) = map
        .iter()
        .filter(|(_, v)| !v.in_flight)
        .min_by_key(|(_, v)| v.fetched_ms)
        .map(|(k, _)| k.clone())
    {
        map.remove(&oldest_key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_msg(
        role: TranscriptRole,
        kind: Option<TranscriptMessageKind>,
        text: &str,
    ) -> TranscriptMessage {
        TranscriptMessage {
            role,
            text: text.into(),
            thought: None,
            ts_ms: Some(1000),
            tools: Vec::new(),
            kind,
            delegation: None,
            model: None,
            effort: None,
        }
    }

    #[test]
    fn extractor_supports_all_7_builtin_providers_and_filters_noise() {
        let reg = DocMatcherRegistry::default();
        let msgs = [
            mk_msg(
                TranscriptRole::User,
                None,
                "https://anyverse.feishu.cn/docx/NbbJdFUcXouuyFxcUSocZmfenrb?from=from_copylink你先看下这个，还有https://anyverse.feishu.cn/docx/EKVjdiDfMonnwoxFQF6cT2fUnFg?from=from_copylink\n\
                 参考《采集操作规范》：https://foo.larkoffice.com/wiki/WkAbCdEfGhIj123\n\
                 腾讯文档：https://docs.qq.com/sheet/DRXl0Y2p0SHZ3c2hF?tab=BB08J2\n\
                 企微文档：https://doc.weixin.qq.com/doc/e3_AbCdEfGh1234\n\
                 钉钉：https://alidocs.dingtalk.com/i/nodes/EpvYDGJ7rNe6Y1K9\n\
                 Notion: https://www.notion.so/teamspace/Q4-Release-Runbook-0123456789abcdef0123456789abcdef?pvs=4\n\
                 语雀: https://www.yuque.com/starfane/eng-handbook/arch-v2#section\n\
                 Google: https://docs.google.com/document/u/0/d/1BxiMVs0XRA5nFMdKvBdBZjgmUUqptlbs74OgvE2upms/edit\n\
                 Confluence: https://acme.atlassian.net/wiki/spaces/ENG/pages/12345678/Deploy+Playbook\n\
                 忽略授权 https://accounts.feishu.cn/oauth/v3/token 与 https://open.feishu.cn/app/cli_1234567890 和 https://foo.feishu.cn/wiki/settings 和 https://www.notion.so/pricing",
            ),
            mk_msg(
                TranscriptRole::System,
                None,
                "[后台任务] 忽略系统日志里的 https://acme.feishu.cn/docx/SysOnly123456",
            ),
            mk_msg(
                TranscriptRole::Assistant,
                Some(TranscriptMessageKind::Plan),
                "Plan handoff only: https://acme.feishu.cn/docx/PlanOnly123456",
            ),
            TranscriptMessage {
                role: TranscriptRole::Assistant,
                text: "文档：[ARX5 拖动示教采集 · 采集员图文手册](https://anyverse.feishu.cn/docx/EKVjdiDfMonnwoxFQF6cT2fUnFg)\n\
                       表格：https://acme.larksuite.com/sheets/Sht1234567890?sheet=abc\n\
                       多维表：[任务排期](https://acme.feishu.cn/bitable/Bas9876543210)\n\
                       目录：https://acme.feishu.cn/drive/folder/Fld1234567890\n\
                       画板查看：https://acme.feishu.cn/board/Brd1234567890\n\
                       ```rust\nlet sample = \"https://acme.feishu.cn/docx/CodeFence12345\";\n```\n\
                       ~~~\nhttps://acme.feishu.cn/wiki/TildeFence12345\n~~~"
                    .into(),
                ts_ms: Some(2000),
                thought: None,
                tools: vec!["run_command https://acme.feishu.cn/docx/ToolOnly123456".into()],
                kind: Some(TranscriptMessageKind::Final),
                delegation: None,
                model: None,
                effort: None,
            },
        ];

        let extracted = reg.extract_from_messages(msgs.iter().enumerate());
        assert_eq!(
            extracted.len(),
            14,
            "unexpected extracted docs: {extracted:?}"
        );

        let by_key: HashMap<(&str, &str), &LinkedDocRef> = extracted
            .iter()
            .map(|d| ((d.provider.as_str(), d.token.as_str()), d))
            .collect();

        // Exclusions
        assert!(!by_key.contains_key(&("feishu", "SysOnly123456")));
        assert!(!by_key.contains_key(&("feishu", "PlanOnly123456")));
        assert!(!by_key.contains_key(&("feishu", "ToolOnly123456")));
        assert!(!by_key.contains_key(&("feishu", "CodeFence12345")));
        assert!(!by_key.contains_key(&("feishu", "TildeFence12345")));

        // Feishu bare glued CJK + cross-turn title merge + generic prefix clearing
        let bare = by_key[&("feishu", "NbbJdFUcXouuyFxcUSocZmfenrb")];
        assert_eq!(
            bare.url,
            "https://anyverse.feishu.cn/docx/NbbJdFUcXouuyFxcUSocZmfenrb"
        );
        assert_eq!(bare.title, None);
        assert_eq!(bare.kind, "doc");
        assert!(!bare.resolvable);

        let merged = by_key[&("feishu", "EKVjdiDfMonnwoxFQF6cT2fUnFg")];
        assert_eq!(
            merged.title.as_deref(),
            Some("ARX5 拖动示教采集 · 采集员图文手册")
        );
        assert_eq!(merged.last_turn_idx, 3);
        assert_eq!(merged.mention_count, 2);

        assert_eq!(
            by_key[&("feishu", "WkAbCdEfGhIj123")].title.as_deref(),
            Some("采集操作规范")
        );
        assert_eq!(by_key[&("feishu", "Sht1234567890")].kind, "sheet");
        assert_eq!(by_key[&("feishu", "Sht1234567890")].title, None);
        assert_eq!(by_key[&("feishu", "Bas9876543210")].kind, "base");
        assert_eq!(by_key[&("feishu", "Fld1234567890")].kind, "folder");
        assert_eq!(by_key[&("feishu", "Brd1234567890")].kind, "board");

        // Multi-provider assertions
        let tencent_sheet = by_key[&("tencent", "DRXl0Y2p0SHZ3c2hF")];
        assert_eq!(tencent_sheet.kind, "sheet");
        assert_eq!(
            tencent_sheet.url,
            "https://docs.qq.com/sheet/DRXl0Y2p0SHZ3c2hF"
        );
        assert_eq!(tencent_sheet.title, None);

        let wecom_doc = by_key[&("tencent", "e3_AbCdEfGh1234")];
        assert_eq!(wecom_doc.kind, "doc");

        let ding = by_key[&("dingtalk", "EpvYDGJ7rNe6Y1K9")];
        assert_eq!(ding.kind, "doc");
        assert_eq!(ding.title, None);

        let notion = by_key[&("notion", "0123456789abcdef0123456789abcdef")];
        assert_eq!(notion.kind, "doc");
        assert_eq!(notion.title.as_deref(), Some("Q4 Release Runbook"));

        let yuque = by_key[&("yuque", "starfane/eng-handbook/arch-v2")];
        assert_eq!(yuque.kind, "wiki");
        assert_eq!(yuque.title.as_deref(), Some("eng-handbook/arch-v2"));

        let google = by_key[&("google", "1BxiMVs0XRA5nFMdKvBdBZjgmUUqptlbs74OgvE2upms")];
        assert_eq!(google.kind, "doc");
        assert_eq!(
            google.url,
            "https://docs.google.com/document/d/1BxiMVs0XRA5nFMdKvBdBZjgmUUqptlbs74OgvE2upms"
        );
        assert_eq!(google.title, None);

        let conf = by_key[&("confluence", "12345678")];
        assert_eq!(conf.kind, "wiki");
        assert_eq!(conf.title.as_deref(), Some("Deploy Playbook"));
    }

    #[test]
    fn custom_domains_allowlist_and_disabled_config_work() {
        let msgs = [mk_msg(
            TranscriptRole::Assistant,
            Some(TranscriptMessageKind::Final),
            "看下内网文档 https://wiki.corp.internal/wiki/design-v1 和飞书 https://acme.feishu.cn/docx/TokAbc123456 和 Notion https://www.notion.so/Page-0123456789abcdef0123456789abcdef",
        )];

        // Custom domain wildcard + allowlist
        let cfg_allow = DocsConfig {
            enabled: true,
            providers: vec!["corp_wiki".into(), "notion".into()],
            custom_domains: vec![CustomDocDomainConfig {
                provider: "corp_wiki".into(),
                host: "*.corp.internal".into(),
                path_prefix: "/wiki".into(),
                kind: "wiki".into(),
                label: "内网 Wiki".into(),
            }],
            feishu_resolver: Default::default(),
        };
        let reg_allow = DocMatcherRegistry::from_config(&cfg_allow);
        let docs = reg_allow.extract_from_messages(msgs.iter().enumerate());
        assert_eq!(docs.len(), 2);
        assert!(docs.iter().all(|d| d.provider != "feishu"));
        let corp = docs.iter().find(|d| d.provider == "corp_wiki").unwrap();
        assert_eq!(corp.provider_label.as_deref(), Some("内网 Wiki"));
        assert_eq!(corp.kind, "wiki");
        assert_eq!(corp.token, "design-v1");
        assert_eq!(corp.title.as_deref(), Some("design v1"));

        // Disabled [docs]
        let cfg_off = DocsConfig {
            enabled: false,
            ..Default::default()
        };
        let reg_off = DocMatcherRegistry::from_config(&cfg_off);
        assert!(!reg_off.is_enabled());
        assert!(reg_off
            .extract_from_messages(msgs.iter().enumerate())
            .is_empty());
    }

    #[test]
    fn title_cache_and_resolvable_flag_depend_on_active_resolvers() {
        let reg = DocMatcherRegistry::default();
        let placeholder_msgs = [mk_msg(
            TranscriptRole::Assistant,
            None,
            "见 [VElEd5ENtohRUoxNIIzcPDY5nPk](https://acme.feishu.cn/docx/VElEd5ENtohRUoxNIIzcPDY5nPk) 、\
             [文档链接](https://acme.feishu.cn/docx/H4Wodalg4oOUDtxppCHc49Gvnrb) 、\
             • **飞书链接**：https://acme.feishu.cn/docx/BulletBoldLink1",
        )];
        let mut p_docs = reg.extract_from_messages(placeholder_msgs.iter().enumerate());
        assert_eq!(p_docs.len(), 3);
        assert!(p_docs.iter().all(|d| d.title.is_none()));

        // Without active resolvers, `resolvable` MUST stay false so UI never polls!
        let cache = DocTitleCache::default();
        let missing_no_resolver = cache.apply_and_collect_missing(&mut p_docs, &[], 1_000);
        assert!(missing_no_resolver.is_empty());
        assert!(p_docs.iter().all(|d| !d.resolvable));

        // With FeishuLarkCliResolver enabled, docx items become resolvable once and suppressed while in_flight.
        let resolvers: Vec<Arc<dyn DocTitleResolver>> = vec![Arc::new(FeishuLarkCliResolver {
            lark_cli: "lark-cli".into(),
            profile: Some("work".into()),
        })];
        let mut docs = vec![
            LinkedDocRef {
                url: "https://acme.feishu.cn/docx/TokAbc123456".into(),
                provider: "feishu".into(),
                provider_label: None,
                kind: "doc".into(),
                token: "TokAbc123456".into(),
                title: None,
                last_turn_idx: 0,
                mention_count: 1,
                resolvable: false,
            },
            LinkedDocRef {
                url: "https://docs.qq.com/doc/DQQ123456".into(),
                provider: "tencent".into(),
                provider_label: None,
                kind: "doc".into(),
                token: "DQQ123456".into(),
                title: None,
                last_turn_idx: 0,
                mention_count: 1,
                resolvable: false,
            },
        ];
        let missing1 = cache.apply_and_collect_missing(&mut docs, &resolvers, 1_000);
        assert_eq!(missing1.len(), 1);
        assert_eq!(missing1[0].1.token, "TokAbc123456");
        assert!(docs[0].resolvable);
        assert!(!docs[1].resolvable);

        // Second pass while in_flight stays resolvable=true but returns 0 new jobs.
        let missing2 = cache.apply_and_collect_missing(&mut docs, &resolvers, 1_100);
        assert!(missing2.is_empty());
        assert!(docs[0].resolvable);

        // Verify Feishu JSON parser handles notice prefixes and all 4 kinds cleanly.
        assert_eq!(
            parse_feishu_doc_title_json(
                "doc",
                r#"[lark-cli] [WARN] proxy
{"ok":true,"data":{"document":{"document_id":"EKV","title":"ARX5 采集手册"}}}"#
            )
            .as_deref(),
            Some("ARX5 采集手册")
        );
        assert_eq!(
            parse_feishu_doc_title_json(
                "wiki",
                r#"{"ok":true,"data":{"node":{"title":"Wiki 规范"}}}"#
            )
            .as_deref(),
            Some("Wiki 规范")
        );
        assert_eq!(
            parse_feishu_doc_title_json(
                "sheet",
                r#"{"ok":true,"data":{"spreadsheet":{"title":"排期表"}}}"#
            )
            .as_deref(),
            Some("排期表")
        );
        assert_eq!(
            parse_feishu_doc_title_json("base", r#"{"ok":true,"data":{"app":{"name":"追踪表"}}}"#)
                .as_deref(),
            Some("追踪表")
        );
    }
}
