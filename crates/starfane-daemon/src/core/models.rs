//! Available model & reasoning-effort catalog per agent (`GET /api/models`),
//! discovered from local CLI configs (`~/.claude/settings.json`, `~/.codex/config.toml`,
//! `agy models`, `~/.gemini/antigravity-cli/settings.json`, and read-only
//! `~/.cc-switch/cc-switch.db`) with graceful built-in fallbacks.
//!
//! For AGY, effort-suffixed variants (`gemini-4-neon-low/medium/high/xhigh`) are
//! aggregated into a single base model entry (`gemini-4-neon`) carrying its exact
//! supported `efforts` array, while fixed-configuration models (`Orchestrator (*)`)
//! report `efforts: []`.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;

const EFFORT_ORDER: [&str; 8] = [
    "off",
    "low",
    "medium",
    "high",
    "xhigh",
    "max",
    "ultra",
    "persistent",
];
const CLAUDE_EFFORTS: [&str; 4] = ["low", "medium", "high", "max"];
const CODEX_EFFORTS: [&str; 7] = [
    "low",
    "medium",
    "high",
    "xhigh",
    "max",
    "ultra",
    "persistent",
];
const CODEX_SPEED_ORDER: [&str; 2] = ["fast", "ultrafast"];
const AGY_DEFAULT_EFFORTS: [&str; 4] = ["low", "medium", "high", "xhigh"];
const AGY_MODELS_SUBPROCESS_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(12);
const DSH_EFFORTS: [&str; 4] = ["off", "low", "high", "max"];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelOption {
    pub id: String,
    pub label: String,
    #[serde(default)]
    pub efforts: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub speed_tiers: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_effort: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentModelCatalog {
    pub default: String,
    pub default_effort: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_speed_tier: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_orchestrator: Option<starfane_proto::AgyOrchestratorConfig>,
    pub efforts: Vec<String>,
    pub models: Vec<ModelOption>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelCatalog {
    pub claude: AgentModelCatalog,
    pub codex: AgentModelCatalog,
    pub agy: AgentModelCatalog,
    pub dsh: AgentModelCatalog,
}

/// Pure built-in model catalog with zero CLI invocations or filesystem reads
/// (safe fallback for SSH-only, offline, or non-supporting remote hosts).
pub fn builtin_model_catalog() -> ModelCatalog {
    ModelCatalog {
        claude: build_claude_catalog(None, &[]),
        codex: build_codex_catalog(None, &[]),
        agy: build_agy_catalog(None, "", &[]),
        dsh: build_dsh_catalog(None, &[]),
    }
}

/// Discover the local model catalog for all coding agents. Never fails; missing CLIs
/// or config files fall back to curated defaults.
#[allow(dead_code)]
pub fn discover_model_catalog(agy_bin: &str) -> ModelCatalog {
    discover_model_catalog_with_status(agy_bin).0
}

/// Discover the local model catalog and report whether `agy models` returned live CLI entries
/// (`true`) rather than falling back to `builtin_agy_models()` (`false`).
pub(crate) fn discover_model_catalog_with_status(agy_bin: &str) -> (ModelCatalog, bool) {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let cc_models = home
        .as_deref()
        .map(read_recent_cc_switch_models)
        .unwrap_or_default();

    let claude = build_claude_catalog(home.as_deref(), &cc_models.claude);
    let codex = build_codex_catalog(home.as_deref(), &cc_models.codex);
    let (agy, agy_live_ok) =
        build_agy_catalog_with_status(home.as_deref(), agy_bin, &cc_models.agy);
    let dsh = build_dsh_catalog(home.as_deref(), &cc_models.dsh);

    (
        ModelCatalog {
            claude,
            codex,
            agy,
            dsh,
        },
        agy_live_ok,
    )
}

/// Fast mtime+length fingerprint of local agent model-catalog config/cache files (and the `agy`
/// binary itself) so newly released models or CLI upgrades invalidate cache immediately while
/// avoiding redundant `agy models` cold-start subprocess invocations.
pub(crate) fn local_model_catalog_fingerprint(
    home: Option<&Path>,
    agy_bin: Option<&str>,
) -> Vec<(u64, u64)> {
    let meta_sig = |p: &Path| -> (u64, u64) {
        match std::fs::metadata(p) {
            Ok(m) => {
                let mtime_ns = m
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_nanos().min(u128::from(u64::MAX)) as u64)
                    .unwrap_or(0);
                (mtime_ns, m.len())
            }
            Err(_) => (0, 0),
        }
    };
    let mut out = Vec::with_capacity(10);
    if let Some(h) = home {
        const REL_PATHS: [&str; 7] = [
            ".codex/models_cache.json",
            ".codex/config.toml",
            ".gemini/antigravity-cli/settings.json",
            ".claude/settings.json",
            ".dsh/.credentials.yaml",
            ".dsh/profiles/desktop/cordis.patch.yml",
            ".dsh/profiles/acp/cordis.patch.yml",
        ];
        for rel in REL_PATHS {
            out.push(meta_sig(&h.join(rel)));
        }
        let custom_codex_sig = std::fs::read_to_string(h.join(".codex/config.toml"))
            .ok()
            .and_then(|cfg| resolve_codex_custom_catalog_path(h, &cfg))
            .map(|p| meta_sig(&p))
            .unwrap_or((0, 0));
        out.push(custom_codex_sig);
    }
    if let Some(bin) = agy_bin.map(str::trim).filter(|s| !s.is_empty()) {
        out.push(meta_sig(Path::new(bin)));
    }
    out
}

fn is_internal_placeholder_model(raw: &str) -> bool {
    let clean = raw.trim();
    clean.is_empty()
        || clean == "<synthetic>"
        || clean == "codex-auto-review"
        || clean == "gemini-flash-worker-agy"
        || clean.contains("-tiered-")
        || clean.starts_with("MODEL_PLACEHOLDER")
}

/// Merge model IDs observed in live/suspended Starfane sessions on the same host into `cat`
/// so newly released models already running in terminals immediately appear in pickers.
pub(crate) fn merge_observed_session_models(
    cat: &mut ModelCatalog,
    observed: &[(starfane_proto::AgentKind, String)],
) {
    for (agent, raw) in observed {
        let clean = raw.trim();
        if is_internal_placeholder_model(clean) {
            continue;
        }
        match agent {
            starfane_proto::AgentKind::Codex => {
                if !cat
                    .codex
                    .models
                    .iter()
                    .any(|m| m.id.eq_ignore_ascii_case(clean))
                {
                    cat.codex.models.push(ModelOption {
                        id: clean.to_string(),
                        label: codex_human_label(clean, None),
                        efforts: str_vec(&CODEX_EFFORTS),
                        speed_tiers: str_vec(codex_fallback_speed_tiers(clean)),
                        default_effort: None,
                    });
                }
            }
            starfane_proto::AgentKind::Claude => {
                if !cat
                    .claude
                    .models
                    .iter()
                    .any(|m| m.id.eq_ignore_ascii_case(clean))
                {
                    cat.claude.models.push(ModelOption {
                        id: clean.to_string(),
                        label: clean.to_string(),
                        efforts: str_vec(&CLAUDE_EFFORTS),
                        speed_tiers: Vec::new(),
                        default_effort: None,
                    });
                }
            }
            starfane_proto::AgentKind::Agy => {
                let norm = starfane_adapters::normalize_agy_model_id_for_cli(clean);
                let (base_raw, eff) = split_agy_id_effort(&norm);
                let canon = canonical_agy_base_id_and_label(base_raw);
                let base = canon.map(|(id, _)| id).unwrap_or(base_raw);
                let label = canon.map(|(_, lbl)| lbl).unwrap_or(base_raw);
                if !base.is_empty()
                    && !cat
                        .agy
                        .models
                        .iter()
                        .any(|m| m.id.eq_ignore_ascii_case(base))
                {
                    let mut effs = if starfane_adapters::is_fixed_effort_agy_model(base) {
                        Vec::new()
                    } else {
                        str_vec(&AGY_DEFAULT_EFFORTS)
                    };
                    if let Some(e) = eff {
                        if !starfane_adapters::is_fixed_effort_agy_model(base)
                            && !effs.iter().any(|x| x == e)
                        {
                            effs.push(e.to_string());
                            sort_efforts_canonical(&mut effs);
                        }
                    }
                    cat.agy.models.push(ModelOption {
                        id: base.to_string(),
                        label: label.to_string(),
                        efforts: effs,
                        speed_tiers: Vec::new(),
                        default_effort: None,
                    });
                }
            }
            starfane_proto::AgentKind::Dsh => {
                if !cat.dsh.models.iter().any(|m| {
                    m.id.eq_ignore_ascii_case(clean)
                        || m.label.eq_ignore_ascii_case(clean)
                        || dsh_base_label(&m.label).eq_ignore_ascii_case(clean)
                        || m.id
                            .split_once('/')
                            .is_some_and(|(_, bare)| bare.eq_ignore_ascii_case(clean))
                }) {
                    cat.dsh.models.push(ModelOption {
                        id: clean.to_string(),
                        label: clean.to_string(),
                        efforts: str_vec(&DSH_EFFORTS),
                        speed_tiers: Vec::new(),
                        default_effort: None,
                    });
                }
            }
            starfane_proto::AgentKind::Shell => {}
        }
    }
}

#[derive(Clone, Default)]
struct RecentCcModels {
    claude: Vec<String>,
    codex: Vec<String>,
    agy: Vec<String>,
    dsh: Vec<String>,
}

type CcSwitchCacheKey = (PathBuf, (u128, u64), (u128, u64));

struct CcSwitchCacheEntry {
    key: CcSwitchCacheKey,
    models: RecentCcModels,
}

static CC_SWITCH_MODELS_CACHE: std::sync::OnceLock<std::sync::Mutex<Option<CcSwitchCacheEntry>>> =
    std::sync::OnceLock::new();

fn file_mtime_len_sig(path: &Path) -> (u128, u64) {
    match std::fs::metadata(path) {
        Ok(m) if m.is_file() => {
            let mtime_ns = m
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            (mtime_ns, m.len())
        }
        _ => (0, 0),
    }
}

fn read_recent_cc_switch_models(home: &Path) -> RecentCcModels {
    let db = home.join(".cc-switch/cc-switch.db");
    if !db.is_file() {
        return RecentCcModels::default();
    }
    let mut wal_os = db.as_os_str().to_os_string();
    wal_os.push("-wal");
    let key: CcSwitchCacheKey = (
        db.clone(),
        file_mtime_len_sig(&db),
        file_mtime_len_sig(Path::new(&wal_os)),
    );
    let cache = CC_SWITCH_MODELS_CACHE.get_or_init(|| std::sync::Mutex::new(None));
    if let Ok(guard) = cache.lock() {
        if let Some(ref entry) = *guard {
            if entry.key == key {
                return entry.models.clone();
            }
        }
    }

    let flags =
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = match rusqlite::Connection::open_with_flags(&db, flags) {
        Ok(c) => c,
        Err(_) => return RecentCcModels::default(),
    };
    let _ = conn.busy_timeout(std::time::Duration::from_millis(50));
    let sql = "SELECT app_type, model, MAX(created_at) AS ts FROM proxy_request_logs WHERE model IS NOT NULL AND model != '' GROUP BY app_type, model ORDER BY ts DESC LIMIT 60;";
    let mut res = RecentCcModels::default();
    if let Ok(mut stmt) = conn.prepare(sql) {
        if let Ok(rows) = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0).unwrap_or_default(),
                r.get::<_, String>(1).unwrap_or_default(),
            ))
        }) {
            for row in rows.flatten() {
                let app = row.0.as_str();
                let m = row.1.trim();
                if is_internal_placeholder_model(m) {
                    continue;
                }
                match app {
                    "claude" => res.claude.push(m.to_string()),
                    "codex" => res.codex.push(m.to_string()),
                    "agy" => res.agy.push(m.to_string()),
                    "dsh" | "deepseek" => res.dsh.push(m.to_string()),
                    _ => {}
                }
            }
        }
    }

    if let Ok(mut guard) = cache.lock() {
        *guard = Some(CcSwitchCacheEntry {
            key,
            models: res.clone(),
        });
    }
    res
}

fn str_vec(slice: &[&str]) -> Vec<String> {
    slice.iter().map(|s| (*s).to_string()).collect()
}

fn push_unique_model_with_tiers(
    list: &mut Vec<ModelOption>,
    seen: &mut HashSet<String>,
    id: &str,
    label: &str,
    efforts: &[&str],
    speed_tiers: &[&str],
) {
    let id = id.trim();
    if id.is_empty() {
        return;
    }
    let key = id.to_ascii_lowercase();
    if seen.insert(key) {
        let lbl = label.trim();
        list.push(ModelOption {
            id: id.to_string(),
            label: if lbl.is_empty() {
                id.to_string()
            } else {
                lbl.to_string()
            },
            efforts: str_vec(efforts),
            speed_tiers: str_vec(speed_tiers),
            default_effort: None,
        });
    }
}

fn push_unique_model(
    list: &mut Vec<ModelOption>,
    seen: &mut HashSet<String>,
    id: &str,
    label: &str,
    efforts: &[&str],
) {
    push_unique_model_with_tiers(list, seen, id, label, efforts, &[]);
}

fn normalize_effort_choice(raw: Option<&str>, allowed: &[&str], fallback: &str) -> String {
    if let Some(r) = raw.map(str::trim).filter(|s| !s.is_empty()) {
        let low = r.to_ascii_lowercase();
        if allowed.contains(&low.as_str()) {
            return low;
        }
    }
    fallback.to_string()
}

