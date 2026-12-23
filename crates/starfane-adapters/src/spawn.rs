//! L4 interactive spawn command builder (contracts §3; zero headless).

use crate::error::AdapterError;
use starfane_proto::{AgentKind, AgyOrchestratorConfig, Effort};
use std::path::PathBuf;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpawnRequest {
    pub agent: AgentKind,
    pub bin: PathBuf,
    pub cwd: PathBuf,
    pub model: Option<String>,
    pub effort: Option<Effort>,
    pub name: Option<String>,
    /// Single-line pointer prompt (may carry a `/swarm ` prefix).
    pub prompt: String,
    /// Extra user-configured args from `.starfane/team.toml` `[spawn]`.
    pub extra_args: Vec<String>,
}

/// Default permission preset for DeepSeek Harness (`dsh`) interactive sessions.
pub const DEFAULT_DSH_PERMISSION_MODE: &str = "workspace-write";

/// Canonicalize a DeepSeek Harness (`dsh`) permission preset name into one of:
/// - `"read-only"` (`仅可查看`)
/// - `"workspace-write"` (`工作区内修改`, default)
/// - `"danger-full-access"` (`完全权限`)
pub fn normalize_dsh_permission_mode(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "read-only" | "read_only" | "readonly" | "view-only" | "ro" => Some("read-only"),
        "workspace-write" | "workspace_write" | "workspace" | "default" | "standard" => {
            Some("workspace-write")
        }
        "danger-full-access" | "danger_full_access" | "full-access" | "full_access" | "full"
        | "bypass" => Some("danger-full-access"),
        _ => None,
    }
}

/// Append `--permission-mode <mode>` for DeepSeek Harness (`dsh`) spawns unless `extra`
/// already sets `--permission-mode`, `--approval-policy`, or `--dangerously-skip-permissions`.
/// When `permission_mode` is `None`, defaults to `workspace-write` (`工作区内修改`).
pub fn push_dsh_permission_mode_arg(
    agent: AgentKind,
    permission_mode: Option<&str>,
    extra: &mut Vec<String>,
) {
    if agent != AgentKind::Dsh {
        return;
    }
    let already_set = extra.iter().any(|arg| {
        let a = arg.trim();
        a == "--dangerously-skip-permissions"
            || a == "--approval-policy"
            || a.starts_with("--approval-policy=")
            || a == "--permission-mode"
            || a.starts_with("--permission-mode=")
    });
    if already_set {
        return;
    }
    let mode = permission_mode
        .and_then(normalize_dsh_permission_mode)
        .unwrap_or(DEFAULT_DSH_PERMISSION_MODE);
    extra.push("--permission-mode".into());
    extra.push(mode.to_string());
}

/// Canonicalize a Codex `service_tier` value into the CLI/config keyword expected by `codex`.
/// Accepts `"default"` / `"standard"` -> `"default"`, `"fast"` / `"priority"` -> `"priority"`,
/// and `"ultrafast"` -> `"ultrafast"`.
pub fn normalize_codex_service_tier(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "default" | "standard" => Some("default"),
        "fast" | "priority" => Some("priority"),
        "ultrafast" => Some("ultrafast"),
        _ => None,
    }
}

/// Append `-c service_tier="<tier>"` for Codex spawns when `service_tier` is specified and `extra`
/// does not already configure `service_tier`.
pub fn push_codex_service_tier_arg(
    agent: AgentKind,
    service_tier: Option<&str>,
    extra: &mut Vec<String>,
) {
    if agent != AgentKind::Codex {
        return;
    }
    let Some(tier) = service_tier.and_then(normalize_codex_service_tier) else {
        return;
    };
    let already_set = extra.iter().any(|arg| {
        let a = arg.trim();
        a.starts_with("service_tier=") || a.starts_with("-c service_tier=")
    });
    if !already_set {
        extra.push("-c".into());
        extra.push(format!("service_tier=\"{tier}\""));
    }
}

/// Canonicalize a Codex `--sandbox` (`-s`) mode.
pub fn normalize_codex_sandbox_mode(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "read-only" | "read_only" | "readonly" | "ro" => Some("read-only"),
        "workspace-write" | "workspace_write" | "workspace" => Some("workspace-write"),
        "danger-full-access" | "danger_full_access" | "full-access" | "full" => {
            Some("danger-full-access")
        }
        _ => None,
    }
}

/// Canonicalize a Codex `--ask-for-approval` (`-a`) policy (`codex-cli 0.177+`).
pub fn normalize_codex_approval_policy(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "on-request" | "on_request" => Some("on-request"),
        "never" => Some("never"),
        _ => None,
    }
}

/// Append optional Codex launch flags (`-s <sandbox>`, `-a <approval>`, `--search`) before
/// `ensure_bypass_permission_arg` runs. When `-s` or `-a` is added, `ensure_bypass_permission_arg`
/// automatically skips `--dangerously-bypass-approvals-and-sandbox`.
pub fn push_codex_launch_options_args(
    agent: AgentKind,
    sandbox: Option<&str>,
    approval_policy: Option<&str>,
    web_search: bool,
    extra: &mut Vec<String>,
) {
    if agent != AgentKind::Codex {
        return;
    }
    let has_bypass = extra
        .iter()
        .any(|arg| arg.trim() == "--dangerously-bypass-approvals-and-sandbox");
    let norm_sb = sandbox.and_then(normalize_codex_sandbox_mode);
    let norm_ap = approval_policy.and_then(normalize_codex_approval_policy);
    let has_explicit_sb = extra.iter().any(|arg| {
        let a = arg.trim();
        a == "-s" || a == "--sandbox" || a.starts_with("--sandbox=")
    });
    let has_explicit_ap = extra.iter().any(|arg| {
        let a = arg.trim();
        a == "-a"
            || a == "--ask-for-approval"
            || a.starts_with("--ask-for-approval=")
            || a == "--approve-for-me"
    });
    // Selecting `danger-full-access` with default (`None`) or `never` approval must use
    // `--dangerously-bypass-approvals-and-sandbox` rather than `-s danger-full-access` alone
    // (which leaves Codex's approval policy at `on-request` and causes MCP tool prompts).
    if norm_sb == Some("danger-full-access")
        && matches!(norm_ap, None | Some("never"))
        && !has_bypass
        && !has_explicit_sb
        && !has_explicit_ap
    {
        extra.push("--dangerously-bypass-approvals-and-sandbox".into());
    } else {
        if let Some(sb) = norm_sb {
            if !has_bypass && !has_explicit_sb {
                extra.push("-s".into());
                extra.push(sb.to_string());
            }
        }
        if let Some(ap) = norm_ap {
            if !has_bypass && !has_explicit_ap {
                extra.push("-a".into());
                extra.push(ap.to_string());
            }
        }
    }
    if web_search && !extra.iter().any(|arg| arg.trim() == "--search") {
        extra.push("--search".into());
    }
}

