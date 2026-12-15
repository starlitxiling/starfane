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
pub fn discover_model_catalog(agy_bin: &str) -> ModelCatalog {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let cc_models = home
        .as_deref()
        .map(read_recent_cc_switch_models)
        .unwrap_or_default();

    let claude = build_claude_catalog(home.as_deref(), &cc_models.claude);
    let codex = build_codex_catalog(home.as_deref(), &cc_models.codex);
    let agy = build_agy_catalog(home.as_deref(), agy_bin, &cc_models.agy);
    let dsh = build_dsh_catalog(home.as_deref(), &cc_models.dsh);

    ModelCatalog {
        claude,
        codex,
        agy,
        dsh,
    }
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
    let mut out = Vec::with_capacity(8);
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
    }
    if let Some(bin) = agy_bin.map(str::trim).filter(|s| !s.is_empty()) {
        out.push(meta_sig(Path::new(bin)));
    }
    out
}

/// Merge model IDs observed in live/suspended Starfane sessions on the same host into `cat`
/// so newly released models already running in terminals immediately appear in pickers.
pub(crate) fn merge_observed_session_models(
    cat: &mut ModelCatalog,
    observed: &[(starfane_proto::AgentKind, String)],
) {
    for (agent, raw) in observed {
        let clean = raw.trim();
        if clean.is_empty()
            || clean == "<synthetic>"
            || clean == "codex-auto-review"
            || clean == "gemini-flash-worker-agy"
            || clean.contains("-tiered-")
        {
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
                        label: clean.to_string(),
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
                let (base, eff) = split_agy_id_effort(&norm);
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
                        label: base.to_string(),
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

#[derive(Default)]
struct RecentCcModels {
    claude: Vec<String>,
    codex: Vec<String>,
    agy: Vec<String>,
    dsh: Vec<String>,
}

fn read_recent_cc_switch_models(home: &Path) -> RecentCcModels {
    let db = home.join(".cc-switch/cc-switch.db");
    if !db.is_file() {
        return RecentCcModels::default();
    }
    let sql = "SELECT app_type, model, MAX(created_at) AS ts FROM proxy_request_logs WHERE model IS NOT NULL AND model != '' GROUP BY app_type, model ORDER BY ts DESC LIMIT 60;";
    let Ok(out) = Command::new("sqlite3")
        .arg("-readonly")
        .arg("-json")
        .arg(&db)
        .arg(sql)
        .output()
    else {
        return RecentCcModels::default();
    };
    if !out.status.success() {
        return RecentCcModels::default();
    }
    let Ok(rows) = serde_json::from_slice::<Vec<Value>>(&out.stdout) else {
        return RecentCcModels::default();
    };
    let mut res = RecentCcModels::default();
    for r in rows {
        let app = r.get("app_type").and_then(Value::as_str).unwrap_or("");
        let m = r
            .get("model")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if m.is_empty() || m == "<synthetic>" || m == "codex-auto-review" {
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

pub(crate) fn parse_codex_models_cache_text(text: &str) -> Vec<ModelOption> {
    let Ok(root) = serde_json::from_str::<Value>(text) else {
        return Vec::new();
    };
    let Some(items) = root.get("models").and_then(Value::as_array) else {
        return Vec::new();
    };

    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for item in items {
        let Some(slug) = item
            .get("slug")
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
        let label = item
            .get("display_name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(slug)
            .to_string();
        let default_effort = item
            .get("default_reasoning_level")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty());
        let mut efforts: Vec<String> = item
            .get("supported_reasoning_levels")
            .and_then(Value::as_array)
            .map(|levels| {
                levels
                    .iter()
                    .filter_map(|lvl| {
                        lvl.get("effort")
                            .and_then(Value::as_str)
                            .map(|s| s.trim().to_ascii_lowercase())
                            .filter(|s| !s.is_empty())
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        if efforts.is_empty() {
            efforts = str_vec(&CODEX_EFFORTS);
        } else {
            sort_efforts_canonical(&mut efforts);
        }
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
        if speed_tiers.is_empty() {
            speed_tiers = str_vec(codex_fallback_speed_tiers(slug));
        } else {
            sort_speed_tiers_canonical(&mut speed_tiers);
        }
        out.push(ModelOption {
            id: slug.to_string(),
            label,
            efforts,
            speed_tiers,
            default_effort,
        });
    }
    out
}

fn read_codex_models_cache(home: Option<&Path>) -> Vec<ModelOption> {
    let Some(h) = home else {
        return Vec::new();
    };
    let Ok(text) = std::fs::read_to_string(h.join(".codex/models_cache.json")) else {
        return Vec::new();
    };
    parse_codex_models_cache_text(&text)
}

pub(crate) fn build_codex_catalog(home: Option<&Path>, recent: &[String]) -> AgentModelCatalog {
    let config_toml = home.and_then(|h| std::fs::read_to_string(h.join(".codex/config.toml")).ok());
    let cached = read_codex_models_cache(home);
    build_codex_catalog_from_parts(config_toml.as_deref(), cached, recent)
}

pub(crate) fn build_codex_catalog_from_texts(
    config_toml: Option<&str>,
    models_cache_json: Option<&str>,
    recent: &[String],
) -> AgentModelCatalog {
    let cached = models_cache_json
        .map(parse_codex_models_cache_text)
        .unwrap_or_default();
    build_codex_catalog_from_parts(config_toml, cached, recent)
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
    let default_effort =
        normalize_effort_choice(default_effort_raw.as_deref(), &CODEX_EFFORTS, "high");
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
            &default,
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
        push_unique_model_with_tiers(
            &mut models,
            &mut seen,
            m,
            m,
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
            id,
            &CODEX_EFFORTS,
            codex_fallback_speed_tiers(id),
        );
    }

    let mut all_efforts: Vec<String> = models
        .iter()
        .flat_map(|m| m.efforts.iter().cloned())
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
            order.push(key);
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
            Some(opt)
        })
        .collect()
}

fn builtin_agy_models() -> Vec<ModelOption> {
    vec![
        ModelOption {
            id: "gemini-4-neon".into(),
            label: "Gemini 4 Neon".into(),
            efforts: str_vec(&["low", "medium", "high", "xhigh"]),
            speed_tiers: Vec::new(),
            default_effort: None,
        },
        ModelOption {
            id: "gemini-4-carbon".into(),
            label: "Gemini 4 Carbon".into(),
            efforts: str_vec(&["low", "medium", "high"]),
            speed_tiers: Vec::new(),
            default_effort: None,
        },
        ModelOption {
            id: "gemini-4-argon".into(),
            label: "Gemini 4 Argon".into(),
            efforts: str_vec(&["low", "medium", "high"]),
            speed_tiers: Vec::new(),
            default_effort: None,
        },
        ModelOption {
            id: "gemini-4-hydrogen".into(),
            label: "Gemini 4 Hydrogen".into(),
            efforts: str_vec(&["low", "medium", "high", "xhigh"]),
            speed_tiers: Vec::new(),
            default_effort: None,
        },
        ModelOption {
            id: "gemini-3.8-flash".into(),
            label: "Gemini 3.8 Flash".into(),
            efforts: str_vec(&["low", "medium", "high"]),
            speed_tiers: Vec::new(),
            default_effort: None,
        },
        ModelOption {
            id: "claude-opus-5-5".into(),
            label: "Claude Opus 5.5".into(),
            efforts: str_vec(&["low", "medium", "high"]),
            speed_tiers: Vec::new(),
            default_effort: None,
        },
        ModelOption {
            id: "claude-sonnet-5-5".into(),
            label: "Claude Sonnet 5.5".into(),
            efforts: str_vec(&["low", "medium", "high"]),
            speed_tiers: Vec::new(),
            default_effort: None,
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
            id: "gemini-pro-orchestrator-argon".into(),
            label: "Orchestrator (Argon)".into(),
            efforts: Vec::new(),
            speed_tiers: Vec::new(),
            default_effort: None,
        },
        ModelOption {
            id: "gpt-oss-120b".into(),
            label: "GPT-OSS 120B".into(),
            efforts: str_vec(&["medium"]),
            speed_tiers: Vec::new(),
            default_effort: None,
        },
    ]
}

pub(crate) fn build_agy_catalog_from_texts(
    agy_models_stdout: Option<&str>,
    settings_json_text: Option<&str>,
    recent: &[String],
) -> AgentModelCatalog {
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
            if clean.is_empty()
                || clean == "<synthetic>"
                || clean == "gemini-flash-worker-agy"
                || clean.contains("-tiered-")
            {
                continue;
            }
            let normalized = match clean.to_ascii_lowercase().as_str() {
                "claude-opus-5.5" => "claude-opus-5-5",
                "claude-sonnet-5.5" => "claude-sonnet-5-5",
                _ => clean,
            };
            let (base, eff) = split_agy_id_effort(normalized);
            let key = base.to_ascii_lowercase();
            if seen.insert(key) {
                let mut effs = Vec::new();
                if let Some(e) = eff {
                    effs.push(e.to_string());
                }
                models.push(ModelOption {
                    id: base.to_string(),
                    label: base.to_string(),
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
    AgentModelCatalog {
        default,
        default_effort,
        default_speed_tier: None,
        default_orchestrator,
        efforts: all_efforts,
        models,
    }
}

pub(crate) fn build_agy_catalog(
    home: Option<&Path>,
    agy_bin: &str,
    recent: &[String],
) -> AgentModelCatalog {
    let stdout = if agy_bin.trim().is_empty() {
        None
    } else {
        Command::new(agy_bin)
            .arg("models")
            .output()
            .ok()
            .filter(|o| o.status.success())
            .and_then(|o| String::from_utf8(o.stdout).ok())
    };
    let settings_text = home.and_then(|h| {
        std::fs::read_to_string(h.join(".gemini/antigravity-cli/settings.json")).ok()
    });
    build_agy_catalog_from_texts(stdout.as_deref(), settings_text.as_deref(), recent)
}

/// Format an AGY `(model, effort)` into its exact display label using catalog `models`
/// first, falling back to `starfane_adapters::format_agy_model_display_label`.
pub(crate) fn format_agy_model_label_from_catalog(
    models: &[ModelOption],
    model: &str,
    effort: Option<&str>,
) -> String {
    let trimmed = model.trim();
    if starfane_adapters::is_fixed_effort_agy_model(trimmed) {
        return starfane_adapters::agy_orchestrator_display_label(trimmed);
    }
    let (base_id, id_eff) = split_agy_id_effort(trimmed);
    let eff = effort.map(str::trim).filter(|s| !s.is_empty()).or(id_eff);
    if let Some(found) = models
        .iter()
        .find(|m| m.id.eq_ignore_ascii_case(base_id) || m.label.eq_ignore_ascii_case(base_id))
    {
        let base_lbl = found.label.trim();
        return match eff {
            Some(e) if !base_lbl.is_empty() => format!(
                "{base_lbl} ({})",
                starfane_adapters::format_agy_effort_display(e)
            ),
            _ => base_lbl.to_string(),
        };
    }
    starfane_adapters::format_agy_model_display_label(base_id, eff)
}

/// Normalize base model IDs and populate exact `planner_label` / `executor_label` from `models`.
pub(crate) fn enrich_agy_orchestrator_config(
    models: &[ModelOption],
    cfg: &mut starfane_proto::AgyOrchestratorConfig,
) {
    let (pm_base, pm_eff_from_id) = split_agy_id_effort(&cfg.planner_model);
    let planner_model = pm_base.to_string();
    let planner_effort = cfg
        .planner_effort
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_ascii_lowercase())
        .or_else(|| pm_eff_from_id.map(str::to_string));

    let (em_base, em_eff_from_id) = split_agy_id_effort(&cfg.executor_model);
    let executor_model = em_base.to_string();
    let executor_effort = cfg
        .executor_effort
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_ascii_lowercase())
        .or_else(|| em_eff_from_id.map(str::to_string));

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
    let found = models.iter().find(|m| {
        m.id.eq_ignore_ascii_case(sv)
            || m.id.eq_ignore_ascii_case(id_base)
            || m.label.eq_ignore_ascii_case(sv)
            || m.label.eq_ignore_ascii_case(lbl_base)
    })?;
    let eff = lbl_eff
        .or(id_eff)
        .map(str::to_string)
        .filter(|e| found.efforts.iter().any(|x| x == e))
        .or_else(|| {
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

    let (planner_model, planner_effort, planner_label) =
        resolve_agy_orchestrator_entry(models, raw_planner, "gemini-4-neon", "xhigh");
    let (executor_model, executor_effort, executor_label) =
        resolve_agy_orchestrator_entry(models, raw_executor, "gemini-4-hydrogen", "high");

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
    let s = raw.trim();
    if s.len() >= 2
        && ((s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\'')))
    {
        s[1..s.len() - 1].trim().to_string()
    } else {
        s.to_string()
    }
}

/// Parse default `model` and `reasoningEffort` from `~/.dsh/profiles/*/cordis.patch.yml`
/// under the `id: agent-default-model` entry.
pub(crate) fn parse_dsh_profile_defaults(yaml: &str) -> (Option<String>, Option<String>) {
    let mut in_target = false;
    let mut in_config = false;
    let mut config_indent: Option<usize> = None;
    let mut model: Option<String> = None;
    let mut effort: Option<String> = None;

    for raw_line in yaml.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let indent = raw_line.len() - raw_line.trim_start().len();

        if trimmed.starts_with("- ") {
            in_target = false;
            in_config = false;
            config_indent = None;
            if let Some(rest) = trimmed.strip_prefix("- ") {
                if let Some((k, v)) = rest.split_once(':') {
                    if k.trim() == "id" && unquote_dsh_yaml_val(v) == "agent-default-model" {
                        in_target = true;
                    }
                }
            }
            continue;
        }
        if !in_target {
            continue;
        }
        if let Some(ci) = config_indent {
            if indent <= ci {
                in_config = false;
                config_indent = None;
            }
        }
        if !in_config {
            if trimmed == "config:" {
                in_config = true;
                config_indent = Some(indent);
            }
            continue;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            let val = unquote_dsh_yaml_val(v);
            if val.is_empty() {
                continue;
            }
            match k.trim() {
                "model" => model = Some(val),
                "reasoningEffort" | "reasoning_effort" => effort = Some(val.to_ascii_lowercase()),
                _ => {}
            }
        }
    }
    (model, effort)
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

    if !has_live {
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
        if clean.is_empty() {
            continue;
        }
        if models.iter().any(|m| {
            m.id.eq_ignore_ascii_case(clean)
                || m.label.eq_ignore_ascii_case(clean)
                || dsh_base_label(&m.label).eq_ignore_ascii_case(clean)
        }) {
            continue;
        }
        push_unique_model(&mut models, &mut seen, clean, clean, &DSH_EFFORTS);
    }

    let (prof_model, prof_effort) = profile_yaml
        .map(parse_dsh_profile_defaults)
        .unwrap_or((None, None));

    let default = prof_model
        .and_then(|pm| {
            models
                .iter()
                .find(|m| {
                    m.id.eq_ignore_ascii_case(&pm)
                        || dsh_base_label(&m.label).eq_ignore_ascii_case(&pm)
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
        prof_effort.as_deref().or(default_model_effort),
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
    let profile_yaml = std::fs::read_to_string(h.join(".dsh/profiles/desktop/cordis.patch.yml"))
        .ok()
        .or_else(|| std::fs::read_to_string(h.join(".dsh/profiles/acp/cordis.patch.yml")).ok());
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
gemini-4-neon-high\tGemini 4 Neon (High)
gemini-4-neon-xhigh\tGemini 4 Neon (XHigh)
gemini-4-neon-medium\tGemini 4 Neon (Medium)
gemini-4-neon-low\tGemini 4 Neon (Low)
gemini-4-carbon-medium\tGemini 4 Carbon (Medium)
gemini-4-carbon-high\tGemini 4 Carbon (High)
gemini-4-carbon-low\tGemini 4 Carbon (Low)
gemini-pro-orchestrator-neon\tOrchestrator (Neon)
gemini-pro-orchestrator\tOrchestrator (Carbon)
gpt-oss-120b-medium\tGPT-OSS 120B (Medium)
";
        let parsed = parse_agy_models_aggregated(out);
        assert_eq!(parsed.len(), 5, "{parsed:?}");

        assert_eq!(parsed[0].id, "gemini-4-neon");
        assert_eq!(parsed[0].label, "Gemini 4 Neon");
        assert_eq!(parsed[0].efforts, vec!["low", "medium", "high", "xhigh"]);

        assert_eq!(parsed[1].id, "gemini-4-carbon");
        assert_eq!(parsed[1].efforts, vec!["low", "medium", "high"]);

        assert_eq!(parsed[2].id, "gemini-pro-orchestrator-neon");
        assert_eq!(parsed[2].label, "Orchestrator (Neon)");
        assert!(parsed[2].efforts.is_empty());

        assert_eq!(parsed[4].id, "gpt-oss-120b");
        assert_eq!(parsed[4].efforts, vec!["medium"]);

        // Settings `"Gemini 4 Neon (High)"` splits into `("gemini-4-neon", "high")`.
        let (def, def_eff) = resolve_agy_default(&parsed, Some("Gemini 4 Neon (High)"));
        assert_eq!(def, "gemini-4-neon");
        assert_eq!(def_eff, "high");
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

        // Non-existent agy binary falls back cleanly to built-in aggregated catalog while
        // filtering synthetic/worker IDs and deduplicating dot-versioned Claude aliases.
        let ag = build_agy_catalog(
            Some(&dir),
            "/nonexistent/agy",
            &[
                "gemini-flash-worker-agy".into(),
                "<synthetic>".into(),
                "claude-opus-5.5".into(),
            ],
        );
        assert_eq!(ag.default, "gemini-4-neon");
        assert_eq!(ag.default_effort, "medium");
        assert!(!ag.models.iter().any(|m| m.id == "gemini-flash-worker-agy"));
        assert!(!ag.models.iter().any(|m| m.id == "claude-opus-5.5"));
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
            Some("Gemini 4 Neon (XHigh)")
        );
        assert_eq!(def_orch.executor_model, "gemini-4-hydrogen");
        assert_eq!(def_orch.executor_effort.as_deref(), Some("high"));
        assert_eq!(
            def_orch.executor_label.as_deref(),
            Some("Gemini 4 Hydrogen (High)")
        );

        // Parse explicit `settings.json` `"orchestrator"` block + enrich custom choices.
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
            Some("Gemini 4 Carbon (Medium)")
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
            Some("Gemini 4 Hydrogen (XHigh)")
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
}