pub(crate) fn build_claude_catalog(home: Option<&Path>, recent: &[String]) -> AgentModelCatalog {
    let mut default_model: Option<String> = None;
    let mut default_effort_raw: Option<String> = None;
    let mut settings_models: Vec<String> = Vec::new();

    if let Some(h) = home {
        let p = h.join(".claude/settings.json");
        if let Ok(text) = std::fs::read_to_string(&p) {
            if let Ok(v) = serde_json::from_str::<Value>(&text) {
                if let Some(m) = v
                    .get("model")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    default_model = Some(m.to_string());
                }
                if let Some(e) = v
                    .get("effortLevel")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    default_effort_raw = Some(e.to_string());
                }
                if let Some(obj) = v.get("modelSettings").and_then(Value::as_object) {
                    for k in obj.keys() {
                        settings_models.push(k.clone());
                    }
                }
            }
        }
    }

    let default = default_model.unwrap_or_else(|| "opus".to_string());
    let default_effort =
        normalize_effort_choice(default_effort_raw.as_deref(), &CLAUDE_EFFORTS, "high");
    let mut models = Vec::new();
    let mut seen = HashSet::new();

    push_unique_model(
        &mut models,
        &mut seen,
        &default,
        &claude_label(&default),
        &CLAUDE_EFFORTS,
    );
    for (id, label) in [
        ("fable", "Fable"),
        ("opus", "Opus"),
        ("sonnet", "Sonnet"),
        ("haiku", "Haiku"),
        ("claude-fable-5-2", "Claude Fable 5.2"),
        ("claude-opus-5-5", "Claude Opus 5.5"),
        ("claude-sonnet-5-5", "Claude Sonnet 5.5"),
    ] {
        push_unique_model(&mut models, &mut seen, id, label, &CLAUDE_EFFORTS);
    }
    for m in &settings_models {
        push_unique_model(&mut models, &mut seen, m, &claude_label(m), &CLAUDE_EFFORTS);
    }
    for m in recent {
        push_unique_model(&mut models, &mut seen, m, &claude_label(m), &CLAUDE_EFFORTS);
    }

    AgentModelCatalog {
        default,
        default_effort,
        default_speed_tier: None,
        default_orchestrator: None,
        efforts: str_vec(&CLAUDE_EFFORTS),
        models,
    }
}

fn claude_label(id: &str) -> String {
    match id {
        "fable" => "Fable".into(),
        "opus" => "Opus".into(),
        "sonnet" => "Sonnet".into(),
        "haiku" => "Haiku".into(),
        other => other.to_string(),
    }
}

fn normalize_speed_tier_ui(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "fast" | "priority" => Some("fast"),
        "ultrafast" => Some("ultrafast"),
        _ => None,
    }
}

fn sort_speed_tiers_canonical(tiers: &mut Vec<String>) {
    tiers.sort_by_key(|t| {
        CODEX_SPEED_ORDER
            .iter()
            .position(|&x| x == t.as_str())
            .unwrap_or(99)
    });
    tiers.dedup();
}

fn codex_fallback_speed_tiers(id: &str) -> &'static [&'static str] {
    let low = id.trim().to_ascii_lowercase();
    if low == "gpt-6.2-sol" || low == "gpt-6.3-astra" {
        &["fast", "ultrafast"]
    } else if low.starts_with("gpt-6") || low.starts_with("gpt-5.6") {
        &["fast"]
    } else {
        &[]
    }
}

fn canonical_codex_display_label(slug: &str) -> Option<&'static str> {
    match slug.trim().to_ascii_lowercase().as_str() {
        "gpt-6.3-astra" => Some("GPT-6.3-Astra"),
        "gpt-6.2-sol" => Some("GPT-6.2-Sol"),
        "gpt-6.2-astra" => Some("GPT-6.2-Astra"),
        "gpt-6.1-terra" => Some("GPT-6.1-Terra"),
        "gpt-6.1-sol" => Some("GPT-6.1-Sol"),
        "gpt-6-astra" => Some("GPT-6-Astra"),
        "gpt-6-sol" => Some("GPT-6-Sol"),
        "gpt-5.6-sol" => Some("GPT-5.6-Sol"),
        _ => None,
    }
}

fn codex_human_label(slug: &str, raw_label: Option<&str>) -> String {
    let clean_slug = slug.trim();
    if let Some(lbl) = raw_label.map(str::trim).filter(|s| !s.is_empty()) {
        // Keep any explicit display name that differs in casing or wording from the raw lowercase slug.
        if !lbl.eq_ignore_ascii_case(clean_slug) || lbl != clean_slug.to_ascii_lowercase() {
            return lbl.to_string();
        }
    }
    if let Some(canon) = canonical_codex_display_label(clean_slug) {
        return canon.to_string();
    }
    raw_label
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(clean_slug)
        .to_string()
}

fn is_mainline_codex_reasoning_slug(slug: &str) -> bool {
    let low = slug.trim().to_ascii_lowercase();
    if !(low.starts_with("gpt-6") || low.starts_with("gpt-5")) {
        return false;
    }
    const NON_REASONING_SUFFIXES: [&str; 5] =
        ["-audio", "-media", "-realtime", "-tts", "-transcribe"];
    !NON_REASONING_SUFFIXES
        .iter()
        .any(|sfx| low.ends_with(sfx) || low.contains(&format!("{sfx}-")))
}

#[derive(Debug, Clone)]
struct RawCodexModelEntry {
    slug: String,
    raw_label: Option<String>,
    raw_efforts: Vec<String>,
    default_effort: Option<String>,
    speed_tiers: Vec<String>,
}

impl RawCodexModelEntry {
    fn has_real_efforts(&self) -> bool {
        self.raw_efforts.iter().any(|e| e != "none")
    }

    fn into_model_option(self) -> ModelOption {
        let label = codex_human_label(&self.slug, self.raw_label.as_deref());
        let is_reasoning = is_mainline_codex_reasoning_slug(&self.slug);
        let none_only = !self.raw_efforts.is_empty() && !self.has_real_efforts();

        let (efforts, default_effort) = if self.raw_efforts.is_empty() {
            let def = self
                .default_effort
                .filter(|e| !(is_reasoning && e == "none"));
            (str_vec(&CODEX_EFFORTS), def)
        } else if none_only && is_reasoning {
            (str_vec(&CODEX_EFFORTS), Some("medium".to_string()))
        } else {
            let mut effs = self.raw_efforts;
            sort_efforts_canonical(&mut effs);
            let def = match self.default_effort {
                Some(e) if is_reasoning && e == "none" => {
                    Some(if effs.iter().any(|x| x == "medium") {
                        "medium".to_string()
                    } else {
                        effs.iter()
                            .find(|x| x.as_str() != "none")
                            .cloned()
                            .unwrap_or_else(|| "medium".to_string())
                    })
                }
                other => other,
            };
            (effs, def)
        };

        let mut speed_tiers = self.speed_tiers;
        if speed_tiers.is_empty() {
            speed_tiers = str_vec(codex_fallback_speed_tiers(&self.slug));
        } else {
            sort_speed_tiers_canonical(&mut speed_tiers);
        }

        ModelOption {
            id: self.slug,
            label,
            efforts,
            speed_tiers,
            default_effort,
        }
    }
}