/// True for AGY models that have a fixed reasoning configuration (e.g. Orchestrator variants)
/// and must NOT receive a `-<effort>` suffix or `--effort` flag.
pub fn is_fixed_effort_agy_model(model: &str) -> bool {
    model.to_ascii_lowercase().contains("orchestrator")
}

fn parse_parenthesized_agy_effort(raw: &str) -> (&str, Option<&'static str>) {
    let trimmed = raw.trim();
    if let Some(open) = trimmed.rfind('(') {
        if let Some(inner) = trimmed[open + 1..].strip_suffix(')') {
            let eff = match inner.trim().to_ascii_lowercase().as_str() {
                "low" => Some("low"),
                "medium" => Some("medium"),
                "high" => Some("high"),
                "xhigh" | "x-high" => Some("xhigh"),
                "max" => Some("max"),
                _ => None,
            };
            if let Some(e) = eff {
                let base = trimmed[..open].trim();
                if !base.is_empty() {
                    return (base, Some(e));
                }
            }
        }
    }
    (trimmed, None)
}

fn default_agy_model_effort(base_id: &str) -> Option<&'static str> {
    match base_id.trim().to_ascii_lowercase().as_str() {
        "gemini-helium" | "gemini-4-hydrogen" | "gemini-4-argon" | "claude-opus-5-5"
        | "claude-sonnet-5-5" => Some("high"),
        "gemini-4-neon" | "gemini-4-carbon" => Some("medium"),
        _ => None,
    }
}

/// Normalize display/status-bar AGY model names (including `"Orchestrator (Neon)"`,
/// `"Orchestrator · gemini-4-neon"`, `"Gemini Helium"`, `"Gemini Neon (High)"`, and legacy
/// `"Gemini 4 Neon (High)"`) into canonical CLI model IDs accepted by `agy`.
pub fn normalize_agy_model_id_for_cli(raw: &str) -> String {
    let t = raw.trim();
    if t.is_empty() {
        return String::new();
    }
    let lower = t.to_ascii_lowercase();
    match lower.as_str() {
        "orchestrator (neon)" | "orchestrator(neon)" => {
            return "gemini-pro-orchestrator-neon".to_string()
        }
        "orchestrator (carbon)" | "orchestrator(carbon)" => {
            return "gemini-pro-orchestrator".to_string()
        }
        "orchestrator (argon)" | "orchestrator(argon)" => {
            return "gemini-pro-orchestrator-argon".to_string()
        }
        "orchestrator" => return "gemini-pro-orchestrator-neon".to_string(),
        _ => {}
    }
    if lower.starts_with("orchestrator · ") || lower.starts_with("orchestrator ·") {
        if lower.contains("argon") {
            return "gemini-pro-orchestrator-argon".to_string();
        }
        if lower.contains("carbon") {
            return "gemini-pro-orchestrator".to_string();
        }
        return "gemini-pro-orchestrator-neon".to_string();
    }

    let (base_raw, paren_eff) = parse_parenthesized_agy_effort(t);
    let base_collapsed = base_raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let base_lower = base_collapsed.to_ascii_lowercase();
    let mapped_base: Option<&str> = match base_lower.as_str() {
        "gemini helium" | "gemini 4 helium" | "gemini-4-helium" => Some("gemini-helium"),
        "gemini neon" | "gemini 4 neon" => Some("gemini-4-neon"),
        "gemini carbon" | "gemini 4 carbon" => Some("gemini-4-carbon"),
        "gemini hydrogen" | "gemini 4 hydrogen" => Some("gemini-4-hydrogen"),
        "gemini argon" | "gemini 4 argon" => Some("gemini-4-argon"),
        "gemini 3.8 flash" => Some("gemini-3.8-flash"),
        "gemini 3.7 flash" => Some("gemini-3.7-flash"),
        "gemini 3.6 flash" => Some("gemini-3.6-flash"),
        "gemini 3.1 pro" => Some("gemini-3.1-pro"),
        "claude opus 5.5" | "claude-opus-5.5" => Some("claude-opus-5-5"),
        "claude sonnet 5.5" | "claude-sonnet-5.5" => Some("claude-sonnet-5-5"),
        "gpt-oss 120b" => Some("gpt-oss-120b"),
        _ => None,
    };
    if let Some(canon_base) = mapped_base {
        return match paren_eff {
            Some(eff) => format!("{canon_base}-{eff}"),
            None => canon_base.to_string(),
        };
    }
    if let Some(rest) = base_lower.strip_prefix("gemini-4-helium-") {
        return format!("gemini-helium-{rest}");
    }
    if let Some(eff) = paren_eff {
        let bl = base_raw.to_ascii_lowercase();
        let has_suffix = ["-low", "-medium", "-high", "-xhigh", "-max"]
            .iter()
            .any(|s| bl.ends_with(s) && base_raw.len() > s.len());
        if has_suffix {
            return base_raw.to_string();
        }
        return format!("{base_raw}-{eff}");
    }
    t.to_string()
}

/// Map canonical AGY Orchestrator IDs (or display labels) to the `settings.json` `"model"` label.
pub fn agy_orchestrator_display_label(model_id: &str) -> String {
    let norm = normalize_agy_model_id_for_cli(model_id);
    match norm.to_ascii_lowercase().as_str() {
        "gemini-pro-orchestrator-neon" => "Orchestrator (Neon)".to_string(),
        "gemini-pro-orchestrator" | "gemini-pro-orchestrator-carbon" => {
            "Orchestrator (Carbon)".to_string()
        }
        "gemini-pro-orchestrator-argon" => "Orchestrator (Argon)".to_string(),
        _ => model_id.trim().to_string(),
    }
}

/// Format an effort token using AGY `settings.json` / `agy models` exact capitalization (`XHigh`).
pub fn format_agy_effort_display(effort: &str) -> &'static str {
    match effort.trim().to_ascii_lowercase().as_str() {
        "low" => "Low",
        "medium" => "Medium",
        "high" => "High",
        "xhigh" | "x-high" => "XHigh",
        "max" => "Max",
        "ultra" => "Ultra",
        "off" => "Off",
        "none" => "None",
        _ => "High",
    }
}