fn parse_raw_codex_catalog_entries(text: &str) -> Vec<RawCodexModelEntry> {
    let Ok(root) = serde_json::from_str::<Value>(text) else {
        return Vec::new();
    };
    let Some(items) = root
        .get("models")
        .and_then(Value::as_array)
        .or_else(|| root.as_array())
    else {
        return Vec::new();
    };

    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for item in items {
        let Some(slug) = item
            .get("slug")
            .or_else(|| item.get("id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        if slug == "codex-auto-review"
            || item
                .get("visibility")
                .and_then(Value::as_str)
                .is_some_and(|v| v.eq_ignore_ascii_case("hide"))
        {
            continue;
        }
        let key = slug.to_ascii_lowercase();
        if !seen.insert(key) {
            continue;
        }
        let raw_label = item
            .get("display_name")
            .or_else(|| item.get("title"))
            .or_else(|| item.get("name"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let default_effort = item
            .get("default_reasoning_level")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty());
        let raw_efforts: Vec<String> = item
            .get("supported_reasoning_levels")
            .and_then(Value::as_array)
            .map(|levels| {
                levels
                    .iter()
                    .filter_map(|lvl| {
                        lvl.get("effort")
                            .and_then(Value::as_str)
                            .or_else(|| lvl.as_str())
                            .map(|s| s.trim().to_ascii_lowercase())
                            .filter(|s| !s.is_empty())
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let mut speed_tiers: Vec<String> = Vec::new();
        if let Some(arr) = item.get("additional_speed_tiers").and_then(Value::as_array) {
            for v in arr {
                if let Some(t) = v.as_str().and_then(normalize_speed_tier_ui) {
                    speed_tiers.push(t.to_string());
                }
            }
        }
        if let Some(arr) = item.get("service_tiers").and_then(Value::as_array) {
            for v in arr {
                let raw = v.get("id").and_then(Value::as_str).or_else(|| v.as_str());
                if let Some(t) = raw.and_then(normalize_speed_tier_ui) {
                    speed_tiers.push(t.to_string());
                }
            }
        }
        sort_speed_tiers_canonical(&mut speed_tiers);
        out.push(RawCodexModelEntry {
            slug: slug.to_string(),
            raw_label,
            raw_efforts,
            default_effort,
            speed_tiers,
        });
    }
    out
}

fn merge_raw_codex_entries(
    custom: Vec<RawCodexModelEntry>,
    cache: Vec<RawCodexModelEntry>,
) -> Vec<ModelOption> {
    if custom.is_empty() {
        return cache
            .into_iter()
            .map(RawCodexModelEntry::into_model_option)
            .collect();
    }
    let mut cache_by_key: HashMap<String, RawCodexModelEntry> = HashMap::new();
    let mut cache_order: Vec<String> = Vec::new();
    for entry in cache {
        let key = entry.slug.to_ascii_lowercase();
        if let std::collections::hash_map::Entry::Vacant(v) = cache_by_key.entry(key.clone()) {
            cache_order.push(key);
            v.insert(entry);
        }
    }

    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for mut cust in custom {
        let key = cust.slug.to_ascii_lowercase();
        seen.insert(key.clone());
        if let Some(cached) = cache_by_key.remove(&key) {
            let cached_has_real_efforts = cached.has_real_efforts();
            // Prefer human-friendly display label (non-raw-lowercase) across custom & cache.
            let cust_has_friendly_label = cust.raw_label.as_deref().is_some_and(|l| {
                !l.eq_ignore_ascii_case(&cust.slug) || l != cust.slug.to_ascii_lowercase()
            });
            if !cust_has_friendly_label && cached.raw_label.is_some() {
                cust.raw_label = cached.raw_label;
            }
            // Prefer custom catalog's real reasoning levels; fall back to cache if custom was placeholder `["none"]`/empty.
            if !cust.has_real_efforts() && cached_has_real_efforts {
                cust.raw_efforts = cached.raw_efforts;
            }
            let is_reasoning = is_mainline_codex_reasoning_slug(&cust.slug);
            let cust_def_valid = cust
                .default_effort
                .as_deref()
                .is_some_and(|e| !(is_reasoning && e == "none"));
            if !cust_def_valid {
                if let Some(cdef) = cached
                    .default_effort
                    .filter(|e| !(is_reasoning && e == "none"))
                {
                    cust.default_effort = Some(cdef);
                }
            }
            for tier in cached.speed_tiers {
                if !cust.speed_tiers.contains(&tier) {
                    cust.speed_tiers.push(tier);
                }
            }
            sort_speed_tiers_canonical(&mut cust.speed_tiers);
        }
        out.push(cust.into_model_option());
    }

    for key in cache_order {
        if seen.insert(key.clone()) {
            if let Some(cached) = cache_by_key.remove(&key) {
                out.push(cached.into_model_option());
            }
        }
    }
    out
}

#[allow(dead_code)]
pub(crate) fn parse_codex_models_cache_text(text: &str) -> Vec<ModelOption> {
    parse_raw_codex_catalog_entries(text)
        .into_iter()
        .map(RawCodexModelEntry::into_model_option)
        .collect()
}

/// Resolve `model_catalog_json = "..."` from Codex `config.toml` against `<home>/.codex/`
/// (rejecting `..` parent traversal segments).
pub(crate) fn resolve_codex_custom_catalog_path(home: &Path, config_toml: &str) -> Option<PathBuf> {
    let raw = parse_toml_string_field(config_toml, "model_catalog_json")?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let has_parent_dir = |p: &Path| {
        p.components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    };
    if let Some(rest) = trimmed.strip_prefix("~/") {
        let rel = Path::new(rest);
        if has_parent_dir(rel) {
            return None;
        }
        return Some(home.join(rel));
    }
    let p = Path::new(trimmed);
    if has_parent_dir(p) {
        return None;
    }
    if p.is_absolute() {
        Some(p.to_path_buf())
    } else {
        Some(home.join(".codex").join(p))
    }
}

pub(crate) fn build_codex_catalog(home: Option<&Path>, recent: &[String]) -> AgentModelCatalog {
    let config_toml = home.and_then(|h| std::fs::read_to_string(h.join(".codex/config.toml")).ok());
    let cache_json =
        home.and_then(|h| std::fs::read_to_string(h.join(".codex/models_cache.json")).ok());
    let custom_catalog_json = match (home, config_toml.as_deref()) {
        (Some(h), Some(cfg)) => {
            resolve_codex_custom_catalog_path(h, cfg).and_then(|p| std::fs::read_to_string(p).ok())
        }
        _ => None,
    };
    build_codex_catalog_from_texts_with_custom_catalog(
        config_toml.as_deref(),
        cache_json.as_deref(),
        custom_catalog_json.as_deref(),
        recent,
    )
}

#[allow(dead_code)]
pub(crate) fn build_codex_catalog_from_texts(
    cfg_toml: Option<&str>,
    cache_json: Option<&str>,
    cc_models: &[String],
) -> AgentModelCatalog {
    build_codex_catalog_from_texts_with_custom_catalog(cfg_toml, cache_json, None, cc_models)
}

pub(crate) fn build_codex_catalog_from_texts_with_custom_catalog(
    cfg_toml: Option<&str>,
    cache_json: Option<&str>,
    custom_catalog_json: Option<&str>,
    cc_models: &[String],
) -> AgentModelCatalog {
    let custom = custom_catalog_json
        .map(parse_raw_codex_catalog_entries)
        .unwrap_or_default();
    let cached = cache_json
        .map(parse_raw_codex_catalog_entries)
        .unwrap_or_default();
    let merged = merge_raw_codex_entries(custom, cached);
    build_codex_catalog_from_parts(cfg_toml, merged, cc_models)
}

fn build_codex_catalog_from_parts(
    config_toml: Option<&str>,
    cached: Vec<ModelOption>,
    recent: &[String],
) -> AgentModelCatalog {
    let mut default_model: Option<String> = None;
    let mut default_effort_raw: Option<String> = None;
    let mut default_speed_raw: Option<String> = None;
    if let Some(text) = config_toml {
        default_model = parse_toml_string_field(text, "model");
        default_effort_raw = parse_toml_string_field(text, "model_reasoning_effort");
        default_speed_raw = parse_toml_string_field(text, "service_tier");
    }
    let default = default_model.unwrap_or_else(|| {
        cached
            .first()
            .map(|m| m.id.clone())
            .unwrap_or_else(|| "gpt-6.3-astra".to_string())
    });
    // `CODEX_EFFORTS` intentionally excludes `"none"` so `model_reasoning_effort = "none"`
    // in `config.toml` never clamps reasoning models to `"none"`.
    let fallback_def_eff = if default_effort_raw
        .as_deref()
        .is_some_and(|e| e.trim().eq_ignore_ascii_case("none"))
    {
        cached
            .iter()
            .find(|m| m.id.eq_ignore_ascii_case(&default))
            .and_then(|m| m.default_effort.as_deref())
            .filter(|e| CODEX_EFFORTS.contains(e))
            .unwrap_or("medium")
    } else {
        "high"
    };
    let default_effort = normalize_effort_choice(
        default_effort_raw.as_deref(),
        &CODEX_EFFORTS,
        fallback_def_eff,
    );
    let default_speed_tier = Some(
        default_speed_raw
            .as_deref()
            .and_then(normalize_speed_tier_ui)
            .unwrap_or("default")
            .to_string(),
    );
    let mut models = Vec::new();
    let mut seen = HashSet::new();

    if let Some(def_cached) = cached.iter().find(|m| m.id.eq_ignore_ascii_case(&default)) {
        seen.insert(def_cached.id.to_ascii_lowercase());
        models.push(def_cached.clone());
    } else {
        push_unique_model_with_tiers(
            &mut models,
            &mut seen,
            &default,
            &codex_human_label(&default, None),
            &CODEX_EFFORTS,
            codex_fallback_speed_tiers(&default),
        );
    }
    for m in cached {
        if seen.insert(m.id.to_ascii_lowercase()) {
            models.push(m);
        }
    }
    for m in recent {
        if is_internal_placeholder_model(m) {
            continue;
        }
        push_unique_model_with_tiers(
            &mut models,
            &mut seen,
            m,
            &codex_human_label(m, None),
            &CODEX_EFFORTS,
            codex_fallback_speed_tiers(m),
        );
    }
    for id in [
        "gpt-6.3-astra",
        "gpt-6.2-sol",
        "gpt-6.2-astra",
        "gpt-6.1-terra",
        "gpt-6.1-sol",
        "gpt-6-astra",
        "gpt-6-sol",
        "gpt-5.6-sol",
        "gpt-5-codex",
    ] {
        push_unique_model_with_tiers(
            &mut models,
            &mut seen,
            id,
            &codex_human_label(id, None),
            &CODEX_EFFORTS,
            codex_fallback_speed_tiers(id),
        );
    }

    let mut all_efforts: Vec<String> = models
        .iter()
        .flat_map(|m| m.efforts.iter().filter(|e| e.as_str() != "none").cloned())
        .collect();
    if all_efforts.is_empty() {
        all_efforts = str_vec(&CODEX_EFFORTS);
    } else {
        sort_efforts_canonical(&mut all_efforts);
    }

    AgentModelCatalog {
        default,
        default_effort,
        default_speed_tier,
        default_orchestrator: None,
        efforts: all_efforts,
        models,
    }
}

fn parse_toml_string_field(text: &str, key: &str) -> Option<String> {
    if let Ok(tbl) = text.parse::<toml::Table>() {
        if let Some(val) = tbl
            .get(key)
            .and_then(toml::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(val.to_string());
        }
    }
    let mut in_section = false;
    for line in text.lines() {
        let t = line.trim();
        if t.starts_with('[') {
            in_section = true;
            continue;
        }
        if in_section {
            continue;
        }
        if let Some(rest) = t.strip_prefix(key) {
            let rest = rest.trim_start();
            if let Some(val) = rest.strip_prefix('=') {
                let cleaned = val
                    .split('#')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .trim_matches(['"', '\'']);
                if !cleaned.is_empty() {
                    return Some(cleaned.to_string());
                }
            }
        }
    }
    None
}

/// Split an AGY model ID into `(base_id, Option<effort>)`.
/// Example: `"gemini-4-neon-xhigh"` -> `("gemini-4-neon", Some("xhigh"))`,
/// `"gemini-pro-orchestrator-neon"` -> `("gemini-pro-orchestrator-neon", None)`.
pub(crate) fn split_agy_id_effort(id: &str) -> (&str, Option<&'static str>) {
    let trimmed = id.trim();
    let lower = trimmed.to_ascii_lowercase();
    for eff in EFFORT_ORDER {
        let suffix = format!("-{eff}");
        if lower.ends_with(&suffix) && trimmed.len() > suffix.len() {
            return (&trimmed[..trimmed.len() - suffix.len()], Some(eff));
        }
    }
    (trimmed, None)
}

/// Split an AGY display label into `(base_label, Option<effort>)`.
/// Example: `"Gemini 4 Neon (High)"` -> `("Gemini 4 Neon", Some("high"))`,
/// `"Orchestrator (Neon)"` -> `("Orchestrator (Neon)", None)`.
pub(crate) fn split_agy_label_effort(label: &str) -> (&str, Option<&'static str>) {
    let trimmed = label.trim();
    if let Some(open) = trimmed.rfind('(') {
        if trimmed.ends_with(')') {
            let inner = trimmed[open + 1..trimmed.len() - 1]
                .trim()
                .to_ascii_lowercase();
            for eff in EFFORT_ORDER {
                if inner == eff {
                    return (trimmed[..open].trim_end(), Some(eff));
                }
            }
        }
    }
    (trimmed, None)
}

fn sort_efforts_canonical(efforts: &mut Vec<String>) {
    efforts.sort_by_key(|e| {
        EFFORT_ORDER
            .iter()
            .position(|&x| x == e.as_str())
            .unwrap_or(99)
    });
    efforts.dedup();
}

/// Map any AGY canonical ID, legacy `"Gemini 4 ..."` display label, or AGY 1.6.2 `"Gemini ..."`
/// display label (including Enterprise-only models) to `(canonical_base_id, canonical_1_6_2_label)`.
fn canonical_agy_base_id_and_label(raw: &str) -> Option<(&'static str, &'static str)> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "gemini-4-neon" | "gemini neon" | "gemini 4 neon" => Some(("gemini-4-neon", "Gemini Neon")),
        "gemini-4-carbon" | "gemini carbon" | "gemini 4 carbon" => {
            Some(("gemini-4-carbon", "Gemini Carbon"))
        }
        "gemini-helium" | "gemini-4-helium" | "gemini helium" | "gemini 4 helium" => {
            Some(("gemini-helium", "Gemini Helium"))
        }
        "gemini-4-hydrogen" | "gemini hydrogen" | "gemini 4 hydrogen" => {
            Some(("gemini-4-hydrogen", "Gemini Hydrogen"))
        }
        "gemini-4-argon" | "gemini argon" | "gemini 4 argon" => {
            Some(("gemini-4-argon", "Gemini Argon"))
        }
        "gemini-3.8-flash" | "gemini 3.8 flash" => Some(("gemini-3.8-flash", "Gemini 3.8 Flash")),
        "gemini-3.7-flash" | "gemini 3.7 flash" => Some(("gemini-3.7-flash", "Gemini 3.7 Flash")),
        "gemini-3.6-flash" | "gemini 3.6 flash" => Some(("gemini-3.6-flash", "Gemini 3.6 Flash")),
        "gemini-3.1-pro" | "gemini 3.1 pro" => Some(("gemini-3.1-pro", "Gemini 3.1 Pro")),
        "claude-opus-5-5" | "claude-opus-5.5" | "claude opus 5.5" => {
            Some(("claude-opus-5-5", "Claude Opus 5.5"))
        }
        "claude-sonnet-5-5" | "claude-sonnet-5.5" | "claude sonnet 5.5" => {
            Some(("claude-sonnet-5-5", "Claude Sonnet 5.5"))
        }
        "gpt-oss-120b" | "gpt-oss 120b" => Some(("gpt-oss-120b", "GPT-OSS 120B")),
        "gemini-pro-orchestrator-neon" | "orchestrator (neon)" | "orchestrator(neon)" => {
            Some(("gemini-pro-orchestrator-neon", "Orchestrator (Neon)"))
        }
        "gemini-pro-orchestrator"
        | "gemini-pro-orchestrator-carbon"
        | "orchestrator (carbon)"
        | "orchestrator(carbon)" => Some(("gemini-pro-orchestrator", "Orchestrator (Carbon)")),
        "gemini-pro-orchestrator-argon" | "orchestrator (argon)" | "orchestrator(argon)" => {
            Some(("gemini-pro-orchestrator-argon", "Orchestrator (Argon)"))
        }
        _ => None,
    }
}

/// Parse `agy models` output and aggregate effort-suffixed variants into deduplicated
/// base models with per-model `efforts` lists (`Orchestrator (*)` gets `efforts: []`).
pub(crate) fn parse_agy_models_aggregated(stdout: &str) -> Vec<ModelOption> {
    let mut order: Vec<String> = Vec::new();
    let mut by_key: HashMap<String, ModelOption> = HashMap::new();

    for line in stdout.lines() {
        let t = line.trim();
        if t.is_empty() || t.starts_with("Fetching") {
            continue;
        }
        let Some((raw_id, raw_label)) = t.split_once('\t') else {
            continue;
        };
        let (base_id, id_eff) = split_agy_id_effort(raw_id);
        let (base_label, lbl_eff) = split_agy_label_effort(raw_label);
        if base_id.is_empty() {
            continue;
        }
        let eff = id_eff.or(lbl_eff);
        let key = base_id.to_ascii_lowercase();
        let entry = by_key.entry(key.clone()).or_insert_with(|| {
            order.push(key.clone());
            ModelOption {
                id: base_id.to_string(),
                label: if base_label.is_empty() {
                    base_id.to_string()
                } else {
                    base_label.to_string()
                },
                efforts: Vec::new(),
                speed_tiers: Vec::new(),
                default_effort: None,
            }
        });
        if let Some(e) = eff {
            if key.starts_with("gemini-") && entry.default_effort.is_none() {
                entry.default_effort = Some(e.to_string());
            }
            if !entry.efforts.iter().any(|x| x == e) {
                entry.efforts.push(e.to_string());
            }
        }
    }

    order
        .into_iter()
        .filter_map(|k| {
            let mut opt = by_key.remove(&k)?;
            sort_efforts_canonical(&mut opt.efforts);
            if opt.default_effort.is_none() && !opt.efforts.is_empty() {
                if opt.efforts.iter().any(|x| x == "high") {
                    opt.default_effort = Some("high".to_string());
                } else {
                    opt.default_effort = opt.efforts.last().cloned();
                }
            }
            Some(opt)
        })
        .collect()
}

fn builtin_agy_models() -> Vec<ModelOption> {
    vec![
        ModelOption {
            id: "gemini-4-neon".into(),
            label: "Gemini Neon".into(),
            efforts: str_vec(&["low", "medium", "high", "xhigh"]),
            speed_tiers: Vec::new(),
            default_effort: Some("high".into()),
        },
        ModelOption {
            id: "gemini-4-carbon".into(),
            label: "Gemini Carbon".into(),
            efforts: str_vec(&["low", "medium", "high"]),
            speed_tiers: Vec::new(),
            default_effort: Some("medium".into()),
        },
        ModelOption {
            id: "gemini-helium".into(),
            label: "Gemini Helium".into(),
            efforts: str_vec(&["low", "medium", "high", "xhigh"]),
            speed_tiers: Vec::new(),
            default_effort: Some("high".into()),
        },
        ModelOption {
            id: "gemini-4-hydrogen".into(),
            label: "Gemini Hydrogen".into(),
            efforts: str_vec(&["low", "medium", "high", "xhigh"]),
            speed_tiers: Vec::new(),
            default_effort: Some("high".into()),
        },
        ModelOption {
            id: "gemini-pro-orchestrator-neon".into(),
            label: "Orchestrator (Neon)".into(),
            efforts: Vec::new(),
            speed_tiers: Vec::new(),
            default_effort: None,
        },
        ModelOption {
            id: "gemini-pro-orchestrator".into(),
            label: "Orchestrator (Carbon)".into(),
            efforts: Vec::new(),
            speed_tiers: Vec::new(),
            default_effort: None,
        },
        ModelOption {
            id: "claude-opus-5-5".into(),
            label: "Claude Opus 5.5".into(),
            efforts: str_vec(&["low", "medium", "high"]),
            speed_tiers: Vec::new(),
            default_effort: Some("high".into()),
        },
        ModelOption {
            id: "claude-sonnet-5-5".into(),
            label: "Claude Sonnet 5.5".into(),
            efforts: str_vec(&["low", "medium", "high"]),
            speed_tiers: Vec::new(),
            default_effort: Some("high".into()),
        },
    ]
}

fn build_agy_catalog_from_texts_with_status(
    agy_models_stdout: Option<&str>,
    settings_json_text: Option<&str>,
    recent: &[String],
) -> (AgentModelCatalog, bool) {
    let mut models = agy_models_stdout
        .map(parse_agy_models_aggregated)
        .unwrap_or_default();
    let has_live_cli = !models.is_empty();
    if models.is_empty() {
        models = builtin_agy_models();
    }
    if !has_live_cli {
        let mut seen: HashSet<String> = models.iter().map(|m| m.id.to_ascii_lowercase()).collect();
        for raw in recent {
            let clean = raw.trim();
            if is_internal_placeholder_model(clean) {
                continue;
            }
            let normalized = match clean.to_ascii_lowercase().as_str() {
                "claude-opus-5.5" => "claude-opus-5-5",
                "claude-sonnet-5.5" => "claude-sonnet-5-5",
                _ => clean,
            };
            let (base_raw, eff) = split_agy_id_effort(normalized);
            let canon = canonical_agy_base_id_and_label(base_raw);
            let base = canon.map(|(id, _)| id).unwrap_or(base_raw);
            let label = canon.map(|(_, lbl)| lbl).unwrap_or(base_raw);
            let key = base.to_ascii_lowercase();
            if seen.insert(key) {
                let mut effs = Vec::new();
                if let Some(e) = eff {
                    effs.push(e.to_string());
                }
                models.push(ModelOption {
                    id: base.to_string(),
                    label: label.to_string(),
                    efforts: effs,
                    speed_tiers: Vec::new(),
                    default_effort: None,
                });
            }
        }
    }
    let settings_json: Option<Value> =
        settings_json_text.and_then(|text| serde_json::from_str::<Value>(text).ok());
    let settings_val = settings_json
        .as_ref()
        .and_then(|v| v.get("model"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let (default, default_effort) = resolve_agy_default(&models, settings_val.as_deref());
    let default_orchestrator = Some(resolve_agy_default_orchestrator(
        &models,
        settings_json.as_ref(),
    ));
    let mut all_efforts: Vec<String> = models
        .iter()
        .flat_map(|m| m.efforts.iter().cloned())
        .collect();
    if all_efforts.is_empty() {
        all_efforts = str_vec(&AGY_DEFAULT_EFFORTS);
    } else {
        sort_efforts_canonical(&mut all_efforts);
    }
    (
        AgentModelCatalog {
            default,
            default_effort,
            default_speed_tier: None,
            default_orchestrator,
            efforts: all_efforts,
            models,
        },
        has_live_cli,
    )
}

pub(crate) fn build_agy_catalog_from_texts(
    agy_models_stdout: Option<&str>,
    settings_json_text: Option<&str>,
    recent: &[String],
) -> AgentModelCatalog {
    build_agy_catalog_from_texts_with_status(agy_models_stdout, settings_json_text, recent).0
}

fn run_agy_models_with_timeout(agy_bin: &str, timeout: std::time::Duration) -> Option<String> {
    use std::io::Read;
    use std::process::Stdio;
    use std::time::Instant;

    let bin = agy_bin.trim();
    if bin.is_empty() {
        return None;
    }
    let mut cmd = Command::new(bin);
    cmd.arg("models")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let mut child = cmd.spawn().ok()?;
    let stdout_pipe = child.stdout.take()?;
    let (tx, rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(1);
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout_pipe.take(256 * 1024).read_to_end(&mut buf);
        let _ = tx.send(buf);
    });
    let kill_child_tree = |c: &mut std::process::Child| {
        #[cfg(unix)]
        {
            let pid = i32::try_from(c.id()).unwrap_or(0);
            if pid > 0 {
                // SAFETY: `c` was spawned with `.process_group(0)`, so `-pid` signals only
                // this subprocess's dedicated process group and its forked descendants.
                unsafe {
                    libc::kill(-pid, libc::SIGKILL);
                }
            }
        }
        let _ = c.kill();
        let _ = c.wait();
    };
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if !status.success() {
                    return None;
                }
                let out = rx
                    .recv_timeout(std::time::Duration::from_millis(250))
                    .ok()?;
                return String::from_utf8(out).ok();
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    kill_child_tree(&mut child);
                    return None;
                }
                std::thread::sleep(std::time::Duration::from_millis(40));
            }
            Err(_) => {
                kill_child_tree(&mut child);
                return None;
            }
        }
    }
}

fn build_agy_catalog_with_status(
    home: Option<&Path>,
    agy_bin: &str,
    recent: &[String],
) -> (AgentModelCatalog, bool) {
    let stdout = run_agy_models_with_timeout(agy_bin, AGY_MODELS_SUBPROCESS_TIMEOUT);
    let settings_text = home.and_then(|h| {
        std::fs::read_to_string(h.join(".gemini/antigravity-cli/settings.json")).ok()
    });
    build_agy_catalog_from_texts_with_status(stdout.as_deref(), settings_text.as_deref(), recent)
}

pub(crate) fn build_agy_catalog(
    home: Option<&Path>,
    agy_bin: &str,
    recent: &[String],
) -> AgentModelCatalog {
    build_agy_catalog_with_status(home, agy_bin, recent).0
}

/// Format an AGY `(model, effort)` into its exact display label using catalog `models`
/// first, falling back to canonical AGY 1.6.2 labels and `starfane_adapters::format_agy_model_display_label`.
pub(crate) fn format_agy_model_label_from_catalog(
    models: &[ModelOption],
    model: &str,
    effort: Option<&str>,
) -> String {
    let trimmed = model.trim();
    if starfane_adapters::is_fixed_effort_agy_model(trimmed) {
        return starfane_adapters::agy_orchestrator_display_label(trimmed);
    }
    let (lbl_base, lbl_eff) = split_agy_label_effort(trimmed);
    let (base_id, id_eff) = split_agy_id_effort(lbl_base);
    let eff = effort
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or(id_eff)
        .or(lbl_eff);
    let canon = canonical_agy_base_id_and_label(base_id);
    if let Some(found) = models.iter().find(|m| {
        m.id.eq_ignore_ascii_case(base_id)
            || m.label.eq_ignore_ascii_case(base_id)
            || canon.is_some_and(|(cid, _)| m.id.eq_ignore_ascii_case(cid))
    }) {
        let base_lbl = found.label.trim();
        return match eff {
            Some(e) if !base_lbl.is_empty() => format!(
                "{base_lbl} ({})",
                starfane_adapters::format_agy_effort_display(e)
            ),
            _ => base_lbl.to_string(),
        };
    }
    if let Some((_, canon_lbl)) = canon {
        return match eff {
            Some(e) => format!(
                "{canon_lbl} ({})",
                starfane_adapters::format_agy_effort_display(e)
            ),
            None => canon_lbl.to_string(),
        };
    }
    starfane_adapters::format_agy_model_display_label(base_id, eff)
}

/// Normalize base model IDs and populate exact `planner_label` / `executor_label` from `models`.
pub(crate) fn enrich_agy_orchestrator_config(
    models: &[ModelOption],
    cfg: &mut starfane_proto::AgyOrchestratorConfig,
) {
    let (pm_lbl_base, pm_lbl_eff) = split_agy_label_effort(&cfg.planner_model);
    let (pm_base, pm_eff_from_id) = split_agy_id_effort(pm_lbl_base);
    let planner_model = canonical_agy_base_id_and_label(pm_base)
        .map(|(cid, _)| cid.to_string())
        .unwrap_or_else(|| pm_base.to_string());
    let planner_effort = cfg
        .planner_effort
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_ascii_lowercase())
        .or_else(|| pm_eff_from_id.or(pm_lbl_eff).map(str::to_string));

    let (em_lbl_base, em_lbl_eff) = split_agy_label_effort(&cfg.executor_model);
    let (em_base, em_eff_from_id) = split_agy_id_effort(em_lbl_base);
    let executor_model = canonical_agy_base_id_and_label(em_base)
        .map(|(cid, _)| cid.to_string())
        .unwrap_or_else(|| em_base.to_string());
    let executor_effort = cfg
        .executor_effort
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_ascii_lowercase())
        .or_else(|| em_eff_from_id.or(em_lbl_eff).map(str::to_string));

    cfg.planner_label = Some(format_agy_model_label_from_catalog(
        models,
        &planner_model,
        planner_effort.as_deref(),
    ));
    cfg.executor_label = Some(format_agy_model_label_from_catalog(
        models,
        &executor_model,
        executor_effort.as_deref(),
    ));
    cfg.planner_model = planner_model;
    cfg.planner_effort = planner_effort;
    cfg.executor_model = executor_model;
    cfg.executor_effort = executor_effort;
}