/// Format an AGY `(model_id, effort)` pair into its exact AGY 1.6.2 display label
/// (e.g. `("gemini-4-neon", Some("xhigh"))` -> `"Gemini Neon (XHigh)"`,
/// `("gemini-helium", Some("high"))` -> `"Gemini Helium (High)"`).
pub fn format_agy_model_display_label(model_id: &str, effort: Option<&str>) -> String {
    let trimmed = model_id.trim();
    if is_fixed_effort_agy_model(trimmed) {
        return agy_orchestrator_display_label(trimmed);
    }
    let norm = normalize_agy_model_id_for_cli(trimmed);
    let lower = norm.to_ascii_lowercase();
    let mut base = norm.as_str();
    let mut inferred_eff: Option<&str> = None;
    for suffix in ["-low", "-medium", "-high", "-xhigh", "-max"] {
        if lower.ends_with(suffix) && norm.len() > suffix.len() {
            base = &norm[..norm.len() - suffix.len()];
            inferred_eff = Some(&suffix[1..]);
            break;
        }
    }
    let base_label = match base.to_ascii_lowercase().as_str() {
        "gemini-4-neon" => "Gemini Neon".to_string(),
        "gemini-4-carbon" => "Gemini Carbon".to_string(),
        "gemini-helium" | "gemini-4-helium" => "Gemini Helium".to_string(),
        "gemini-4-hydrogen" => "Gemini Hydrogen".to_string(),
        "gemini-4-argon" => "Gemini Argon".to_string(),
        "gemini-3.8-flash" => "Gemini 3.8 Flash".to_string(),
        "gemini-3.7-flash" => "Gemini 3.7 Flash".to_string(),
        "gemini-3.6-flash" => "Gemini 3.6 Flash".to_string(),
        "gemini-3.1-pro" => "Gemini 3.1 Pro".to_string(),
        "claude-opus-5-5" | "claude-opus-5.5" => "Claude Opus 5.5".to_string(),
        "claude-sonnet-5-5" | "claude-sonnet-5.5" => "Claude Sonnet 5.5".to_string(),
        "gpt-oss-120b" => "GPT-OSS 120B".to_string(),
        _ => base.to_string(),
    };
    let eff_tok = effort
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or(inferred_eff);
    match eff_tok {
        Some(e) if !base_label.is_empty() => {
            format!("{base_label} ({})", format_agy_effort_display(e))
        }
        _ => base_label,
    }
}

/// Serialize inline `--settings` JSON for AGY Orchestrator dual-model selection.
pub fn build_agy_orchestrator_settings_json(
    model: &str,
    orch: &AgyOrchestratorConfig,
) -> Result<String, AdapterError> {
    let pm = orch.planner_model.trim();
    let em = orch.executor_model.trim();
    if pm.is_empty() || pm.chars().any(char::is_control) || is_fixed_effort_agy_model(pm) {
        return Err(AdapterError::InvalidInput(format!(
            "invalid AGY orchestrator planner_model {pm:?}"
        )));
    }
    if em.is_empty() || em.chars().any(char::is_control) || is_fixed_effort_agy_model(em) {
        return Err(AdapterError::InvalidInput(format!(
            "invalid AGY orchestrator executor_model {em:?}"
        )));
    }
    let pm_norm = normalize_agy_model_id_for_cli(pm);
    let em_norm = normalize_agy_model_id_for_cli(em);
    let planner = orch
        .planner_label
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| {
            let eff = orch
                .planner_effort
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or_else(|| default_agy_model_effort(&pm_norm));
            format_agy_model_display_label(&pm_norm, eff)
        });
    let executor = orch
        .executor_label
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| {
            let eff = orch
                .executor_effort
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or_else(|| default_agy_model_effort(&em_norm));
            format_agy_model_display_label(&em_norm, eff)
        });
    let model_label = agy_orchestrator_display_label(model);
    Ok(serde_json::json!({
        "model": model_label,
        "orchestrator": {
            "planner": planner,
            "executor": executor,
        }
    })
    .to_string())
}

/// Append `--settings <json>` for AGY Orchestrator sessions unless `extra` already sets `--settings`.
pub fn push_agy_orchestrator_settings_arg(
    agent: AgentKind,
    model: Option<&str>,
    orch: Option<&AgyOrchestratorConfig>,
    extra: &mut Vec<String>,
) -> Result<(), AdapterError> {
    if agent != AgentKind::Agy {
        return Ok(());
    }
    let Some(m) = model.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(());
    };
    if !is_fixed_effort_agy_model(m) {
        return Ok(());
    }
    let Some(o) = orch else {
        return Ok(());
    };
    let already_set = extra.iter().any(|arg| {
        let a = arg.trim();
        a == "--settings" || a.starts_with("--settings=")
    });
    if !already_set {
        let json = build_agy_orchestrator_settings_json(m, o)?;
        extra.push("--settings".into());
        extra.push(json);
    }
    Ok(())
}

/// Resolve an AGY `(model, effort)` pair into the CLI `--model` identifier accepted by `agy`.
/// - Fixed-effort models (e.g. `gemini-pro-orchestrator-neon`) are returned verbatim.
/// - When `effort` is explicitly provided, any existing effort suffix (`-low`/`-medium`/`-high`/`-xhigh`/`-max`)
///   is replaced so explicit caller overrides (e.g. `gemini-4-neon-high` + `Xhigh` -> `gemini-4-neon-xhigh`)
///   are honored deterministically.
/// - When `effort` is `None`, models that already carry a suffix (or bare models) are returned verbatim.
pub fn resolve_agy_model_id(model: &str, effort: Option<Effort>) -> String {
    let m_norm = normalize_agy_model_id_for_cli(model);
    let m = m_norm.as_str();
    if is_fixed_effort_agy_model(m) {
        return m.to_string();
    }
    let Some(e) = effort else {
        return m.to_string();
    };
    let lower = m.to_ascii_lowercase();
    let mut base = m;
    for suffix in ["-low", "-medium", "-high", "-xhigh", "-max"] {
        if lower.ends_with(suffix) && m.len() > suffix.len() {
            base = &m[..m.len() - suffix.len()];
            break;
        }
    }
    format!("{base}-{}", e.as_str())
}

/// Default CLI flag granting full tool/command permissions in newly spawned interactive sessions.
pub const fn default_bypass_permission_flag(agent: AgentKind) -> &'static str {
    match agent {
        AgentKind::Claude => "--dangerously-skip-permissions",
        AgentKind::Codex => "--dangerously-bypass-approvals-and-sandbox",
        AgentKind::Agy => "--dangerously-skip-permissions",
        AgentKind::Dsh => "--dangerously-skip-permissions",
        AgentKind::Shell => "",
    }
}