fn find_agy_model_entry<'a>(
    models: &'a [ModelOption],
    raw: &str,
) -> Option<(&'a ModelOption, Option<String>)> {
    let sv = raw.trim();
    if sv.is_empty() {
        return None;
    }
    let (lbl_base, lbl_eff) = split_agy_label_effort(sv);
    let (id_base, id_eff) = split_agy_id_effort(sv);
    let canon_id = canonical_agy_base_id_and_label(sv)
        .or_else(|| canonical_agy_base_id_and_label(lbl_base))
        .or_else(|| canonical_agy_base_id_and_label(id_base))
        .map(|(id, _)| id);
    let found = models.iter().find(|m| {
        m.id.eq_ignore_ascii_case(sv)
            || m.id.eq_ignore_ascii_case(id_base)
            || m.label.eq_ignore_ascii_case(sv)
            || m.label.eq_ignore_ascii_case(lbl_base)
            || canon_id.is_some_and(|cid| m.id.eq_ignore_ascii_case(cid))
    })?;
    let eff = lbl_eff
        .or(id_eff)
        .map(str::to_string)
        .filter(|e| found.efforts.iter().any(|x| x == e))
        .or_else(|| {
            if let Some(ref def_e) = found.default_effort {
                if found.efforts.contains(def_e) {
                    return Some(def_e.clone());
                }
            }
            if found.efforts.iter().any(|x| x == "high") {
                Some("high".to_string())
            } else {
                found.efforts.first().cloned()
            }
        });
    Some((found, eff))
}

fn resolve_agy_orchestrator_entry(
    models: &[ModelOption],
    raw_opt: Option<&str>,
    fallback_model: &str,
    fallback_effort: &str,
) -> (String, String, String) {
    if let Some(raw) = raw_opt.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some((found, eff_opt)) = find_agy_model_entry(models, raw) {
            if !starfane_adapters::is_fixed_effort_agy_model(&found.id) {
                let eff = eff_opt.unwrap_or_else(|| fallback_effort.to_string());
                let label = format_agy_model_label_from_catalog(models, &found.id, Some(&eff));
                return (found.id.clone(), eff, label);
            }
        }
    }
    let label = format_agy_model_label_from_catalog(models, fallback_model, Some(fallback_effort));
    (
        fallback_model.to_string(),
        fallback_effort.to_string(),
        label,
    )
}

fn resolve_agy_default_orchestrator(
    models: &[ModelOption],
    settings_json: Option<&Value>,
) -> starfane_proto::AgyOrchestratorConfig {
    let orch = settings_json
        .and_then(|v| v.get("orchestrator"))
        .and_then(Value::as_object);
    let raw_planner = orch.and_then(|o| o.get("planner")).and_then(Value::as_str);
    let raw_executor = orch.and_then(|o| o.get("executor")).and_then(Value::as_str);

    let fallback_executor = if models
        .iter()
        .any(|m| m.id.eq_ignore_ascii_case("gemini-helium"))
    {
        "gemini-helium"
    } else {
        "gemini-4-hydrogen"
    };

    let (planner_model, planner_effort, planner_label) =
        resolve_agy_orchestrator_entry(models, raw_planner, "gemini-4-neon", "xhigh");
    let (executor_model, executor_effort, executor_label) =
        resolve_agy_orchestrator_entry(models, raw_executor, fallback_executor, "high");

    starfane_proto::AgyOrchestratorConfig {
        planner_model,
        planner_effort: Some(planner_effort),
        planner_label: Some(planner_label),
        executor_model,
        executor_effort: Some(executor_effort),
        executor_label: Some(executor_label),
    }
}

fn resolve_agy_default(models: &[ModelOption], settings_val: Option<&str>) -> (String, String) {
    if let Some(sv) = settings_val {
        if let Some((found, eff_opt)) = find_agy_model_entry(models, sv) {
            return (found.id.clone(), eff_opt.unwrap_or_default());
        }
    }
    let first = models
        .first()
        .map(|m| m.id.clone())
        .unwrap_or_else(|| "gemini-4-neon".into());
    (first, "high".to_string())
}

const DSH_MODELS_ENDPOINT: &str = "https://api.deepseek.com/models";
const DSH_CLIENT_VERSION_HEADER: &str = "0.3.0-rc.2";

fn dsh_base_label(label: &str) -> &str {
    let trimmed = label.trim();
    if let Some((head, tail)) = trimmed.rsplit_once(" (") {
        if tail.ends_with(')') && !head.trim().is_empty() {
            return head.trim();
        }
    }
    trimmed
}

fn sanitize_dsh_curl_header_val(raw: &str) -> String {
    raw.replace(['\r', '\n', '"', '\\'], "")
}

fn unquote_dsh_yaml_val(raw: &str) -> String {
    let without_comment = strip_dsh_yaml_inline_comment(raw);
    let s = without_comment.trim();
    if s.len() >= 2
        && ((s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\'')))
    {
        s[1..s.len() - 1].trim().to_string()
    } else {
        s.to_string()
    }
}

fn strip_dsh_yaml_inline_comment(raw: &str) -> &str {
    let mut in_single = false;
    let mut in_double = false;
    let mut prev_space = true;
    for (idx, ch) in raw.char_indices() {
        match ch {
            '\'' if !in_double => in_single = !in_single,
            '"' if !in_single => in_double = !in_double,
            '#' if !in_single && !in_double && prev_space => return &raw[..idx],
            _ => {}
        }
        prev_space = ch.is_whitespace();
    }
    raw
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct DshCustomProviderModel {
    pub provider: String,
    pub provider_display_name: Option<String>,
    pub id: String,
    pub display_name: Option<String>,
    pub reasoning: Option<bool>,
    pub efforts: Vec<String>,
    pub default_effort: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct DshParsedProfile {
    pub default_provider: Option<String>,
    pub default_model: Option<String>,
    pub default_effort: Option<String>,
    pub custom_models: Vec<DshCustomProviderModel>,
}

fn parse_dsh_inline_yaml_list(raw: &str) -> Option<Vec<String>> {
    let s = strip_dsh_yaml_inline_comment(raw).trim();
    let inner = s.strip_prefix('[')?.strip_suffix(']')?;
    let items: Vec<String> = inner
        .split(',')
        .map(unquote_dsh_yaml_val)
        .filter(|v| !v.is_empty())
        .collect();
    Some(items)
}

fn apply_dsh_model_kv(item: &mut DshCustomProviderModel, key: &str, raw_val: &str) {
    let k = key.trim();
    if let Some(list) = parse_dsh_inline_yaml_list(raw_val) {
        if matches!(
            k,
            "efforts" | "supportedLevels" | "supported_levels" | "supportedEfforts"
        ) {
            item.efforts = list.into_iter().map(|s| s.to_ascii_lowercase()).collect();
            return;
        }
    }
    let val = unquote_dsh_yaml_val(raw_val);
    if val.is_empty() || val == "{}" || val == "[]" || val == "null" || val == "~" {
        return;
    }
    match k {
        "id" | "model" | "slug" => item.id = val,
        "name" | "displayName" | "display_name" | "label" | "title" => {
            item.display_name = Some(val);
        }
        "reasoning" | "supportsReasoning" | "supports_reasoning" => {
            if val.eq_ignore_ascii_case("true") || val.eq_ignore_ascii_case("yes") {
                item.reasoning = Some(true);
            } else if val.eq_ignore_ascii_case("false") || val.eq_ignore_ascii_case("no") {
                item.reasoning = Some(false);
            }
        }
        "defaultEffort" | "default_effort" | "reasoningEffort" | "reasoning_effort" => {
            item.default_effort = Some(val.to_ascii_lowercase());
        }
        _ => {}
    }
}

fn parse_dsh_flow_model_item(
    provider: &str,
    provider_display_name: Option<&str>,
    raw: &str,
) -> Option<DshCustomProviderModel> {
    let s = strip_dsh_yaml_inline_comment(raw).trim();
    if let Some(inner) = s.strip_prefix('{').and_then(|x| x.strip_suffix('}')) {
        let mut item = DshCustomProviderModel {
            provider: provider.to_string(),
            provider_display_name: provider_display_name.map(str::to_string),
            ..Default::default()
        };
        for pair in inner.split(',') {
            if let Some((k, v)) = pair.split_once(':') {
                apply_dsh_model_kv(&mut item, k, v);
            }
        }
        return (!item.id.is_empty()).then_some(item);
    }
    if let Some((k, v)) = s.split_once(':') {
        let mut item = DshCustomProviderModel {
            provider: provider.to_string(),
            provider_display_name: provider_display_name.map(str::to_string),
            ..Default::default()
        };
        apply_dsh_model_kv(&mut item, k, v);
        return Some(item);
    }
    let id = unquote_dsh_yaml_val(s);
    if id.is_empty() {
        None
    } else {
        Some(DshCustomProviderModel {
            provider: provider.to_string(),
            provider_display_name: provider_display_name.map(str::to_string),
            id,
            ..Default::default()
        })
    }
}

fn parse_single_dsh_patch_doc(doc: &str) -> DshParsedProfile {
    let mut lines_norm: Vec<(usize, String)> = Vec::new();
    for raw_line in doc.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let indent = raw_line.len() - raw_line.trim_start().len();
        lines_norm.push((indent, trimmed.to_string()));
    }
    let Some(top_indent) = lines_norm
        .iter()
        .filter(|(_, t)| t.starts_with("- ") || *t == "-")
        .map(|(i, _)| *i)
        .min()
    else {
        return DshParsedProfile::default();
    };

    // Split top-level Cordis loader patch sequence items (`- id: ...`).
    let mut blocks: Vec<Vec<(usize, String)>> = Vec::new();
    for (indent, trimmed) in lines_norm {
        if indent == top_indent && (trimmed == "-" || trimmed.starts_with("- ")) {
            let mut blk = Vec::new();
            if let Some(rest) = trimmed.strip_prefix("- ") {
                let r = rest.trim();
                if !r.is_empty() && !r.starts_with('#') {
                    blk.push((top_indent + 2, r.to_string()));
                }
            }
            blocks.push(blk);
        } else if let Some(cur) = blocks.last_mut() {
            cur.push((indent, trimmed));
        }
    }

    let mut out = DshParsedProfile::default();
    let mut seen_custom: HashSet<(String, String)> = HashSet::new();

    for blk in blocks {
        let Some(block_key_indent) = blk.iter().map(|(i, _)| *i).min() else {
            continue;
        };
        let mut patch_id: Option<String> = None;
        for (indent, line) in &blk {
            if *indent == block_key_indent {
                if let Some((k, v)) = line.split_once(':') {
                    if k.trim() == "id" {
                        let id_val = unquote_dsh_yaml_val(v);
                        if !id_val.is_empty() {
                            patch_id = Some(id_val);
                            break;
                        }
                    }
                }
            }
        }
        let Some(pid) = patch_id else {
            continue;
        };

        if pid == "agent-default-model" {
            let mut config_indent: Option<usize> = None;
            for (indent, line) in &blk {
                if let Some(ci) = config_indent {
                    if *indent <= ci {
                        config_indent = None;
                    }
                }
                if config_indent.is_none() {
                    if *indent == block_key_indent && line == "config:" {
                        config_indent = Some(*indent);
                    }
                    continue;
                }
                if let Some((k, v)) = line.split_once(':') {
                    let val = unquote_dsh_yaml_val(v);
                    if val.is_empty() {
                        continue;
                    }
                    match k.trim() {
                        "provider" => out.default_provider = Some(val),
                        "model" => out.default_model = Some(val),
                        "reasoningEffort" | "reasoning_effort" => {
                            out.default_effort = Some(val.to_ascii_lowercase());
                        }
                        _ => {}
                    }
                }
            }
        } else if pid == "llm-pi-ai" {
            let mut config_indent: Option<usize> = None;
            let mut providers_indent: Option<usize> = None;
            let mut provider_key_indent: Option<usize> = None;
            let mut cur_provider: Option<String> = None;
            let mut cur_provider_display: Option<String> = None;
            let mut models_indent: Option<usize> = None;
            let mut seq_item_indent: Option<usize> = None;
            let mut map_item_indent: Option<usize> = None;
            let mut pending_model: Option<DshCustomProviderModel> = None;

            let flush_pending =
                |pending: &mut Option<DshCustomProviderModel>,
                 prov_disp: &Option<String>,
                 dest: &mut Vec<DshCustomProviderModel>,
                 seen: &mut HashSet<(String, String)>| {
                    if let Some(mut item) = pending.take() {
                        if item.provider_display_name.is_none() {
                            item.provider_display_name = prov_disp.clone();
                        }
                        let p_clean = item.provider.trim().to_string();
                        let m_clean = item.id.trim().to_string();
                        if !p_clean.is_empty()
                            && !m_clean.is_empty()
                            && seen.insert((
                                p_clean.to_ascii_lowercase(),
                                m_clean.to_ascii_lowercase(),
                            ))
                        {
                            item.provider = p_clean;
                            item.id = m_clean;
                            dest.push(item);
                        }
                    }
                };

            for (indent, line) in &blk {
                let ind = *indent;
                // Check scope exits from innermost (`models`) outward.
                if let Some(mi) = models_indent {
                    let stays_in_models =
                        ind > mi || (ind == mi && (line == "-" || line.starts_with("- ")));
                    if !stays_in_models {
                        flush_pending(
                            &mut pending_model,
                            &cur_provider_display,
                            &mut out.custom_models,
                            &mut seen_custom,
                        );
                        models_indent = None;
                        seq_item_indent = None;
                        map_item_indent = None;
                    }
                }
                if let Some(pki) = provider_key_indent {
                    if models_indent.is_none() && ind < pki {
                        cur_provider = None;
                        cur_provider_display = None;
                        provider_key_indent = None;
                    }
                }
                if let Some(pi) = providers_indent {
                    if ind <= pi {
                        cur_provider = None;
                        cur_provider_display = None;
                        provider_key_indent = None;
                        providers_indent = None;
                    }
                }
                if let Some(ci) = config_indent {
                    if ind <= ci {
                        providers_indent = None;
                        config_indent = None;
                    }
                }

                if config_indent.is_none() {
                    if ind == block_key_indent && line == "config:" {
                        config_indent = Some(ind);
                    }
                    continue;
                }
                if providers_indent.is_none() {
                    if line == "providers:" {
                        providers_indent = Some(ind);
                    }
                    continue;
                }

                // Inside `models:`:
                if models_indent.is_some() {
                    let Some(ref prov) = cur_provider else {
                        continue;
                    };
                    if line == "-" || line.starts_with("- ") {
                        let s_ind = *seq_item_indent.get_or_insert(ind);
                        if ind == s_ind {
                            flush_pending(
                                &mut pending_model,
                                &cur_provider_display,
                                &mut out.custom_models,
                                &mut seen_custom,
                            );
                            let rest = line.strip_prefix("- ").unwrap_or("").trim();
                            if rest.is_empty() {
                                pending_model = Some(DshCustomProviderModel {
                                    provider: prov.clone(),
                                    provider_display_name: cur_provider_display.clone(),
                                    ..Default::default()
                                });
                            } else {
                                pending_model = parse_dsh_flow_model_item(
                                    prov,
                                    cur_provider_display.as_deref(),
                                    rest,
                                );
                            }
                            continue;
                        }
                    } else if seq_item_indent.is_some_and(|si| ind > si) {
                        if let (Some(ref mut item), Some((k, v))) =
                            (&mut pending_model, line.split_once(':'))
                        {
                            apply_dsh_model_kv(item, k, v);
                        }
                        continue;
                    } else if seq_item_indent.is_none() {
                        // Map-style `models:\n  <model_id>:\n    displayName: ...`
                        let m_ind = *map_item_indent.get_or_insert(ind);
                        if ind == m_ind {
                            flush_pending(
                                &mut pending_model,
                                &cur_provider_display,
                                &mut out.custom_models,
                                &mut seen_custom,
                            );
                            if let Some((k, v)) = line.split_once(':') {
                                let mid = unquote_dsh_yaml_val(k);
                                if !mid.is_empty() {
                                    let mut item = DshCustomProviderModel {
                                        provider: prov.clone(),
                                        provider_display_name: cur_provider_display.clone(),
                                        id: mid,
                                        ..Default::default()
                                    };
                                    let v_trim = strip_dsh_yaml_inline_comment(v).trim();
                                    if let Some(inner) =
                                        v_trim.strip_prefix('{').and_then(|x| x.strip_suffix('}'))
                                    {
                                        for pair in inner.split(',') {
                                            if let Some((pk, pv)) = pair.split_once(':') {
                                                apply_dsh_model_kv(&mut item, pk, pv);
                                            }
                                        }
                                    }
                                    pending_model = Some(item);
                                }
                            }
                            continue;
                        }
                        if ind > m_ind {
                            if let (Some(ref mut item), Some((k, v))) =
                                (&mut pending_model, line.split_once(':'))
                            {
                                apply_dsh_model_kv(item, k, v);
                            }
                            continue;
                        }
                    }
                    continue;
                }

                // Inside `providers:` (outside `models:`):
                let pki = *provider_key_indent.get_or_insert(ind);
                if ind == pki {
                    if let Some((k, _)) = line.split_once(':') {
                        let p_name = unquote_dsh_yaml_val(k);
                        cur_provider = (!p_name.is_empty()).then_some(p_name);
                        cur_provider_display = None;
                    }
                } else if ind > pki && cur_provider.is_some() {
                    if let Some((k, v)) = line.split_once(':') {
                        let key_trim = k.trim();
                        if key_trim == "models" {
                            let v_clean = strip_dsh_yaml_inline_comment(v).trim();
                            if v_clean.is_empty() {
                                models_indent = Some(ind);
                                seq_item_indent = None;
                                map_item_indent = None;
                            } else if let Some(list) = parse_dsh_inline_yaml_list(v_clean) {
                                if let Some(ref prov) = cur_provider {
                                    for m in list {
                                        pending_model = Some(DshCustomProviderModel {
                                            provider: prov.clone(),
                                            provider_display_name: cur_provider_display.clone(),
                                            id: m,
                                            ..Default::default()
                                        });
                                        flush_pending(
                                            &mut pending_model,
                                            &cur_provider_display,
                                            &mut out.custom_models,
                                            &mut seen_custom,
                                        );
                                    }
                                }
                            }
                        } else if matches!(key_trim, "displayName" | "display_name" | "name") {
                            let disp = unquote_dsh_yaml_val(v);
                            if !disp.is_empty() {
                                // Backfill display name onto any models already parsed for this provider.
                                if let Some(ref prov) = cur_provider {
                                    for m in &mut out.custom_models {
                                        if m.provider == *prov && m.provider_display_name.is_none()
                                        {
                                            m.provider_display_name = Some(disp.clone());
                                        }
                                    }
                                }
                                cur_provider_display = Some(disp);
                            }
                        }
                    }
                }
            }
            flush_pending(
                &mut pending_model,
                &cur_provider_display,
                &mut out.custom_models,
                &mut seen_custom,
            );
        }
    }
    out
}

/// Parse single or `\n---\n`-concatenated `~/.dsh/profiles/{acp,desktop}/cordis.patch.yml`
/// documents into merged default model settings and custom `llm-pi-ai` provider models.
pub(crate) fn parse_dsh_profile_patch(yaml: &str) -> DshParsedProfile {
    let mut docs: Vec<String> = Vec::new();
    let mut cur = String::new();
    for line in yaml.lines() {
        let t = line.trim();
        if t == "---" || t == "..." {
            if !cur.trim().is_empty() {
                docs.push(std::mem::take(&mut cur));
            } else {
                cur.clear();
            }
        } else {
            cur.push_str(line);
            cur.push('\n');
        }
    }
    if !cur.trim().is_empty() {
        docs.push(cur);
    }

    let mut combined = DshParsedProfile::default();
    let mut seen: HashSet<(String, String)> = HashSet::new();
    for doc in docs {
        let parsed = parse_single_dsh_patch_doc(&doc);
        if combined.default_model.is_none() && parsed.default_model.is_some() {
            combined.default_model = parsed.default_model;
            combined.default_provider = parsed.default_provider;
        }
        if combined.default_effort.is_none() && parsed.default_effort.is_some() {
            combined.default_effort = parsed.default_effort;
        }
        for m in parsed.custom_models {
            if seen.insert((m.provider.to_ascii_lowercase(), m.id.to_ascii_lowercase())) {
                combined.custom_models.push(m);
            }
        }
    }
    combined
}

/// Parse default `model` and `reasoningEffort` from `~/.dsh/profiles/*/cordis.patch.yml`
/// under the `id: agent-default-model` entry.
#[allow(dead_code)]
pub(crate) fn parse_dsh_profile_defaults(yaml: &str) -> (Option<String>, Option<String>) {
    let parsed = parse_dsh_profile_patch(yaml);
    (parsed.default_model, parsed.default_effort)
}

/// Parse DeepSeek's live `GET https://api.deepseek.com/models` JSON response into `ModelOption`s,
/// preserving official display names, harness badges (e.g. `DeepSeek-V4.1-Flash (1214)`), and
/// per-model reasoning effort levels (always including `off` since DSH ACP allows disabling thinking).
pub(crate) fn parse_dsh_models_json(json_text: &str) -> Vec<ModelOption> {
    let Ok(val) = serde_json::from_str::<Value>(json_text) else {
        return Vec::new();
    };
    let Some(items) = val.get("data").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for item in items {
        let Some(id) = item
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        if !seen.insert(id.to_ascii_lowercase()) {
            continue;
        }
        let base_name = item
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(id);
        let badge = item
            .get("client_metadata")
            .and_then(|v| v.get("deepseek-harness"))
            .and_then(|v| v.get("badge"))
            .and_then(|v| v.get("text"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let label = match badge {
            Some(b) if !base_name.contains(b) => format!("{base_name} ({b})"),
            _ => base_name.to_string(),
        };

        let mut efforts: Vec<String> = Vec::new();
        let mut default_effort: Option<String> = None;
        if let Some(eff_obj) = item.get("effort").and_then(Value::as_object) {
            if let Some(levels) = eff_obj.get("supported_levels").and_then(Value::as_array) {
                efforts.push("off".to_string());
                for lv in levels {
                    if let Some(s) = lv
                        .as_str()
                        .map(|x| x.trim().to_ascii_lowercase())
                        .filter(|x| !x.is_empty())
                    {
                        efforts.push(s);
                    }
                }
                sort_efforts_canonical(&mut efforts);
            }
            default_effort = eff_obj
                .get("default_level")
                .and_then(Value::as_str)
                .map(|x| x.trim().to_ascii_lowercase())
                .filter(|x| !x.is_empty());
        }
        if efforts.is_empty() {
            efforts = str_vec(&DSH_EFFORTS);
        }

        out.push(ModelOption {
            id: id.to_string(),
            label,
            efforts,
            speed_tiers: Vec::new(),
            default_effort,
        });
    }
    out
}

/// Read-only HTTP fetch of DeepSeek's live `/models` listing using `~/.dsh/.credentials.yaml`
/// account token (`x-dsh-auth-token`) or fallback `DEEPSEEK_API_KEY` (`Authorization: Bearer`).
/// Passes auth headers via `curl -K -` stdin so tokens never appear in argv.
pub(crate) fn fetch_dsh_models_listing_sync(
    credentials_yaml: Option<&str>,
    api_key: Option<&str>,
) -> Option<String> {
    use std::io::Write;
    use std::process::Stdio;

    let mut cfg = String::new();
    if let Some(grant) = credentials_yaml.and_then(crate::core::quota::parse_dsh_credentials_yaml) {
        let tok = sanitize_dsh_curl_header_val(&grant.token);
        if tok.is_empty() {
            return None;
        }
        cfg.push_str(&format!("header = \"x-dsh-auth-token: {tok}\"\n"));
        cfg.push_str("header = \"x-client-platform: web\"\n");
        cfg.push_str(&format!(
            "header = \"x-client-version: {DSH_CLIENT_VERSION_HEADER}\"\n"
        ));
    } else if let Some(key) = api_key.map(str::trim).filter(|s| !s.is_empty()) {
        let clean = sanitize_dsh_curl_header_val(key);
        if clean.is_empty() {
            return None;
        }
        cfg.push_str(&format!("header = \"Authorization: Bearer {clean}\"\n"));
    } else {
        return None;
    }
    cfg.push_str("header = \"Accept: application/json\"\n");

    let mut child = Command::new("curl")
        .args([
            "-sS",
            "-f",
            "--max-time",
            "3",
            "-K",
            "-",
            DSH_MODELS_ENDPOINT,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(cfg.as_bytes());
    }
    let out = child.wait_with_output().ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8(out.stdout).ok()?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

pub(crate) fn build_dsh_catalog_from_texts(
    models_json: Option<&str>,
    profile_yaml: Option<&str>,
    recent: &[String],
) -> AgentModelCatalog {
    let mut models = models_json.map(parse_dsh_models_json).unwrap_or_default();
    let has_live = !models.is_empty();
    let mut seen: HashSet<String> = models.iter().map(|m| m.id.to_ascii_lowercase()).collect();

    let parsed_profile = profile_yaml
        .map(parse_dsh_profile_patch)
        .unwrap_or_default();

    if !parsed_profile.custom_models.is_empty() {
        let mut bare_counts: HashMap<String, usize> = HashMap::new();
        for m in &models {
            *bare_counts.entry(m.id.to_ascii_lowercase()).or_insert(0) += 1;
        }
        for cm in &parsed_profile.custom_models {
            *bare_counts.entry(cm.id.to_ascii_lowercase()).or_insert(0) += 1;
        }

        for cm in &parsed_profile.custom_models {
            let collides = bare_counts
                .get(&cm.id.to_ascii_lowercase())
                .copied()
                .unwrap_or(0)
                > 1;
            let final_id = if collides {
                format!("{}/{}", cm.provider, cm.id)
            } else {
                cm.id.clone()
            };
            let key = final_id.to_ascii_lowercase();
            if !seen.insert(key) {
                continue;
            }
            let prov_badge = cm
                .provider_display_name
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or(&cm.provider);
            let base_lbl = cm
                .display_name
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or(&cm.id);
            let label = if base_lbl.contains(&format!("({prov_badge})")) {
                base_lbl.to_string()
            } else {
                format!("{base_lbl} ({prov_badge})")
            };

            let (efforts, default_effort) = if cm.reasoning == Some(false) && cm.efforts.is_empty()
            {
                (vec!["off".to_string()], Some("off".to_string()))
            } else if !cm.efforts.is_empty() {
                let mut effs = cm.efforts.clone();
                if !effs.iter().any(|e| e == "off") {
                    effs.push("off".to_string());
                }
                sort_efforts_canonical(&mut effs);
                (effs, cm.default_effort.clone())
            } else {
                (str_vec(&DSH_EFFORTS), cm.default_effort.clone())
            };

            models.push(ModelOption {
                id: final_id,
                label,
                efforts,
                speed_tiers: Vec::new(),
                default_effort,
            });
        }
    }

    if !has_live && models.is_empty() {
        for (id, label) in [
            ("deepseek-flash", "DeepSeek-V4.1-Flash (1214)"),
            ("deepseek-v4-pro", "DeepSeek-V4-Pro"),
            ("deepseek-v4-flash", "deepseek-v4-flash"),
        ] {
            push_unique_model(&mut models, &mut seen, id, label, &DSH_EFFORTS);
        }
    }

    for raw in recent {
        let clean = raw.trim();
        if is_internal_placeholder_model(clean) {
            continue;
        }
        if models.iter().any(|m| {
            m.id.eq_ignore_ascii_case(clean)
                || m.label.eq_ignore_ascii_case(clean)
                || dsh_base_label(&m.label).eq_ignore_ascii_case(clean)
                || m.id
                    .split_once('/')
                    .is_some_and(|(_, bare)| bare.eq_ignore_ascii_case(clean))
        }) {
            continue;
        }
        push_unique_model(&mut models, &mut seen, clean, clean, &DSH_EFFORTS);
    }

    let default = parsed_profile
        .default_model
        .as_deref()
        .and_then(|pm| {
            if let Some(ref prov) = parsed_profile.default_provider {
                let qualified = format!("{prov}/{pm}");
                if let Some(found) = models
                    .iter()
                    .find(|m| m.id.eq_ignore_ascii_case(&qualified))
                {
                    return Some(found.id.clone());
                }
            }
            models
                .iter()
                .find(|m| {
                    m.id.eq_ignore_ascii_case(pm)
                        || dsh_base_label(&m.label).eq_ignore_ascii_case(pm)
                })
                .map(|m| m.id.clone())
        })
        .or_else(|| models.first().map(|m| m.id.clone()))
        .unwrap_or_else(|| "deepseek-flash".to_string());

    let mut all_efforts: Vec<String> = models
        .iter()
        .flat_map(|m| m.efforts.iter().cloned())
        .collect();
    if all_efforts.is_empty() {
        all_efforts = str_vec(&DSH_EFFORTS);
    } else {
        sort_efforts_canonical(&mut all_efforts);
    }

    let default_model_effort = models
        .iter()
        .find(|m| m.id == default)
        .and_then(|m| m.default_effort.as_deref());
    let allowed_refs: Vec<&str> = all_efforts.iter().map(String::as_str).collect();
    let default_effort = normalize_effort_choice(
        parsed_profile
            .default_effort
            .as_deref()
            .or(default_model_effort),
        &allowed_refs,
        "high",
    );

    AgentModelCatalog {
        default,
        default_effort,
        default_speed_tier: None,
        default_orchestrator: None,
        efforts: all_efforts,
        models,
    }
}

pub(crate) fn build_dsh_catalog(home: Option<&Path>, recent: &[String]) -> AgentModelCatalog {
    let Some(h) = home else {
        return build_dsh_catalog_from_texts(None, None, recent);
    };
    let mut profile_docs: Vec<String> = Vec::new();
    for rel in [
        ".dsh/profiles/acp/cordis.patch.yml",
        ".dsh/profiles/desktop/cordis.patch.yml",
    ] {
        if let Ok(text) = std::fs::read_to_string(h.join(rel)) {
            if !text.trim().is_empty() {
                profile_docs.push(text);
            }
        }
    }
    let profile_yaml = (!profile_docs.is_empty()).then(|| profile_docs.join("\n---\n"));
    let cred_yaml = std::fs::read_to_string(h.join(".dsh/.credentials.yaml")).ok();
    let api_key = std::env::var("DEEPSEEK_API_KEY")
        .ok()
        .filter(|s| !s.trim().is_empty());
    let live_json = fetch_dsh_models_listing_sync(cred_yaml.as_deref(), api_key.as_deref());
    build_dsh_catalog_from_texts(live_json.as_deref(), profile_yaml.as_deref(), recent)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aggregates_agy_models_by_base_id_and_preserves_fixed_orchestrators() {
        let out = "\
Fetching available models...
gemini-4-neon-high\tGemini Neon (High)
gemini-4-neon-xhigh\tGemini Neon (XHigh)
gemini-4-neon-medium\tGemini Neon (Medium)
gemini-4-neon-low\tGemini Neon (Low)
gemini-4-carbon-medium\tGemini Carbon (Medium)
gemini-4-carbon-high\tGemini Carbon (High)
gemini-4-carbon-low\tGemini Carbon (Low)
gemini-helium-high\tGemini Helium (High)
gemini-helium-xhigh\tGemini Helium (XHigh)
gemini-helium-medium\tGemini Helium (Medium)
gemini-helium-low\tGemini Helium (Low)
gemini-4-hydrogen-high\tGemini Hydrogen (High)
gemini-4-hydrogen-xhigh\tGemini Hydrogen (XHigh)
gemini-4-hydrogen-medium\tGemini Hydrogen (Medium)
gemini-4-hydrogen-low\tGemini Hydrogen (Low)
gemini-pro-orchestrator-neon\tOrchestrator (Neon)
gemini-pro-orchestrator\tOrchestrator (Carbon)
claude-opus-5-5-low\tClaude Opus 5.5 (Low)
claude-opus-5-5-medium\tClaude Opus 5.5 (Medium)
claude-opus-5-5-high\tClaude Opus 5.5 (High)
claude-sonnet-5-5-low\tClaude Sonnet 5.5 (Low)
claude-sonnet-5-5-medium\tClaude Sonnet 5.5 (Medium)
claude-sonnet-5-5-high\tClaude Sonnet 5.5 (High)
";
        let parsed = parse_agy_models_aggregated(out);
        assert_eq!(parsed.len(), 8, "{parsed:?}");

        assert_eq!(parsed[0].id, "gemini-4-neon");
        assert_eq!(parsed[0].label, "Gemini Neon");
        assert_eq!(parsed[0].efforts, vec!["low", "medium", "high", "xhigh"]);
        assert_eq!(parsed[0].default_effort.as_deref(), Some("high"));

        assert_eq!(parsed[1].id, "gemini-4-carbon");
        assert_eq!(parsed[1].label, "Gemini Carbon");
        assert_eq!(parsed[1].efforts, vec!["low", "medium", "high"]);
        assert_eq!(parsed[1].default_effort.as_deref(), Some("medium"));

        assert_eq!(parsed[2].id, "gemini-helium");
        assert_eq!(parsed[2].label, "Gemini Helium");
        assert_eq!(parsed[2].efforts, vec!["low", "medium", "high", "xhigh"]);
        assert_eq!(parsed[2].default_effort.as_deref(), Some("high"));

        assert_eq!(parsed[4].id, "gemini-pro-orchestrator-neon");
        assert_eq!(parsed[4].label, "Orchestrator (Neon)");
        assert!(parsed[4].efforts.is_empty());

        // Legacy `"Gemini 4 Neon (High)"` & `"Gemini 4 Carbon (Medium)"` resolve backward-compatibly!
        let (def, def_eff) = resolve_agy_default(&parsed, Some("Gemini 4 Neon (High)"));
        assert_eq!(def, "gemini-4-neon");
        assert_eq!(def_eff, "high");
        let (c_def, c_eff) = resolve_agy_default(&parsed, Some("Gemini 4 Carbon (Medium)"));
        assert_eq!(c_def, "gemini-4-carbon");
        assert_eq!(c_eff, "medium");
        let (h_def, h_eff) = resolve_agy_default(&parsed, Some("Gemini Helium (XHigh)"));
        assert_eq!(h_def, "gemini-helium");
        assert_eq!(h_eff, "xhigh");
    }

    #[test]
    fn builds_claude_codex_agy_catalogs_with_default_efforts_and_fallback() {
        let dir =
            std::env::temp_dir().join(format!("starfane-mod-{}", starfane_proto::id::new_id("T")));
        std::fs::create_dir_all(dir.join(".claude")).unwrap();
        std::fs::create_dir_all(dir.join(".codex")).unwrap();
        std::fs::create_dir_all(dir.join(".gemini/antigravity-cli")).unwrap();
        std::fs::write(
            dir.join(".claude/settings.json"),
            r#"{"model":"fable","effortLevel":"max","modelSettings":{"claude-fable-5-2":{"effortLevel":"medium"}}}"#,
        )
        .unwrap();
        std::fs::write(
            dir.join(".codex/config.toml"),
            "model = \"gpt-6.2-sol\"\nservice_tier = \"priority\"\nmodel_reasoning_effort = \"xhigh\"\n[other]\nmodel = \"ignored\"\n",
        )
        .unwrap();
        std::fs::write(
            dir.join(".gemini/antigravity-cli/settings.json"),
            r#"{"model":"Gemini 4 Neon (Medium)"}"#,
        )
        .unwrap();

        let cl = build_claude_catalog(Some(&dir), &["claude-opus-5-5".into()]);
        assert_eq!(cl.default, "fable");
        assert_eq!(cl.default_effort, "max");
        assert_eq!(cl.efforts, vec!["low", "medium", "high", "max"]);
        assert_eq!(cl.models[0].efforts, vec!["low", "medium", "high", "max"]);

        let cx = build_codex_catalog(Some(&dir), &["gpt-6.2-astra".into()]);
        assert_eq!(cx.default, "gpt-6.2-sol");
        assert_eq!(cx.default_effort, "xhigh");
        assert_eq!(cx.default_speed_tier.as_deref(), Some("fast"));
        assert_eq!(
            cx.efforts,
            vec![
                "low",
                "medium",
                "high",
                "xhigh",
                "max",
                "ultra",
                "persistent"
            ]
        );

        // Verify `.codex/models_cache.json` filtering and per-model effort & speed tier discovery.
        std::fs::write(
            dir.join(".codex/models_cache.json"),
            r#"{"models":[{"slug":"gpt-6.2-sol","display_name":"GPT-6.2-Sol","visibility":"list","additional_speed_tiers":["fast","ultrafast"],"supported_reasoning_levels":[{"effort":"low"},{"effort":"medium"},{"effort":"high"},{"effort":"xhigh"},{"effort":"max"},{"effort":"ultra"}]},{"slug":"gpt-6-luna","display_name":"GPT-6-Luna","visibility":"list","service_tiers":[{"id":"priority","name":"Fast"}],"supported_reasoning_levels":[{"effort":"low"},{"effort":"high"},{"effort":"max"}]},{"slug":"gpt-reserve","display_name":"GPT-Reserve","visibility":"hide","supported_reasoning_levels":[{"effort":"low"}]}]}"#,
        )
        .unwrap();
        let cx_cached = build_codex_catalog(Some(&dir), &[]);
        assert_eq!(cx_cached.models[0].id, "gpt-6.2-sol");
        assert_eq!(cx_cached.models[0].label, "GPT-6.2-Sol");
        assert!(cx_cached.models[0].efforts.contains(&"ultra".to_string()));
        assert_eq!(cx_cached.models[0].speed_tiers, vec!["fast", "ultrafast"]);
        let luna = cx_cached
            .models
            .iter()
            .find(|m| m.id == "gpt-6-luna")
            .unwrap();
        assert_eq!(luna.efforts, vec!["low", "high", "max"]);
        assert_eq!(luna.speed_tiers, vec!["fast"]);
        assert!(!cx_cached.models.iter().any(|m| m.id == "gpt-reserve"));

        // Non-existent agy binary falls back cleanly to built-in 8-model AGY 1.6.2 catalog
        // (`has_live_cli == false`) while filtering synthetic/worker/placeholder IDs.
        let (ag, ag_live_ok) = build_agy_catalog_with_status(
            Some(&dir),
            "/nonexistent/agy",
            &[
                "gemini-flash-worker-agy".into(),
                "MODEL_PLACEHOLDER_M427".into(),
                "<synthetic>".into(),
                "claude-opus-5.5".into(),
            ],
        );
        assert!(!ag_live_ok);
        assert_eq!(ag.models.len(), 8);
        assert_eq!(ag.default, "gemini-4-neon");
        assert_eq!(ag.default_effort, "medium");
        assert!(!ag.models.iter().any(|m| m.id == "gemini-flash-worker-agy"));
        assert!(!ag.models.iter().any(|m| m.id == "MODEL_PLACEHOLDER_M427"));
        assert!(!ag.models.iter().any(|m| m.id == "claude-opus-5.5"));
        assert!(!ag.models.iter().any(|m| m.id == "gpt-oss-120b"));
        assert!(ag
            .models
            .iter()
            .any(|m| m.id == "gemini-helium" && m.label == "Gemini Helium"));
        let orch = ag
            .models
            .iter()
            .find(|m| m.label == "Orchestrator (Neon)")
            .unwrap();
        assert!(orch.efforts.is_empty());
        let def_orch = ag.default_orchestrator.as_ref().unwrap();
        assert_eq!(def_orch.planner_model, "gemini-4-neon");
        assert_eq!(def_orch.planner_effort.as_deref(), Some("xhigh"));
        assert_eq!(
            def_orch.planner_label.as_deref(),
            Some("Gemini Neon (XHigh)")
        );
        assert_eq!(def_orch.executor_model, "gemini-helium");
        assert_eq!(def_orch.executor_effort.as_deref(), Some("high"));
        assert_eq!(
            def_orch.executor_label.as_deref(),
            Some("Gemini Helium (High)")
        );

        // Parse explicit `settings.json` `"orchestrator"` block (legacy `"Gemini 4 ..."` labels!) + enrich custom choices.
        std::fs::write(
            dir.join(".gemini/antigravity-cli/settings.json"),
            r#"{"model":"Orchestrator (Neon)","orchestrator":{"planner":"Gemini 4 Neon (XHigh)","executor":"Gemini 4 Carbon (Medium)"}}"#,
        )
        .unwrap();
        let ag_orch = build_agy_catalog(Some(&dir), "/nonexistent/agy", &[]);
        assert_eq!(ag_orch.default, "gemini-pro-orchestrator-neon");
        assert_eq!(ag_orch.default_effort, "");
        let parsed_orch = ag_orch.default_orchestrator.as_ref().unwrap();
        assert_eq!(parsed_orch.planner_model, "gemini-4-neon");
        assert_eq!(parsed_orch.planner_effort.as_deref(), Some("xhigh"));
        assert_eq!(parsed_orch.executor_model, "gemini-4-carbon");
        assert_eq!(parsed_orch.executor_effort.as_deref(), Some("medium"));
        assert_eq!(
            parsed_orch.executor_label.as_deref(),
            Some("Gemini Carbon (Medium)")
        );

        // Verify fallback to `gemini-4-hydrogen` when `gemini-helium` is absent from catalog.
        let no_helium_models: Vec<ModelOption> = ag_orch
            .models
            .iter()
            .filter(|m| m.id != "gemini-helium")
            .cloned()
            .collect();
        let fb_orch = resolve_agy_default_orchestrator(&no_helium_models, None);
        assert_eq!(fb_orch.executor_model, "gemini-4-hydrogen");
        assert_eq!(
            fb_orch.executor_label.as_deref(),
            Some("Gemini Hydrogen (High)")
        );

        // Verify Enterprise `gemini-4-argon` / `gemini-3.8-flash` label formatting remains backward-compatible.
        assert_eq!(
            format_agy_model_label_from_catalog(&ag_orch.models, "gemini-4-argon", Some("high")),
            "Gemini Argon (High)"
        );
        assert_eq!(
            format_agy_model_label_from_catalog(
                &ag_orch.models,
                "gemini-3.8-flash",
                Some("medium")
            ),
            "Gemini 3.8 Flash (Medium)"
        );

        let mut custom = starfane_proto::AgyOrchestratorConfig {
            planner_model: "gemini-4-hydrogen-xhigh".into(),
            planner_effort: None,
            planner_label: None,
            executor_model: "claude-opus-5-5".into(),
            executor_effort: Some("high".into()),
            executor_label: None,
        };
        enrich_agy_orchestrator_config(&ag_orch.models, &mut custom);
        assert_eq!(custom.planner_model, "gemini-4-hydrogen");
        assert_eq!(custom.planner_effort.as_deref(), Some("xhigh"));
        assert_eq!(
            custom.planner_label.as_deref(),
            Some("Gemini Hydrogen (XHigh)")
        );
        assert_eq!(
            custom.executor_label.as_deref(),
            Some("Claude Opus 5.5 (High)")
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn merge_observed_session_models_and_fingerprint_detect_new_releases() {
        let mut cat = builtin_model_catalog();
        merge_observed_session_models(
            &mut cat,
            &[
                (starfane_proto::AgentKind::Codex, "gpt-6.4-nova".into()),
                (starfane_proto::AgentKind::Codex, "codex-auto-review".into()),
                (starfane_proto::AgentKind::Agy, "gemini-5-alpha-high".into()),
                (
                    starfane_proto::AgentKind::Agy,
                    "gemini-flash-worker-agy".into(),
                ),
            ],
        );
        assert!(cat.codex.models.iter().any(|m| m.id == "gpt-6.4-nova"));
        assert!(!cat.codex.models.iter().any(|m| m.id == "codex-auto-review"));
        assert!(cat.agy.models.iter().any(|m| m.id == "gemini-5-alpha"));
        assert!(!cat
            .agy
            .models
            .iter()
            .any(|m| m.id == "gemini-flash-worker-agy"));

        let home = std::env::temp_dir().join(format!(
            "starfane-mod-fp-{}",
            starfane_proto::id::new_id("T")
        ));
        std::fs::create_dir_all(home.join(".codex")).unwrap();
        let fp1 = local_model_catalog_fingerprint(Some(&home), None);
        std::fs::write(home.join(".codex/models_cache.json"), "{\"models\":[]}").unwrap();
        let fp2 = local_model_catalog_fingerprint(Some(&home), None);
        assert_ne!(fp1, fp2);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn parses_live_dsh_models_json_and_profile_defaults_without_duplicating_labels() {
        let sample_json = r#"{
          "object": "list",
          "data": [
            {
              "id": "deepseek-flash",
              "name": "DeepSeek-V4.1-Flash",
              "effort": { "supported_levels": ["low", "high", "max"], "default_level": "high" },
              "client_metadata": { "deepseek-harness": { "badge": { "text": "1214", "tone": "info" } } }
            },
            {
              "id": "deepseek-v4-pro",
              "name": "DeepSeek-V4-Pro",
              "effort": { "supported_levels": ["low", "high", "max"], "default_level": "high" }
            },
            {
              "id": "deepseek-v4.2-ultra",
              "name": "DeepSeek-V4.2-Ultra",
              "effort": { "supported_levels": ["low", "medium", "high", "max"], "default_level": "max" }
            }
          ]
        }"#;
        let profile_yaml = r#"
- id: agent-default-model
  name: "@deepseek-ai/dsh-agent-default-model"
  config:
    provider: deepseek-account
    model: deepseek-v4-pro
    reasoningEffort: max
- id: ui-chat
  config:
    model: unrelated-should-be-ignored
"#;
        let dsh_cat = build_dsh_catalog_from_texts(
            Some(sample_json),
            Some(profile_yaml),
            &["DeepSeek-V4.1-Flash".to_string()],
        );
        assert_eq!(dsh_cat.default, "deepseek-v4-pro");
        assert_eq!(dsh_cat.default_effort, "max");
        assert_eq!(dsh_cat.models.len(), 3, "{:?}", dsh_cat.models);
        assert_eq!(dsh_cat.models[0].id, "deepseek-flash");
        assert_eq!(dsh_cat.models[0].label, "DeepSeek-V4.1-Flash (1214)");
        assert_eq!(dsh_cat.models[0].efforts, vec!["off", "low", "high", "max"]);
        assert_eq!(dsh_cat.models[2].id, "deepseek-v4.2-ultra");
        assert_eq!(
            dsh_cat.models[2].efforts,
            vec!["off", "low", "medium", "high", "max"]
        );

        let mut full = builtin_model_catalog();
        full.dsh = dsh_cat;
        merge_observed_session_models(
            &mut full,
            &[
                (starfane_proto::AgentKind::Dsh, "DeepSeek-V4.1-Flash".into()),
                (starfane_proto::AgentKind::Dsh, "deepseek-v4.3-exp".into()),
            ],
        );
        assert_eq!(full.dsh.models.len(), 4, "{:?}", full.dsh.models);
        assert!(full.dsh.models.iter().any(|m| m.id == "deepseek-v4.3-exp"));
    }

    #[test]
    fn codex_custom_model_catalog_json_and_none_reasoning_clamp_are_resolved() {
        let home = std::env::temp_dir().join(format!(
            "starfane-cx-custom-{}",
            starfane_proto::id::new_id("T")
        ));
        std::fs::create_dir_all(home.join(".codex")).unwrap();
        std::fs::create_dir_all(home.join(".gemini/antigravity-cli/updater")).unwrap();

        let cfg = r#"
model = "gpt-6.3-astra"
developer_instructions = """
[section_like_line_inside_multiline_string]
model = "wrong"
"""
model_catalog_json = "cc-switch-model-catalog.json"
model_reasoning_effort = "none"
"#;
        let stale_cache = r#"{
          "models": [
            {
              "slug": "gpt-6.3-astra",
              "display_name": "gpt-6.3-astra",
              "default_reasoning_level": "none",
              "supported_reasoning_levels": [{"effort": "none"}]
            },
            {
              "slug": "gpt-6.2-sol",
              "display_name": "gpt-6.2-sol",
              "default_reasoning_level": "none",
              "supported_reasoning_levels": [{"effort": "none"}]
            },
            {
              "slug": "gpt-6.3-astra-audio",
              "display_name": "gpt-6.3-astra-audio",
              "default_reasoning_level": "none",
              "supported_reasoning_levels": [{"effort": "none"}]
            }
          ]
        }"#;
        let custom_cat = r#"{
          "models": [
            {
              "slug": "gpt-6.3-astra",
              "display_name": "gpt-6.3-astra",
              "default_reasoning_level": "low",
              "supported_reasoning_levels": [
                {"effort": "low"},
                {"effort": "medium"},
                {"effort": "high"},
                {"effort": "xhigh"},
                {"effort": "max"},
                {"effort": "persistent"}
              ]
            }
          ]
        }"#;
        std::fs::write(home.join(".codex/config.toml"), cfg).unwrap();
        std::fs::write(home.join(".codex/models_cache.json"), stale_cache).unwrap();
        let fp_before = local_model_catalog_fingerprint(Some(&home), None);
        std::fs::write(home.join(".codex/cc-switch-model-catalog.json"), custom_cat).unwrap();
        let fp_after_custom = local_model_catalog_fingerprint(Some(&home), None);
        assert_ne!(
            fp_before, fp_after_custom,
            "model_catalog_json change must invalidate local catalog fingerprint"
        );
        std::fs::write(
            home.join(".gemini/antigravity-cli/updater/update_status.json"),
            r#"{"success":true}"#,
        )
        .unwrap();
        std::fs::write(
            home.join(".gemini/antigravity-cli/last_check.timestamp"),
            "1797261000",
        )
        .unwrap();
        let fp_after_updater = local_model_catalog_fingerprint(Some(&home), None);
        assert_eq!(
            fp_after_custom, fp_after_updater,
            "volatile AGY update_status.json and last_check.timestamp must not thrash catalog fingerprint"
        );

        let cat = build_codex_catalog(Some(&home), &[]);
        assert_eq!(cat.default, "gpt-6.3-astra");
        assert_ne!(
            cat.default_effort, "none",
            "model_reasoning_effort='none' must never clamp catalog default_effort to none"
        );
        let astra = cat.models.iter().find(|m| m.id == "gpt-6.3-astra").unwrap();
        assert_eq!(astra.label, "GPT-6.3-Astra");
        assert_eq!(
            astra.efforts,
            vec!["low", "medium", "high", "xhigh", "max", "persistent"]
        );
        assert_eq!(astra.default_effort.as_deref(), Some("low"));
        assert_eq!(astra.speed_tiers, vec!["fast", "ultrafast"]);

        // `gpt-6.2-sol` wasn't in `custom_cat` and had placeholder `["none"]` in `models_cache.json`:
        // mainline reasoning fallback must upgrade it to full `CODEX_EFFORTS` + `"medium"` default!
        let sol = cat.models.iter().find(|m| m.id == "gpt-6.2-sol").unwrap();
        assert_eq!(sol.label, "GPT-6.2-Sol");
        assert_eq!(sol.efforts, str_vec(&CODEX_EFFORTS));
        assert_eq!(sol.default_effort.as_deref(), Some("medium"));

        // Non-reasoning `-audio` slug keeps its explicit `["none"]` without false upgrade.
        let audio = cat
            .models
            .iter()
            .find(|m| m.id == "gpt-6.3-astra-audio")
            .unwrap();
        assert_eq!(audio.efforts, vec!["none"]);

        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn parses_concatenated_dsh_cordis_patch_profiles_and_qualifies_colliding_providers() {
        let live_json = r#"{
          "object": "list",
          "data": [
            {
              "id": "deepseek-flash",
              "name": "DeepSeek-V4.1-Flash",
              "effort": { "supported_levels": ["low", "high", "max"], "default_level": "high" }
            },
            {
              "id": "deepseek-v4-pro",
              "name": "DeepSeek-V4-Pro",
              "effort": { "supported_levels": ["low", "high", "max"], "default_level": "high" }
            }
          ]
        }"#;
        // Concatenated `acp/cordis.patch.yml` (indentless `- id:` under `models:`) + `\n---\n` + `desktop/cordis.patch.yml`
        // + a second custom provider with map-style `models:` to test cross-provider collisions.
        let concatenated_profiles = r#"
- id: llm-pi-ai
  config:
    providers:
      sbtunnel:
        displayName: SB Tunnel
        models:
        - id: deepseek-v4-pro
        - id: deepseek-v4.1-flash-1214
        - id: kimi-k3.1-pro
          displayName: Kimi K3.1 Pro
        - id: fast-no-think
          reasoning: false
        headers: {}
---
- id: agent-default-model
  config:
    provider: sbtunnel
    model: deepseek-v4-pro
    reasoningEffort: high
- id: llm-pi-ai
  config:
    providers:
      sbtunnel:
        displayName: SB Tunnel
        models:
          - id: deepseek-v4-pro
          - id: glm-5.4
      altproxy:
        displayName: Alt Proxy
        models:
          glm-5.4:
            displayName: GLM 5.4
            reasoning: true
"#;
        let cat = build_dsh_catalog_from_texts(Some(live_json), Some(concatenated_profiles), &[]);
        // `agent-default-model` specified `provider: sbtunnel, model: deepseek-v4-pro`, which collided
        // with official `deepseek-v4-pro` -> must resolve to `sbtunnel/deepseek-v4-pro`!
        assert_eq!(cat.default, "sbtunnel/deepseek-v4-pro");
        assert_eq!(cat.default_effort, "high");

        // Official `deepseek-v4-pro` stays unqualified, while `sbtunnel`'s colliding entry is qualified.
        assert!(cat.models.iter().any(|m| m.id == "deepseek-v4-pro"));
        let sb_pro = cat
            .models
            .iter()
            .find(|m| m.id == "sbtunnel/deepseek-v4-pro")
            .expect("expected sbtunnel/deepseek-v4-pro");
        assert_eq!(sb_pro.label, "deepseek-v4-pro (SB Tunnel)");

        // Unique custom model keeps clean ID + provider badge.
        let sb_1214 = cat
            .models
            .iter()
            .find(|m| m.id == "deepseek-v4.1-flash-1214")
            .expect("expected deepseek-v4.1-flash-1214");
        assert_eq!(sb_1214.label, "deepseek-v4.1-flash-1214 (SB Tunnel)");

        let kimi = cat
            .models
            .iter()
            .find(|m| m.id == "kimi-k3.1-pro")
            .expect("expected kimi-k3.1-pro");
        assert_eq!(kimi.label, "Kimi K3.1 Pro (SB Tunnel)");

        let no_think = cat
            .models
            .iter()
            .find(|m| m.id == "fast-no-think")
            .expect("expected fast-no-think");
        assert_eq!(no_think.efforts, vec!["off"]);

        // `glm-5.4` exists in both `sbtunnel` and `altproxy` -> both qualified!
        assert!(cat.models.iter().any(|m| m.id == "sbtunnel/glm-5.4"));
        assert!(cat.models.iter().any(|m| m.id == "altproxy/glm-5.4"));
    }

    #[cfg(unix)]
    #[test]
    fn run_agy_models_with_timeout_kills_hung_command() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!(
            "starfane-agy-to-{}",
            starfane_proto::id::new_id("T")
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let slow_bin = dir.join("fake-slow-agy.sh");
        std::fs::write(&slow_bin, "#!/bin/sh\nsleep 5\n").unwrap();
        std::fs::set_permissions(&slow_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        let start = std::time::Instant::now();
        let timed_out = run_agy_models_with_timeout(
            &slow_bin.to_string_lossy(),
            std::time::Duration::from_millis(80),
        );
        assert!(timed_out.is_none());
        assert!(start.elapsed() < std::time::Duration::from_secs(2));

        let fast_bin = dir.join("fake-fast-agy.sh");
        std::fs::write(
            &fast_bin,
            "#!/bin/sh\nprintf 'gemini-helium-high\\tGemini Helium (High)\\n'\n",
        )
        .unwrap();
        std::fs::set_permissions(&fast_bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let ok = run_agy_models_with_timeout(
            &fast_bin.to_string_lossy(),
            std::time::Duration::from_secs(2),
        );
        assert_eq!(
            ok.as_deref(),
            Some("gemini-helium-high\tGemini Helium (High)\n")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_recent_cc_switch_models_reads_sqlite_in_process_and_caches_by_sig() {
        let home = std::env::temp_dir().join(format!(
            "starfane-cc-ro-{}",
            starfane_proto::id::new_id("T")
        ));
        let cc_dir = home.join(".cc-switch");
        std::fs::create_dir_all(&cc_dir).unwrap();
        let db_path = cc_dir.join("cc-switch.db");
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute(
            "CREATE TABLE proxy_request_logs (app_type TEXT, model TEXT, created_at INTEGER)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO proxy_request_logs VALUES ('claude', 'claude-opus-5-5', 100), ('codex', 'gpt-6.3-astra', 200), ('agy', 'gemini-4-neon', 300), ('deepseek', 'deepseek-v4-pro', 400), ('agy', '<synthetic>', 500)",
            [],
        )
        .unwrap();
        drop(conn);

        let first = read_recent_cc_switch_models(&home);
        assert_eq!(first.claude, vec!["claude-opus-5-5"]);
        assert_eq!(first.codex, vec!["gpt-6.3-astra"]);
        assert_eq!(first.agy, vec!["gemini-4-neon"]);
        assert_eq!(first.dsh, vec!["deepseek-v4-pro"]);

        // Second read hits cache cleanly.
        let cached = read_recent_cc_switch_models(&home);
        assert_eq!(cached.agy, vec!["gemini-4-neon"]);

        let _ = std::fs::remove_dir_all(&home);
    }
}