/// Ensure `extra` includes the agent's default full-permission flag unless the caller or
/// `.starfane/team.toml` already specified an explicit permission/sandbox flag.
pub fn ensure_bypass_permission_arg(agent: AgentKind, extra: &mut Vec<String>) {
    if agent.is_shell() {
        return;
    }
    let has_explicit = extra.iter().any(|arg| {
        let a = arg.trim();
        match agent {
            AgentKind::Claude => {
                a == "--dangerously-skip-permissions"
                    || a == "--allow-dangerously-skip-permissions"
                    || a == "--permission-mode"
                    || a.starts_with("--permission-mode=")
            }
            AgentKind::Codex => {
                a == "--dangerously-bypass-approvals-and-sandbox"
                    || a == "--approve-for-me"
                    || a == "-s"
                    || a == "--sandbox"
                    || a.starts_with("--sandbox=")
                    || a == "-a"
                    || a == "--ask-for-approval"
                    || a.starts_with("--ask-for-approval=")
            }
            AgentKind::Agy => {
                a == "--dangerously-skip-permissions"
                    || a == "--mode"
                    || a.starts_with("--mode=")
                    || a == "--sandbox"
            }
            AgentKind::Dsh => {
                a == "--dangerously-skip-permissions"
                    || a == "--approval-policy"
                    || a.starts_with("--approval-policy=")
                    || a == "--permission-mode"
                    || a.starts_with("--permission-mode=")
            }
            AgentKind::Shell => true,
        }
    });
    if !has_explicit {
        extra.insert(0, default_bypass_permission_flag(agent).to_string());
    }
}

/// Build the argv passed after `tmux new-window ... --` (contracts §3).
///
/// - Claude: `[bin, "--model", m, "--effort", e, "-n", name, ...extra, prompt]`
/// - Codex:  `[bin, "-m", m, "-c", "model_reasoning_effort=\"<e>\"", "-C", cwd, ...extra, prompt]`
/// - Agy:    `[bin, "--model", m, "--effort", e, ...extra, "-i", prompt]`
///
/// Strictly interactive (never `-p` / `exec`).
pub fn build_l4_spawn_cmd(req: &SpawnRequest) -> Result<Vec<String>, AdapterError> {
    if req.agent.is_shell() {
        return Err(AdapterError::InvalidInput(
            "cannot spawn plain shell via coding-agent launcher".into(),
        ));
    }
    let prompt = req.prompt.trim();
    if prompt.is_empty() {
        return Err(AdapterError::InvalidInput(
            "spawn prompt cannot be empty".into(),
        ));
    }
    if prompt.contains('\n') || prompt.contains('\r') {
        return Err(AdapterError::InvalidInput(
            "spawn prompt must be single-line (use L0 MCP inbox for long bodies)".into(),
        ));
    }

    let bin = req.bin.to_string_lossy().into_owned();
    if bin.trim().is_empty() {
        return Err(AdapterError::InvalidInput(
            "agent binary path cannot be empty".into(),
        ));
    }

    let mut argv = vec![bin.clone()];

    match req.agent {
        AgentKind::Claude => {
            if let Some(m) = req.model.as_deref().filter(|s| !s.trim().is_empty()) {
                argv.push("--model".into());
                argv.push(m.to_string());
            }
            if let Some(e) = req.effort {
                argv.push("--effort".into());
                argv.push(e.for_agent(AgentKind::Claude).to_string());
            }
            if let Some(n) = req.name.as_deref().filter(|s| !s.trim().is_empty()) {
                argv.push("-n".into());
                argv.push(n.to_string());
            }
            argv.extend(req.extra_args.iter().cloned());
            argv.push(prompt.to_string());
        }
        AgentKind::Codex => {
            if let Some(m) = req.model.as_deref().filter(|s| !s.trim().is_empty()) {
                argv.push("-m".into());
                argv.push(m.to_string());
            }
            if let Some(e) = req.effort {
                let mapped = e.for_agent(AgentKind::Codex);
                argv.push("-c".into());
                argv.push(format!("model_reasoning_effort=\"{mapped}\""));
            }
            argv.push("-C".into());
            argv.push(req.cwd.to_string_lossy().into_owned());
            argv.extend(req.extra_args.iter().cloned());
            argv.push(prompt.to_string());
        }
        AgentKind::Agy => {
            let raw_model = req
                .model
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let fixed = raw_model.is_some_and(is_fixed_effort_agy_model);
            if let Some(m) = raw_model {
                argv.push("--model".into());
                argv.push(resolve_agy_model_id(m, req.effort));
            }
            if let Some(e) = req.effort {
                if !fixed {
                    argv.push("--effort".into());
                    argv.push(e.for_agent(AgentKind::Agy).to_string());
                }
            }
            argv.extend(req.extra_args.iter().cloned());
            argv.push("-i".into());
            argv.push(prompt.to_string());
        }
        AgentKind::Dsh => {
            let is_starfane_bin = req
                .bin
                .file_name()
                .and_then(|s| s.to_str())
                .is_some_and(|n| n.eq_ignore_ascii_case("starfane"));
            if !is_starfane_bin {
                argv = vec!["starfane".into(), "dsh-session".into(), "--bin".into(), bin];
            } else {
                argv.push("dsh-session".into());
            }
            argv.push("--cwd".into());
            argv.push(req.cwd.to_string_lossy().into_owned());
            if let Some(m) = req.model.as_deref().filter(|s| !s.trim().is_empty()) {
                argv.push("--model".into());
                argv.push(m.to_string());
            }
            if let Some(e) = req.effort {
                argv.push("--effort".into());
                argv.push(e.for_agent(AgentKind::Dsh).to_string());
            }
            if let Some(n) = req.name.as_deref().filter(|s| !s.trim().is_empty()) {
                argv.push("--name".into());
                argv.push(n.to_string());
            }
            argv.extend(req.extra_args.iter().cloned());
            argv.push("-i".into());
            argv.push(prompt.to_string());
        }
        AgentKind::Shell => {
            return Err(AdapterError::InvalidInput(
                "cannot spawn plain shell via coding-agent launcher".into(),
            ));
        }
    }

    Ok(argv)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResumeRequest {
    pub agent: AgentKind,
    pub bin: Option<PathBuf>,
    pub resume_id: String,
    pub cwd: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub bypass_permissions: bool,
    pub service_tier: Option<String>,
    pub agy_orchestrator: Option<AgyOrchestratorConfig>,
}

/// POSIX shell single-quote escaping (`'` -> `'\''`).
pub fn shell_single_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for ch in s.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

fn normalize_resume_effort(raw: Option<&str>) -> Option<Effort> {
    Effort::parse(raw?)
}

/// Build an interactive agent resume argv (`claude --resume`, `codex resume`, `agy --resume`).
pub fn build_resume_cmd(req: &ResumeRequest) -> Result<Vec<String>, AdapterError> {
    if req.agent.is_shell() {
        return Err(AdapterError::InvalidInput(
            "cannot resume plain shell via coding-agent launcher".into(),
        ));
    }
    let rid = req.resume_id.trim();
    if rid.is_empty() || rid.chars().any(char::is_control) {
        return Err(AdapterError::InvalidInput(
            "resume_id must be non-empty and free of control characters".into(),
        ));
    }
    let bin = req
        .bin
        .as_ref()
        .map(|p| p.to_string_lossy().into_owned())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| req.agent.as_str().to_string());
    let parsed_effort = normalize_resume_effort(req.effort.as_deref());
    let mut argv = vec![bin.clone()];

    match req.agent {
        AgentKind::Claude => {
            argv.push("--resume".into());
            argv.push(rid.to_string());
            if let Some(m) = req
                .model
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                argv.push("--model".into());
                argv.push(m.to_string());
            }
            if let Some(e) = parsed_effort {
                argv.push("--effort".into());
                argv.push(e.for_agent(AgentKind::Claude).to_string());
            }
            if req.bypass_permissions {
                argv.push("--dangerously-skip-permissions".into());
            }
        }
        AgentKind::Codex => {
            // Options must precede positional `[SESSION_ID]` for `codex resume`.
            argv.push("resume".into());
            if let Some(m) = req
                .model
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                argv.push("-m".into());
                argv.push(m.to_string());
            }
            if let Some(e) = parsed_effort {
                let mapped = e.for_agent(AgentKind::Codex);
                argv.push("-c".into());
                argv.push(format!("model_reasoning_effort=\"{mapped}\""));
            }
            if let Some(tier) = req
                .service_tier
                .as_deref()
                .and_then(normalize_codex_service_tier)
            {
                argv.push("-c".into());
                argv.push(format!("service_tier=\"{tier}\""));
            }
            if let Some(dir) = req.cwd.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                argv.push("-C".into());
                argv.push(dir.to_string());
            }
            if req.bypass_permissions {
                argv.push("--dangerously-bypass-approvals-and-sandbox".into());
            }
            argv.push(rid.to_string());
        }
        AgentKind::Agy => {
            argv.push("--resume".into());
            argv.push(rid.to_string());
            let raw_model = req
                .model
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let fixed = raw_model.is_some_and(is_fixed_effort_agy_model);
            if let Some(m) = raw_model {
                argv.push("--model".into());
                argv.push(resolve_agy_model_id(m, parsed_effort));
            }
            if let Some(e) = parsed_effort {
                if !fixed {
                    argv.push("--effort".into());
                    argv.push(e.for_agent(AgentKind::Agy).to_string());
                }
            }
            if fixed {
                if let (Some(m), Some(orch)) = (raw_model, req.agy_orchestrator.as_ref()) {
                    argv.push("--settings".into());
                    argv.push(build_agy_orchestrator_settings_json(m, orch)?);
                }
            }
            if req.bypass_permissions {
                argv.push("--dangerously-skip-permissions".into());
            }
        }
        AgentKind::Dsh => {
            let is_starfane_bin = req
                .bin
                .as_deref()
                .and_then(|p| p.file_name())
                .and_then(|s| s.to_str())
                .is_some_and(|n| n.eq_ignore_ascii_case("starfane"));
            let dsh_bin = argv.pop().unwrap_or_else(|| "dsh".into());
            if is_starfane_bin {
                argv.push(dsh_bin);
                argv.push("dsh-session".into());
            } else {
                argv.push("starfane".into());
                argv.push("dsh-session".into());
                if dsh_bin.trim() != "dsh" {
                    argv.push("--bin".into());
                    argv.push(dsh_bin);
                }
            }
            argv.push("--resume".into());
            argv.push(rid.to_string());
            if let Some(dir) = req.cwd.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                argv.push("--cwd".into());
                argv.push(dir.to_string());
            }
            if let Some(m) = req
                .model
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                argv.push("--model".into());
                argv.push(m.to_string());
            }
            if let Some(e) = parsed_effort {
                argv.push("--effort".into());
                argv.push(e.for_agent(AgentKind::Dsh).to_string());
            }
            if req.bypass_permissions {
                argv.push("--dangerously-skip-permissions".into());
            }
        }
        AgentKind::Shell => unreachable!("checked above"),
    }

    Ok(argv)
}

/// Build a POSIX `/bin/sh -lc` waiter script used inside `tmux respawn-pane -k`.
/// Displays a compact suspended banner and blocks until `[Enter]` (wake original session via
/// `exec`) or `[s + Enter]` (drop to interactive login shell).
pub fn build_tmux_suspend_waiter_script(
    agent: AgentKind,
    resume_id: &str,
    resume_argv: &[String],
) -> String {
    let quoted_cmd = resume_argv
        .iter()
        .map(|arg| shell_single_quote(arg))
        .collect::<Vec<_>>()
        .join(" ");
    let short_id: String = resume_id.trim().chars().take(16).collect();
    let agent_label = match agent {
        AgentKind::Claude => "Claude",
        AgentKind::Codex => "Codex",
        AgentKind::Agy => "AGY",
        AgentKind::Dsh => "DSH",
        AgentKind::Shell => "Shell",
    };
    format!(
        "printf '\\n[starfane] %s 会话已休眠 (ID: %s) — 进程已释放\\n[Enter] 唤醒原会话 | [s + Enter] 进入 Shell\\n> ' {agent_q} {id_q}; \
while IFS= read -r _sf_key; do case \"$_sf_key\" in s|S) exec \"${{SHELL:-/bin/sh}}\" -l ;; *) exec {quoted_cmd} ;; esac; done",
        agent_q = shell_single_quote(agent_label),
        id_q = shell_single_quote(&short_id),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_claude_spawn_argv() {
        let argv = build_l4_spawn_cmd(&SpawnRequest {
            agent: AgentKind::Claude,
            bin: PathBuf::from("/Users/demo/.local/bin/claude"),
            cwd: PathBuf::from("/repo"),
            model: Some("opus".into()),
            effort: Some(Effort::High),
            name: Some("P1-impl".into()),
            prompt: "starfane: read_inbox".into(),
            extra_args: vec!["--dangerously-skip-permissions".into()],
        })
        .unwrap();

        assert_eq!(
            argv,
            vec![
                "/Users/demo/.local/bin/claude",
                "--model",
                "opus",
                "--effort",
                "high",
                "-n",
                "P1-impl",
                "--dangerously-skip-permissions",
                "starfane: read_inbox",
            ]
        );
    }

    #[test]
    fn builds_codex_spawn_argv_with_reasoning_effort() {
        let argv = build_l4_spawn_cmd(&SpawnRequest {
            agent: AgentKind::Codex,
            bin: PathBuf::from("/usr/local/bin/codex"),
            cwd: PathBuf::from("/repo"),
            model: Some("gpt-6.2-sol".into()),
            effort: Some(Effort::Max),
            name: Some("ignored-by-codex".into()),
            prompt: "starfane: read_inbox".into(),
            extra_args: vec![],
        })
        .unwrap();

        assert_eq!(
            argv,
            vec![
                "/usr/local/bin/codex",
                "-m",
                "gpt-6.2-sol",
                "-c",
                "model_reasoning_effort=\"max\"",
                "-C",
                "/repo",
                "starfane: read_inbox",
            ]
        );
        let ultra_argv = build_l4_spawn_cmd(&SpawnRequest {
            agent: AgentKind::Codex,
            bin: PathBuf::from("/usr/local/bin/codex"),
            cwd: PathBuf::from("/repo"),
            model: Some("gpt-6.2-sol".into()),
            effort: Some(Effort::Ultra),
            name: None,
            prompt: "starfane: read_inbox".into(),
            extra_args: vec![],
        })
        .unwrap();
        assert_eq!(ultra_argv[4], "model_reasoning_effort=\"ultra\"");
    }

    #[test]
    fn builds_agy_spawn_argv_interactive() {
        let argv = build_l4_spawn_cmd(&SpawnRequest {
            agent: AgentKind::Agy,
            bin: PathBuf::from("/Users/demo/.local/bin/agy"),
            cwd: PathBuf::from("/repo"),
            model: Some("gemini-4-neon-high".into()),
            effort: Some(Effort::High),
            name: None,
            prompt: "starfane: read_inbox".into(),
            extra_args: vec!["--mode".into(), "auto".into()],
        })
        .unwrap();

        assert_eq!(
            argv,
            vec![
                "/Users/demo/.local/bin/agy",
                "--model",
                "gemini-4-neon-high",
                "--effort",
                "high",
                "--mode",
                "auto",
                "-i",
                "starfane: read_inbox",
            ]
        );
    }

    #[test]
    fn rejects_multiline_or_empty_prompt() {
        let err = build_l4_spawn_cmd(&SpawnRequest {
            agent: AgentKind::Claude,
            bin: PathBuf::from("/bin/claude"),
            cwd: PathBuf::from("/repo"),
            model: None,
            effort: None,
            name: None,
            prompt: "line1\nline2".into(),
            extra_args: vec![],
        })
        .unwrap_err();
        assert!(matches!(err, AdapterError::InvalidInput(_)));
    }

    #[test]
    fn resolves_agy_base_model_with_effort_and_omits_effort_for_orchestrator() {
        let base_argv = build_l4_spawn_cmd(&SpawnRequest {
            agent: AgentKind::Agy,
            bin: PathBuf::from("agy"),
            cwd: PathBuf::from("/repo"),
            model: Some("gemini-4-neon".into()),
            effort: Some(Effort::Xhigh),
            name: None,
            prompt: "hi".into(),
            extra_args: vec![],
        })
        .unwrap();
        assert_eq!(
            base_argv,
            vec![
                "agy",
                "--model",
                "gemini-4-neon-xhigh",
                "--effort",
                "xhigh",
                "-i",
                "hi"
            ]
        );

        let orch_argv = build_l4_spawn_cmd(&SpawnRequest {
            agent: AgentKind::Agy,
            bin: PathBuf::from("agy"),
            cwd: PathBuf::from("/repo"),
            model: Some("gemini-pro-orchestrator-neon".into()),
            effort: Some(Effort::High),
            name: None,
            prompt: "hi".into(),
            extra_args: vec![],
        })
        .unwrap();
        assert_eq!(
            orch_argv,
            vec!["agy", "--model", "gemini-pro-orchestrator-neon", "-i", "hi"]
        );
        assert_eq!(
            resolve_agy_model_id("gemini-4-neon-high", Some(Effort::Xhigh)),
            "gemini-4-neon-xhigh"
        );
        assert_eq!(
            resolve_agy_model_id("gemini-4-neon-xhigh", None),
            "gemini-4-neon-xhigh"
        );
    }

    #[test]
    fn ensures_default_bypass_permission_flags_idempotently_and_honors_overrides() {
        let mut cl = Vec::new();
        ensure_bypass_permission_arg(AgentKind::Claude, &mut cl);
        ensure_bypass_permission_arg(AgentKind::Claude, &mut cl);
        assert_eq!(cl, vec!["--dangerously-skip-permissions"]);

        let mut cl_custom = vec!["--permission-mode=acceptEdits".into()];
        ensure_bypass_permission_arg(AgentKind::Claude, &mut cl_custom);
        assert_eq!(cl_custom, vec!["--permission-mode=acceptEdits"]);

        let mut cx = Vec::new();
        ensure_bypass_permission_arg(AgentKind::Codex, &mut cx);
        ensure_bypass_permission_arg(AgentKind::Codex, &mut cx);
        assert_eq!(cx, vec!["--dangerously-bypass-approvals-and-sandbox"]);

        let mut cx_custom = vec!["-s".into(), "workspace-write".into()];
        ensure_bypass_permission_arg(AgentKind::Codex, &mut cx_custom);
        assert_eq!(cx_custom, vec!["-s", "workspace-write"]);

        let mut ag = Vec::new();
        ensure_bypass_permission_arg(AgentKind::Agy, &mut ag);
        ensure_bypass_permission_arg(AgentKind::Agy, &mut ag);
        assert_eq!(ag, vec!["--dangerously-skip-permissions"]);

        let mut ag_custom = vec!["--mode".into(), "auto".into()];
        ensure_bypass_permission_arg(AgentKind::Agy, &mut ag_custom);
        assert_eq!(ag_custom, vec!["--mode", "auto"]);

        let mut dsh_default = Vec::new();
        push_dsh_permission_mode_arg(AgentKind::Dsh, None, &mut dsh_default);
        ensure_bypass_permission_arg(AgentKind::Dsh, &mut dsh_default);
        assert_eq!(dsh_default, vec!["--permission-mode", "workspace-write"]);

        let mut dsh_ro = Vec::new();
        push_dsh_permission_mode_arg(AgentKind::Dsh, Some("read-only"), &mut dsh_ro);
        ensure_bypass_permission_arg(AgentKind::Dsh, &mut dsh_ro);
        assert_eq!(dsh_ro, vec!["--permission-mode", "read-only"]);

        let mut dsh_full = Vec::new();
        push_dsh_permission_mode_arg(AgentKind::Dsh, Some("danger-full-access"), &mut dsh_full);
        assert_eq!(dsh_full, vec!["--permission-mode", "danger-full-access"]);
        assert_eq!(
            normalize_dsh_permission_mode("workspace"),
            Some("workspace-write")
        );
        assert_eq!(normalize_dsh_permission_mode("unknown"), None);
    }

    #[test]
    fn builds_resume_argv_and_waiter_script_for_all_agents() {
        let cl = build_resume_cmd(&ResumeRequest {
            agent: AgentKind::Claude,
            bin: None,
            resume_id: "sess-123".into(),
            cwd: Some("/repo with space".into()),
            model: Some("opus".into()),
            effort: Some("high".into()),
            bypass_permissions: true,
            service_tier: None,
            agy_orchestrator: None,
        })
        .unwrap();
        assert_eq!(
            cl,
            vec![
                "claude",
                "--resume",
                "sess-123",
                "--model",
                "opus",
                "--effort",
                "high",
                "--dangerously-skip-permissions",
            ]
        );

        let cx = build_resume_cmd(&ResumeRequest {
            agent: AgentKind::Codex,
            bin: Some(PathBuf::from("/usr/local/bin/codex")),
            resume_id: "019d-thread".into(),
            cwd: Some("/repo's path".into()),
            model: Some("gpt-6.2-sol".into()),
            effort: Some("max".into()),
            bypass_permissions: true,
            service_tier: Some("fast".into()),
            agy_orchestrator: None,
        })
        .unwrap();
        assert_eq!(
            cx,
            vec![
                "/usr/local/bin/codex",
                "resume",
                "-m",
                "gpt-6.2-sol",
                "-c",
                "model_reasoning_effort=\"max\"",
                "-c",
                "service_tier=\"priority\"",
                "-C",
                "/repo's path",
                "--dangerously-bypass-approvals-and-sandbox",
                "019d-thread",
            ]
        );

        let agy_fixed = build_resume_cmd(&ResumeRequest {
            agent: AgentKind::Agy,
            bin: None,
            resume_id: "conv-99".into(),
            cwd: None,
            model: Some("gemini-pro-orchestrator-neon".into()),
            effort: Some("high".into()),
            bypass_permissions: false,
            service_tier: None,
            agy_orchestrator: Some(AgyOrchestratorConfig {
                planner_model: "gemini-4-neon".into(),
                planner_effort: Some("xhigh".into()),
                planner_label: None,
                executor_model: "gemini-helium".into(),
                executor_effort: Some("high".into()),
                executor_label: None,
            }),
        })
        .unwrap();
        assert_eq!(
            agy_fixed[..5],
            [
                "agy",
                "--resume",
                "conv-99",
                "--model",
                "gemini-pro-orchestrator-neon"
            ]
        );
        assert_eq!(agy_fixed[5], "--settings");
        let parsed_settings: serde_json::Value = serde_json::from_str(&agy_fixed[6]).unwrap();
        assert_eq!(parsed_settings["model"], "Orchestrator (Neon)");
        assert_eq!(
            parsed_settings["orchestrator"]["planner"],
            "Gemini Neon (XHigh)"
        );
        assert_eq!(
            parsed_settings["orchestrator"]["executor"],
            "Gemini Helium (High)"
        );

        assert!(build_resume_cmd(&ResumeRequest {
            agent: AgentKind::Shell,
            bin: None,
            resume_id: "x".into(),
            cwd: None,
            model: None,
            effort: None,
            bypass_permissions: false,
            service_tier: None,
            agy_orchestrator: None,
        })
        .is_err());

        let waiter = build_tmux_suspend_waiter_script(AgentKind::Codex, "019d-thread", &cx);
        assert!(waiter.contains("Codex"));
        assert!(waiter.contains("'/repo'\\''s path'"));
        assert!(waiter.contains("'019d-thread'"));
        assert!(waiter.contains("IFS= read -r _sf_key"));
    }

    #[test]
    fn codex_service_tier_normalizes_fast_priority_and_ultrafast_idempotently() {
        assert_eq!(normalize_codex_service_tier("fast"), Some("priority"));
        assert_eq!(normalize_codex_service_tier("PRIORITY"), Some("priority"));
        assert_eq!(normalize_codex_service_tier("ultrafast"), Some("ultrafast"));
        assert_eq!(normalize_codex_service_tier("standard"), Some("default"));
        assert_eq!(normalize_codex_service_tier("bogus"), None);

        let mut extra = vec!["--dangerously-bypass-approvals-and-sandbox".into()];
        push_codex_service_tier_arg(AgentKind::Codex, Some("fast"), &mut extra);
        assert_eq!(
            extra,
            vec![
                "--dangerously-bypass-approvals-and-sandbox",
                "-c",
                "service_tier=\"priority\"",
            ]
        );
        // Existing explicit service_tier override in extra is not duplicated.
        push_codex_service_tier_arg(AgentKind::Codex, Some("ultrafast"), &mut extra);
        assert_eq!(extra.len(), 3);

        let mut agy_extra = Vec::new();
        push_codex_service_tier_arg(AgentKind::Agy, Some("ultrafast"), &mut agy_extra);
        assert!(agy_extra.is_empty());
    }

    #[test]
    fn codex_launch_options_override_bypass_and_support_web_search() {
        assert_eq!(normalize_codex_sandbox_mode("ro"), Some("read-only"));
        assert_eq!(
            normalize_codex_sandbox_mode("workspace-write"),
            Some("workspace-write")
        );
        assert_eq!(
            normalize_codex_sandbox_mode("danger-full-access"),
            Some("danger-full-access")
        );
        assert_eq!(normalize_codex_sandbox_mode("evil;rm"), None);
        assert_eq!(
            normalize_codex_approval_policy("on-request"),
            Some("on-request")
        );
        assert_eq!(normalize_codex_approval_policy("never"), Some("never"));
        assert_eq!(normalize_codex_approval_policy("untrusted"), None);

        // Explicit sandbox + approval skips `--dangerously-bypass-approvals-and-sandbox`.
        let mut extra = Vec::new();
        push_codex_launch_options_args(
            AgentKind::Codex,
            Some("workspace-write"),
            Some("on-request"),
            true,
            &mut extra,
        );
        ensure_bypass_permission_arg(AgentKind::Codex, &mut extra);
        assert_eq!(
            extra,
            vec!["-s", "workspace-write", "-a", "on-request", "--search"]
        );

        // `danger-full-access` with default or `never` approval collapses to full bypass so
        // Codex does not fall back to `on-request` and prompt on MCP tools (e.g. starfane).
        let mut full_default = Vec::new();
        push_codex_launch_options_args(
            AgentKind::Codex,
            Some("danger-full-access"),
            None,
            true,
            &mut full_default,
        );
        ensure_bypass_permission_arg(AgentKind::Codex, &mut full_default);
        assert_eq!(
            full_default,
            vec!["--dangerously-bypass-approvals-and-sandbox", "--search"]
        );

        let mut full_never = Vec::new();
        push_codex_launch_options_args(
            AgentKind::Codex,
            Some("danger-full-access"),
            Some("never"),
            false,
            &mut full_never,
        );
        ensure_bypass_permission_arg(AgentKind::Codex, &mut full_never);
        assert_eq!(
            full_never,
            vec!["--dangerously-bypass-approvals-and-sandbox"]
        );

        let mut full_on_req = Vec::new();
        push_codex_launch_options_args(
            AgentKind::Codex,
            Some("danger-full-access"),
            Some("on-request"),
            false,
            &mut full_on_req,
        );
        ensure_bypass_permission_arg(AgentKind::Codex, &mut full_on_req);
        assert_eq!(
            full_on_req,
            vec!["-s", "danger-full-access", "-a", "on-request"]
        );

        // Web search alone still preserves default full bypass flag.
        let mut search_only = Vec::new();
        push_codex_launch_options_args(AgentKind::Codex, None, None, true, &mut search_only);
        ensure_bypass_permission_arg(AgentKind::Codex, &mut search_only);
        assert_eq!(
            search_only,
            vec!["--dangerously-bypass-approvals-and-sandbox", "--search"]
        );
    }

    #[test]
    fn normalizes_agy_orchestrator_names_and_builds_settings_json() {
        assert_eq!(
            normalize_agy_model_id_for_cli("Orchestrator (Neon)"),
            "gemini-pro-orchestrator-neon"
        );
        assert_eq!(
            normalize_agy_model_id_for_cli("Orchestrator (Carbon)"),
            "gemini-pro-orchestrator"
        );
        assert_eq!(
            normalize_agy_model_id_for_cli("Orchestrator · gemini-4-neon"),
            "gemini-pro-orchestrator-neon"
        );
        assert_eq!(
            normalize_agy_model_id_for_cli("Orchestrator · Gemini Carbon"),
            "gemini-pro-orchestrator"
        );
        assert_eq!(
            normalize_agy_model_id_for_cli("Gemini Helium"),
            "gemini-helium"
        );
        assert_eq!(
            normalize_agy_model_id_for_cli("Gemini Helium (High)"),
            "gemini-helium-high"
        );
        assert_eq!(
            normalize_agy_model_id_for_cli("Gemini 4 Neon (High)"),
            "gemini-4-neon-high"
        );
        assert_eq!(
            normalize_agy_model_id_for_cli("Gemini Carbon (Medium)"),
            "gemini-4-carbon-medium"
        );
        assert_eq!(
            resolve_agy_model_id("gemini-helium", Some(Effort::High)),
            "gemini-helium-high"
        );
        assert_eq!(
            resolve_agy_model_id("Gemini Helium (Low)", Some(Effort::Xhigh)),
            "gemini-helium-xhigh"
        );
        assert_eq!(
            resolve_agy_model_id("Gemini 4 Neon (High)", None),
            "gemini-4-neon-high"
        );
        assert_eq!(
            format_agy_model_display_label("gemini-4-neon", Some("xhigh")),
            "Gemini Neon (XHigh)"
        );
        assert_eq!(
            format_agy_model_display_label("Gemini 4 Neon (XHigh)", None),
            "Gemini Neon (XHigh)"
        );
        assert_eq!(
            format_agy_model_display_label("gemini-helium", Some("high")),
            "Gemini Helium (High)"
        );
        assert_eq!(
            format_agy_model_display_label("gemini-4-hydrogen", Some("high")),
            "Gemini Hydrogen (High)"
        );
        assert_eq!(
            format_agy_model_display_label("gemini-4-argon", Some("high")),
            "Gemini Argon (High)"
        );
        let orch = AgyOrchestratorConfig {
            planner_model: "gemini-4-neon".into(),
            planner_effort: Some("xhigh".into()),
            planner_label: None,
            executor_model: "gemini-helium".into(),
            executor_effort: None,
            executor_label: None,
        };
        let mut extra = Vec::new();
        push_agy_orchestrator_settings_arg(
            AgentKind::Agy,
            Some("gemini-pro-orchestrator-neon"),
            Some(&orch),
            &mut extra,
        )
        .unwrap();
        assert_eq!(extra.len(), 2);
        assert_eq!(extra[0], "--settings");
        let parsed: serde_json::Value = serde_json::from_str(&extra[1]).unwrap();
        assert_eq!(parsed["model"], "Orchestrator (Neon)");
        assert_eq!(parsed["orchestrator"]["planner"], "Gemini Neon (XHigh)");
        assert_eq!(parsed["orchestrator"]["executor"], "Gemini Helium (High)");
        let orch_hydrogen = AgyOrchestratorConfig {
            planner_model: "Gemini 4 Neon (XHigh)".into(),
            planner_effort: None,
            planner_label: None,
            executor_model: "gemini-4-hydrogen".into(),
            executor_effort: Some("high".into()),
            executor_label: None,
        };
        let hydrogen_json: serde_json::Value = serde_json::from_str(
            &build_agy_orchestrator_settings_json("gemini-pro-orchestrator-neon", &orch_hydrogen)
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            hydrogen_json["orchestrator"]["planner"],
            "Gemini Neon (XHigh)"
        );
        assert_eq!(
            hydrogen_json["orchestrator"]["executor"],
            "Gemini Hydrogen (High)"
        );
        // Idempotent when --settings already present.
        push_agy_orchestrator_settings_arg(
            AgentKind::Agy,
            Some("gemini-pro-orchestrator-neon"),
            Some(&orch),
            &mut extra,
        )
        .unwrap();
        assert_eq!(extra.len(), 2);

        // Codex resume validates all three service tiers.
        let ultrafast = build_resume_cmd(&ResumeRequest {
            agent: AgentKind::Codex,
            bin: None,
            resume_id: "th-1".into(),
            cwd: None,
            model: Some("gpt-6.2-sol".into()),
            effort: Some("medium".into()),
            bypass_permissions: false,
            service_tier: Some("ultrafast".into()),
            agy_orchestrator: None,
        })
        .unwrap();
        assert!(ultrafast.contains(&"service_tier=\"ultrafast\"".to_string()));
        let default_tier = build_resume_cmd(&ResumeRequest {
            agent: AgentKind::Codex,
            bin: None,
            resume_id: "th-2".into(),
            cwd: None,
            model: Some("gpt-6.2-sol".into()),
            effort: Some("high".into()),
            bypass_permissions: false,
            service_tier: Some("default".into()),
            agy_orchestrator: None,
        })
        .unwrap();
        assert!(default_tier.contains(&"service_tier=\"default\"".to_string()));
    }
}
