//! Live & suspended model, reasoning-effort, Codex speed-tier, and AGY Orchestrator
//! dual-model configuration switcher (`POST /api/sessions/{id}/model`).

use super::metrics::extract_agy_effort_from_model;
use super::models::{
    builtin_model_catalog, enrich_agy_orchestrator_config, format_agy_model_label_from_catalog,
    ModelOption,
};
use super::state::ModelSwitchPin;
use super::{lock, Core};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use starfane_proto::{
    id, AgentKind, AgyOrchestratorConfig, ApiError, Effort, ErrorCode, HostId, HostKind, PaneId,
    SessionId, SessionRecord, SessionState, LOCAL_HOST_ID,
};
use starfane_tmux::qualify_host_pane;
use std::path::{Path, PathBuf};
use tokio::time::Duration;

const SLASH_CHAIN_DELAY: Duration = Duration::from_millis(450);
const SUSPEND_BEFORE_RESUME_DELAY: Duration = Duration::from_millis(150);

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct SwitchModelRequest {
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
    #[serde(default)]
    pub service_tier: Option<String>,
    #[serde(default)]
    pub agy_orchestrator: Option<AgyOrchestratorConfig>,
    #[serde(default)]
    pub allow_fresh: bool,
    #[serde(default)]
    pub save_global_default: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SwitchModelResponse {
    pub ok: bool,
    pub session_id: String,
    /// `"noop" | "suspended_config" | "inplace_slash" | "lossless_resume" | "peer_forwarded"`
    pub mode: String,
    pub restarted: bool,
    pub saved_global_default: bool,
    pub session: SessionRecord,
}

fn clean_optional_field(raw: Option<&str>, field_name: &str) -> Result<Option<String>, ApiError> {
    let Some(s) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    if s.chars().any(char::is_control) {
        return Err(ApiError::bad_request(format!(
            "{field_name} cannot contain control characters or newlines"
        )));
    }
    Ok(Some(s.to_string()))
}

fn validate_agy_orchestrator_input(orch: &AgyOrchestratorConfig) -> Result<(), ApiError> {
    let pm = orch.planner_model.trim();
    let em = orch.executor_model.trim();
    if pm.is_empty()
        || pm.chars().any(char::is_control)
        || starfane_adapters::is_fixed_effort_agy_model(pm)
    {
        return Err(ApiError::bad_request(format!(
            "invalid agy_orchestrator planner_model {pm:?}"
        )));
    }
    if em.is_empty()
        || em.chars().any(char::is_control)
        || starfane_adapters::is_fixed_effort_agy_model(em)
    {
        return Err(ApiError::bad_request(format!(
            "invalid agy_orchestrator executor_model {em:?}"
        )));
    }
    if let Some(ref pe) = orch.planner_effort {
        let t = pe.trim();
        if !t.is_empty() && (t.chars().any(char::is_control) || Effort::parse(t).is_none()) {
            return Err(ApiError::bad_request(format!(
                "invalid agy_orchestrator planner_effort {t:?}"
            )));
        }
    }
    if let Some(ref ee) = orch.executor_effort {
        let t = ee.trim();
        if !t.is_empty() && (t.chars().any(char::is_control) || Effort::parse(t).is_none()) {
            return Err(ApiError::bad_request(format!(
                "invalid agy_orchestrator executor_effort {t:?}"
            )));
        }
    }
    Ok(())
}

fn agy_base_model_id(raw: &str) -> String {
    let norm = starfane_adapters::normalize_agy_model_id_for_cli(raw);
    let trimmed = norm.trim();
    if starfane_adapters::is_fixed_effort_agy_model(trimmed) {
        return trimmed.to_ascii_lowercase();
    }
    let lower = trimmed.to_ascii_lowercase();
    for suffix in ["-low", "-medium", "-high", "-xhigh", "-max"] {
        if lower.ends_with(suffix) && trimmed.len() > suffix.len() {
            return lower[..lower.len() - suffix.len()].to_string();
        }
    }
    lower
}

fn validate_model_id_for_agent(
    agent: AgentKind,
    custom_agent: Option<&str>,
    model: &str,
) -> Result<(), ApiError> {
    if custom_agent.is_some() {
        return Ok(());
    }
    if agent == AgentKind::Dsh {
        // Support `<provider>/<model>` (e.g. `sbtunnel/deepseek-v4-pro`) while rejecting
        // empty slash segments (`/foo`, `foo/`, `foo//bar`).
        if model.starts_with('/') || model.ends_with('/') || model.contains("//") {
            return Err(ApiError::bad_request(format!(
                "invalid dsh model identifier {model:?}"
            )));
        }
    }
    Ok(())
}

fn normalize_effort_token_for_agent(
    agent: AgentKind,
    custom_agent: Option<&str>,
    raw: Option<&str>,
) -> Result<Option<String>, ApiError> {
    let Some(clean) = clean_optional_field(raw, "effort")? else {
        return Ok(None);
    };
    if agent == AgentKind::Dsh && custom_agent.is_none() && clean.eq_ignore_ascii_case("off") {
        return Ok(Some("off".to_string()));
    }
    if agent == AgentKind::Agy && custom_agent.is_none() && clean.eq_ignore_ascii_case("fixed") {
        return Ok(Some("fixed".to_string()));
    }
    if agent == AgentKind::Codex && custom_agent.is_none() && clean.eq_ignore_ascii_case("none") {
        return Ok(Some("none".to_string()));
    }
    let parsed = Effort::parse(&clean)
        .ok_or_else(|| ApiError::bad_request(format!("invalid effort {clean:?}")))?;
    if custom_agent.is_some() {
        Ok(Some(parsed.as_str().to_string()))
    } else {
        Ok(Some(parsed.for_agent(agent).to_string()))
    }
}

/// Atomically persist the selected AGY model / Orchestrator settings into
/// `<home>/.gemini/antigravity-cli/settings.json` while preserving all unrelated keys.
pub(crate) fn save_agy_global_settings(
    home: &Path,
    model: &str,
    effort: Option<&str>,
    orch: Option<&AgyOrchestratorConfig>,
    catalog_models: &[ModelOption],
) -> Result<(), ApiError> {
    let dir = home.join(".gemini/antigravity-cli");
    std::fs::create_dir_all(&dir)
        .map_err(|e| ApiError::internal(format!("create agy config dir: {e}")))?;
    let path = dir.join("settings.json");

    let mut root_obj: Map<String, Value> = match std::fs::read_to_string(&path) {
        Ok(text) => {
            if text.trim().is_empty() {
                Map::new()
            } else {
                serde_json::from_str::<Value>(&text)
                    .map_err(|e| {
                        ApiError::internal(format!(
                            "parse existing AGY settings.json ({}): {e}",
                            path.display()
                        ))
                    })?
                    .as_object()
                    .cloned()
                    .ok_or_else(|| {
                        ApiError::internal("existing AGY settings.json root is not a JSON object")
                    })?
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Map::new(),
        Err(e) => {
            return Err(ApiError::internal(format!(
                "read AGY settings.json ({}): {e}",
                path.display()
            )));
        }
    };

    let model_label = if starfane_adapters::is_fixed_effort_agy_model(model) {
        starfane_adapters::agy_orchestrator_display_label(model)
    } else {
        let eff = effort.filter(|e| !e.eq_ignore_ascii_case("fixed"));
        format_agy_model_label_from_catalog(catalog_models, model, eff)
    };
    root_obj.insert("model".into(), Value::String(model_label));

    if starfane_adapters::is_fixed_effort_agy_model(model) {
        if let Some(cfg) = orch {
            let mut copy = cfg.clone();
            enrich_agy_orchestrator_config(catalog_models, &mut copy);
            let planner = copy.planner_label.unwrap_or_else(|| {
                format_agy_model_label_from_catalog(
                    catalog_models,
                    &copy.planner_model,
                    copy.planner_effort.as_deref(),
                )
            });
            let executor = copy.executor_label.unwrap_or_else(|| {
                format_agy_model_label_from_catalog(
                    catalog_models,
                    &copy.executor_model,
                    copy.executor_effort.as_deref(),
                )
            });
            let mut orch_obj = root_obj
                .get("orchestrator")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            orch_obj.insert("planner".into(), Value::String(planner));
            orch_obj.insert("executor".into(), Value::String(executor));
            root_obj.insert("orchestrator".into(), Value::Object(orch_obj));
        }
    }

    let serialized = serde_json::to_string_pretty(&Value::Object(root_obj))
        .map_err(|e| ApiError::internal(format!("serialize AGY settings.json: {e}")))?;
    let tmp = dir.join(format!(".settings.json.tmp.{}", id::new_id("m")));
    crate::store::write_private(&tmp, format!("{serialized}\n").as_bytes())
        .map_err(|e| ApiError::internal(format!("write AGY settings temp file: {e}")))?;
    if let Err(e) = std::fs::rename(&tmp, &path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(ApiError::internal(format!(
            "replace AGY settings.json ({}): {e}",
            path.display()
        )));
    }
    Ok(())
}

/// Atomically persist the selected Codex model / reasoning effort / speed tier into
/// `<home>/.codex/config.toml` via `toml_edit` while preserving comments, `notify`,
/// `[hooks.state]`, `[projects.*]`, and `[mcp_servers.*]`.
pub(crate) fn save_codex_global_settings(
    home: &Path,
    model: &str,
    effort: Option<&str>,
    service_tier: Option<&str>,
) -> Result<(), ApiError> {
    let dir = home.join(".codex");
    std::fs::create_dir_all(&dir)
        .map_err(|e| ApiError::internal(format!("create codex config dir: {e}")))?;
    let path = dir.join("config.toml");

    let mut doc = match std::fs::read_to_string(&path) {
        Ok(text) => text.parse::<toml_edit::DocumentMut>().map_err(|e| {
            ApiError::internal(format!(
                "parse existing Codex config.toml ({}): {e}",
                path.display()
            ))
        })?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => toml_edit::DocumentMut::new(),
        Err(e) => {
            return Err(ApiError::internal(format!(
                "read Codex config.toml ({}): {e}",
                path.display()
            )));
        }
    };

    doc["model"] = toml_edit::value(model.trim());
    if let Some(eff) = effort.map(str::trim).filter(|s| !s.is_empty()) {
        doc["model_reasoning_effort"] = toml_edit::value(eff);
    }
    if let Some(raw_tier) = service_tier.map(str::trim).filter(|s| !s.is_empty()) {
        let config_tier = match starfane_adapters::normalize_codex_service_tier(raw_tier) {
            Some("priority") => "fast",
            Some("ultrafast") => "ultrafast",
            Some("default") => "default",
            _ => raw_tier,
        };
        doc["service_tier"] = toml_edit::value(config_tier);
    }

    let mut out = doc.to_string();
    if !out.ends_with('\n') {
        out.push('\n');
    }
    let tmp = dir.join(format!(".config.toml.tmp.{}", id::new_id("m")));
    crate::store::write_private(&tmp, out.as_bytes())
        .map_err(|e| ApiError::internal(format!("write Codex config temp file: {e}")))?;
    if let Err(e) = std::fs::rename(&tmp, &path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(ApiError::internal(format!(
            "replace Codex config.toml ({}): {e}",
            path.display()
        )));
    }
    Ok(())
}

/// Decide the zero-restart in-place slash commands for a live idle Codex session, if safe.
///
/// Empirically verified on `codex-cli 0.177.4`:
/// - `/model <slug>` switches the active model in-place without restarting or mutating
///   `~/.codex/config.toml`, and resets reasoning effort to the model's `default_reasoning_level`.
/// - `/model <slug> <effort>` does NOT change reasoning effort, and `/ultrafast` does not exist.
/// - Bare `/fast` toggles `default <-> fast` in-place AND persists to `~/.codex/config.toml`,
///   so we only use it when `save_global_default` is explicitly requested and the current tier is known.
#[allow(clippy::too_many_arguments)]
pub(crate) fn plan_codex_inplace_commands(
    cur_model: Option<&str>,
    next_model: Option<&str>,
    cur_effort: Option<&str>,
    next_effort: Option<&str>,
    cur_service_tier: Option<&str>,
    next_service_tier: Option<&str>,
    target_model_default_effort: Option<&str>,
    save_global_default: bool,
) -> Option<Vec<String>> {
    let cur_tier_norm = cur_service_tier
        .and_then(starfane_adapters::normalize_codex_service_tier)
        .unwrap_or("default");
    let next_tier_norm = next_service_tier
        .and_then(starfane_adapters::normalize_codex_service_tier)
        .unwrap_or("default");

    let model_changed = next_model != cur_model;
    let effort_changed = next_effort != cur_effort;
    let tier_changed = next_tier_norm != cur_tier_norm;

    // Case 1: Model change only (no tier change), and desired effort matches the target model's
    // built-in default reasoning effort (or no explicit effort was requested).
    if model_changed && !tier_changed {
        let target_m = next_model?.trim();
        if target_m.is_empty() || target_m.chars().any(char::is_whitespace) {
            return None;
        }
        let effort_ok = match next_effort {
            None => true,
            Some(ne) => target_model_default_effort.is_some_and(|de| de.eq_ignore_ascii_case(ne)),
        };
        if effort_ok {
            return Some(vec![format!("/model {target_m}")]);
        }
        return None;
    }

    // Case 2: Explicit global-default fast toggle (`default <-> priority`) with no model/effort change.
    if !model_changed
        && !effort_changed
        && tier_changed
        && save_global_default
        && cur_service_tier.is_some()
        && matches!(
            (cur_tier_norm, next_tier_norm),
            ("default", "priority") | ("priority", "default")
        )
    {
        return Some(vec!["/fast".to_string()]);
    }

    None
}

fn measure_local_transcript_len(
    agent: AgentKind,
    home: Option<&Path>,
    session: &SessionRecord,
) -> Option<u64> {
    if !session.is_local_host() {
        return None;
    }
    let _ = agent;
    let path = super::transcript::resolve_transcript_path_with_home(home, session)?;
    std::fs::metadata(path).ok().map(|m| m.len())
}

impl Core {
    /// Rebuild the waiting `tmux respawn-pane -k` script inside an already-suspended tmux pane
    /// so waking via `[Enter]` or Web `Wake` launches with the session's updated model/effort/settings.
    pub(crate) async fn refresh_suspended_waiter(
        &self,
        session_id: &SessionId,
    ) -> Result<(), ApiError> {
        let (rec_snapshot, pane_opt, host_id, resume_id_opt, bypass_perms, local_bin) = {
            let st = lock(&self.inner.state);
            let s = st
                .sessions
                .get(session_id)
                .ok_or_else(|| ApiError::not_found(format!("session {session_id}")))?;
            if s.state != SessionState::Suspended {
                return Err(ApiError::new(
                    ErrorCode::Conflict,
                    "session is not suspended",
                ));
            }
            let rid_opt = self.resolve_session_resume_id(s);
            let host_id = HostId::new(s.effective_host_id());
            let bypass = self.inner.cfg.tmux.backup.restore_bypass_permissions;
            let bin = (host_id.as_str() == LOCAL_HOST_ID).then(|| {
                if s.agent == AgentKind::Dsh {
                    PathBuf::from(super::discover::resolve_starfane_self_exe())
                } else {
                    PathBuf::from(self.inner.cfg.agent_bin(s.agent))
                }
            });
            (s.clone(), s.pane.clone(), host_id, rid_opt, bypass, bin)
        };

        let Some(pane) = pane_opt else {
            return Ok(());
        };
        if host_id.as_str() == LOCAL_HOST_ID && starfane_tmux::is_zellij_pane_id(pane.as_str()) {
            // Zellij wake passes fresh `resume_argv` directly on `wake_suspended_pane`.
            return Ok(());
        }

        let custom_spec_opt = rec_snapshot
            .custom_agent
            .as_deref()
            .and_then(|cid| self.inner.cfg.find_custom_agent(cid));
        let (resume_argv, waiter_tag) = match (custom_spec_opt.as_ref(), resume_id_opt) {
            (Some(spec), Some(rid)) => (
                spec.build_resume_cmd(
                    None,
                    &rid,
                    rec_snapshot.cwd.as_deref(),
                    rec_snapshot.model.as_deref(),
                    rec_snapshot.effort.as_deref(),
                    bypass_perms,
                )
                .map_err(|e| ApiError::bad_request(e.to_string()))?,
                rid,
            ),
            (Some(spec), None) => {
                let eff = rec_snapshot.effort.as_deref().and_then(Effort::parse);
                (
                    spec.build_spawn_cmd(
                        None,
                        Path::new(rec_snapshot.cwd.as_deref().unwrap_or(".")),
                        rec_snapshot.model.as_deref(),
                        eff,
                        None,
                        &[],
                    )
                    .map_err(|e| ApiError::bad_request(e.to_string()))?,
                    "fresh-session".to_string(),
                )
            }
            (None, Some(rid)) => (
                starfane_adapters::build_resume_cmd(&starfane_adapters::ResumeRequest {
                    agent: rec_snapshot.agent,
                    bin: local_bin,
                    resume_id: rid.clone(),
                    cwd: rec_snapshot.cwd.clone(),
                    model: rec_snapshot.model.clone(),
                    effort: rec_snapshot.effort.clone(),
                    bypass_permissions: bypass_perms,
                    service_tier: rec_snapshot.service_tier.clone(),
                    agy_orchestrator: rec_snapshot.agy_orchestrator.clone(),
                })
                .map_err(|e| ApiError::bad_request(e.to_string()))?,
                rid,
            ),
            (None, None) => (
                Self::build_fresh_relaunch_argv(
                    rec_snapshot.agent,
                    local_bin,
                    rec_snapshot.cwd.as_deref(),
                    rec_snapshot.model.as_deref(),
                    rec_snapshot.effort.as_deref(),
                    bypass_perms,
                    rec_snapshot.service_tier.as_deref(),
                    rec_snapshot.agy_orchestrator.as_ref(),
                )?,
                "fresh-session".to_string(),
            ),
        };

        let waiter_script = if let Some(ref spec) = custom_spec_opt {
            spec.build_suspend_waiter_script(&waiter_tag, &resume_argv)
        } else {
            starfane_adapters::build_tmux_suspend_waiter_script(
                rec_snapshot.agent,
                &waiter_tag,
                &resume_argv,
            )
        };

        if host_id.as_str() != LOCAL_HOST_ID {
            let provider = self
                .remote_node(&host_id)
                .ok_or_else(|| ApiError::not_found(format!("unknown remote host {host_id}")))?;
            let (_, local_pane) = starfane_tmux::split_host_prefix(pane.as_str());
            if starfane_tmux::is_zellij_pane_id(local_pane) {
                return Ok(());
            }
            let remote_sid = session_id
                .as_str()
                .strip_prefix(&format!("{}:", host_id.as_str()))
                .map(SessionId::new)
                .unwrap_or_else(|| session_id.clone());
            provider
                .suspend_pane(
                    &remote_sid,
                    &PaneId::new(local_pane),
                    rec_snapshot.cwd.as_deref(),
                    &waiter_script,
                    true,
                )
                .await?;
        } else {
            let core = self.clone();
            let req = starfane_tmux::SuspendPaneReq {
                pane,
                cwd: rec_snapshot.cwd.clone(),
                pane_name: rec_snapshot
                    .tmux_label
                    .clone()
                    .or_else(|| rec_snapshot.tmux_target.clone()),
                waiter_script,
                resume_argv,
            };
            tokio::task::spawn_blocking(move || core.inner.mux.suspend_pane(&req))
                .await
                .map_err(|e| ApiError::internal(e.to_string()))?
                .map_err(|e| {
                    ApiError::new(
                        ErrorCode::Unavailable,
                        format!("refresh suspended waiter: {e}"),
                    )
                })?;
        }
        Ok(())
    }

    /// Switch model, reasoning effort, Codex speed tier, or AGY Orchestrator dual-model
    /// settings for a live idle or suspended coding-agent session.
    pub async fn switch_session_model(
        &self,
        session_id: &SessionId,
        req: SwitchModelRequest,
    ) -> Result<SwitchModelResponse, ApiError> {
        let req_model_clean = clean_optional_field(req.model.as_deref(), "model")?;
        let req_tier_raw = clean_optional_field(req.service_tier.as_deref(), "service_tier")?;
        if let Some(ref orch) = req.agy_orchestrator {
            validate_agy_orchestrator_input(orch)?;
        }

        let (rec_snap, host_id) = {
            let st = lock(&self.inner.state);
            let s = st
                .sessions
                .get(session_id)
                .ok_or_else(|| ApiError::not_found(format!("session {session_id}")))?;
            if s.is_subagent || s.agent.is_shell() {
                return Err(ApiError::bad_request(
                    "only root coding-agent sessions support model switching",
                ));
            }
            if s.state == SessionState::Ended {
                return Err(ApiError::bad_request(
                    "cannot switch model on an ended session",
                ));
            }
            if matches!(
                s.state,
                SessionState::Working | SessionState::NeedsPermission
            ) {
                return Err(ApiError::new(
                    ErrorCode::Conflict,
                    "session_busy: 会话正在运行中，请先点击 Esc 中断或等待本轮完成后再切换模型",
                ));
            }
            (s.clone(), HostId::new(s.effective_host_id()))
        };

        if req.save_global_default
            && (host_id.as_str() != LOCAL_HOST_ID
                || !matches!(rec_snap.agent, AgentKind::Agy | AgentKind::Codex)
                || rec_snap.custom_agent.is_some())
        {
            return Err(ApiError::bad_request(
                "save_global_default is only supported for local AGY and Codex sessions",
            ));
        }

        if let Some(ref raw_tier) = req_tier_raw {
            let norm = starfane_adapters::normalize_codex_service_tier(raw_tier).ok_or_else(|| {
                ApiError::bad_request(format!(
                    "invalid service_tier {raw_tier:?}; expected default, fast, priority, or ultrafast"
                ))
            })?;
            if (rec_snap.agent != AgentKind::Codex || rec_snap.custom_agent.is_some())
                && norm != "default"
            {
                return Err(ApiError::bad_request(format!(
                    "service_tier {raw_tier:?} is only supported for codex"
                )));
            }
        }
        let parsed_tier = (rec_snap.agent == AgentKind::Codex && rec_snap.custom_agent.is_none())
            .then(|| {
                req_tier_raw
                    .as_deref()
                    .and_then(starfane_adapters::normalize_codex_service_tier)
                    .map(str::to_string)
            })
            .flatten();

        let parsed_effort_norm = normalize_effort_token_for_agent(
            rec_snap.agent,
            rec_snap.custom_agent.as_deref(),
            req.effort.as_deref(),
        )?;
        if let Some(ref m) = req_model_clean {
            validate_model_id_for_agent(rec_snap.agent, rec_snap.custom_agent.as_deref(), m)?;
        }

        if req.agy_orchestrator.is_some()
            && (rec_snap.agent != AgentKind::Agy || rec_snap.custom_agent.is_some())
        {
            return Err(ApiError::bad_request(
                "agy_orchestrator is only supported for agy sessions",
            ));
        }

        // Forward Peer-host requests to the Peer daemon owning this session.
        if host_id.as_str() != LOCAL_HOST_ID {
            let provider = self
                .remote_node(&host_id)
                .ok_or_else(|| ApiError::not_found(format!("unknown remote host {host_id}")))?;
            if provider.kind() == HostKind::Peer {
                let remote_sid = session_id
                    .as_str()
                    .strip_prefix(&format!("{}:", host_id.as_str()))
                    .map(SessionId::new)
                    .unwrap_or_else(|| session_id.clone());
                let mut peer_res = provider.switch_session_model(&remote_sid, &req).await?;
                peer_res.session.session_id = session_id.clone();
                peer_res.session_id = session_id.0.clone();
                peer_res.session.host_id = Some(host_id.clone());
                if peer_res.session.host_display_name.is_none() {
                    peer_res.session.host_display_name = rec_snap.host_display_name.clone();
                }
                if let Some(p) = peer_res.session.pane.take() {
                    let (_, raw_pane) = starfane_tmux::split_host_prefix(p.as_str());
                    peer_res.session.pane =
                        Some(qualify_host_pane(&host_id, &PaneId::new(raw_pane)));
                }
                {
                    let mut st = lock(&self.inner.state);
                    st.model_switch_pins.insert(
                        session_id.clone(),
                        ModelSwitchPin {
                            switched_at_ms: id::now_ms(),
                            prev_model: rec_snap.model.clone(),
                            prev_effort: rec_snap.effort.clone(),
                            baseline_transcript_len: None,
                            inplace_slash: false,
                        },
                    );
                    st.sessions
                        .insert(session_id.clone(), peer_res.session.clone());
                }
                self.mark_dirty();
                self.publish_session(peer_res.session.clone());
                self.refresh_attention();
                self.flush_snapshot_async().await;
                return Ok(peer_res);
            }
        }

        // Load catalog when AGY Orchestrator, Codex in-place planning, or global settings persistence needs labels/defaults.
        let (agy_catalog, codex_catalog) = if rec_snap.agent == AgentKind::Agy
            && rec_snap.custom_agent.is_none()
            && (req.save_global_default
                || req.agy_orchestrator.is_some()
                || req_model_clean
                    .as_deref()
                    .or(rec_snap.model.as_deref())
                    .is_some_and(starfane_adapters::is_fixed_effort_agy_model))
        {
            (
                Some(
                    self.model_catalog_for_host(Some(host_id.as_str()))
                        .await
                        .unwrap_or_else(|_| builtin_model_catalog())
                        .agy,
                ),
                None,
            )
        } else if rec_snap.agent == AgentKind::Codex && rec_snap.custom_agent.is_none() {
            (
                None,
                Some(
                    self.model_catalog_for_host(Some(host_id.as_str()))
                        .await
                        .unwrap_or_else(|_| builtin_model_catalog())
                        .codex,
                ),
            )
        } else {
            (None, None)
        };

        let cur_model = rec_snap.model.clone();
        let cur_effort = rec_snap.effort.clone();
        let cur_service_tier = rec_snap.service_tier.clone();
        let cur_orch = rec_snap.agy_orchestrator.clone();

        let (next_model, next_effort, next_service_tier, next_orch) = if rec_snap
            .custom_agent
            .is_some()
        {
            (
                req_model_clean.clone().or_else(|| cur_model.clone()),
                parsed_effort_norm.clone().or_else(|| cur_effort.clone()),
                None,
                None,
            )
        } else {
            match rec_snap.agent {
                AgentKind::Agy => {
                    let chosen_raw = req_model_clean
                        .clone()
                        .or_else(|| cur_model.clone())
                        .or_else(|| agy_catalog.as_ref().map(|c| c.default.clone()))
                        .ok_or_else(|| {
                            ApiError::bad_request("model must be specified for agy session")
                        })?;
                    let normalized_cli =
                        starfane_adapters::normalize_agy_model_id_for_cli(&chosen_raw);
                    if starfane_adapters::is_fixed_effort_agy_model(&normalized_cli) {
                        let cat_models = agy_catalog
                            .as_ref()
                            .map(|c| c.models.as_slice())
                            .unwrap_or(&[]);
                        let mut orch = req
                            .agy_orchestrator
                            .clone()
                            .or_else(|| cur_orch.clone())
                            .or_else(|| {
                                agy_catalog
                                    .as_ref()
                                    .and_then(|c| c.default_orchestrator.clone())
                            })
                            .ok_or_else(|| {
                                ApiError::bad_request(
                                    "agy_orchestrator planner and executor models are required",
                                )
                            })?;
                        validate_agy_orchestrator_input(&orch)?;
                        enrich_agy_orchestrator_config(cat_models, &mut orch);
                        (
                            Some(normalized_cli),
                            Some("fixed".to_string()),
                            None,
                            Some(orch),
                        )
                    } else {
                        let req_eff_enum = parsed_effort_norm
                            .as_deref()
                            .filter(|e| *e != "fixed")
                            .and_then(Effort::parse);
                        let eff_from_model = extract_agy_effort_from_model(&normalized_cli)
                            .and_then(|e| Effort::parse(&e));
                        let prev_eff_enum = cur_effort
                            .as_deref()
                            .filter(|e| *e != "fixed")
                            .and_then(Effort::parse);
                        let effective_eff = if req_eff_enum.is_some() {
                            req_eff_enum
                        } else if req_model_clean.is_some() {
                            eff_from_model.or(prev_eff_enum).or(Some(Effort::High))
                        } else {
                            eff_from_model.or(prev_eff_enum)
                        };
                        let resolved =
                            starfane_adapters::resolve_agy_model_id(&normalized_cli, effective_eff);
                        let final_effort = extract_agy_effort_from_model(&resolved)
                            .or_else(|| effective_eff.map(|e| e.as_str().to_string()));
                        (Some(resolved), final_effort, None, None)
                    }
                }
                AgentKind::Codex => (
                    req_model_clean.clone().or_else(|| cur_model.clone()),
                    parsed_effort_norm.clone().or_else(|| cur_effort.clone()),
                    parsed_tier.clone().or_else(|| cur_service_tier.clone()),
                    None,
                ),
                AgentKind::Claude | AgentKind::Dsh => (
                    req_model_clean.clone().or_else(|| cur_model.clone()),
                    parsed_effort_norm.clone().or_else(|| cur_effort.clone()),
                    None,
                    None,
                ),
                AgentKind::Shell => unreachable!("checked above"),
            }
        };

        // Helper closure-style block for optional global settings persistence.
        let agy_models_ref: &[ModelOption] = agy_catalog
            .as_ref()
            .map(|c| c.models.as_slice())
            .unwrap_or(&[]);

        let persist_global_default = |home: &Path,
                                      model: &str,
                                      effort: Option<&str>,
                                      tier: Option<&str>,
                                      orch: Option<&AgyOrchestratorConfig>|
         -> Result<(), ApiError> {
            match rec_snap.agent {
                AgentKind::Agy => {
                    save_agy_global_settings(home, model, effort, orch, agy_models_ref)
                }
                AgentKind::Codex => save_codex_global_settings(home, model, effort, tier),
                _ => Ok(()),
            }
        };

        if next_model == cur_model
            && next_effort == cur_effort
            && next_service_tier == cur_service_tier
            && next_orch == cur_orch
        {
            let mut saved_global = false;
            if req.save_global_default {
                let home = self.effective_home_dir().ok_or_else(|| {
                    ApiError::internal("HOME directory is unavailable for global settings update")
                })?;
                let model_for_save = next_model
                    .as_deref()
                    .ok_or_else(|| ApiError::bad_request("missing target model"))?;
                persist_global_default(
                    &home,
                    model_for_save,
                    next_effort.as_deref(),
                    next_service_tier.as_deref(),
                    next_orch.as_ref(),
                )?;
                *lock(&self.inner.model_catalog) = None;
                saved_global = true;
            }
            return Ok(SwitchModelResponse {
                ok: true,
                session_id: session_id.0.clone(),
                mode: "noop".to_string(),
                restarted: false,
                saved_global_default: saved_global,
                session: rec_snap,
            });
        }

        // Path 1: Suspended session -> update stored configuration + refresh tmux waiter script.
        if rec_snap.state == SessionState::Suspended {
            let old_pin = {
                let mut st = lock(&self.inner.state);
                let pin = st.model_switch_pins.remove(session_id);
                let rec = st
                    .sessions
                    .get_mut(session_id)
                    .ok_or_else(|| ApiError::not_found(format!("session {session_id}")))?;
                rec.model = next_model.clone();
                rec.effort = next_effort.clone();
                rec.service_tier = next_service_tier.clone();
                rec.agy_orchestrator = next_orch.clone();
                pin
            };
            if let Err(err) = self.refresh_suspended_waiter(session_id).await {
                let mut st = lock(&self.inner.state);
                if let Some(rec) = st.sessions.get_mut(session_id) {
                    rec.model = cur_model;
                    rec.effort = cur_effort;
                    rec.service_tier = cur_service_tier;
                    rec.agy_orchestrator = cur_orch;
                }
                if let Some(p) = old_pin {
                    st.model_switch_pins.insert(session_id.clone(), p);
                }
                return Err(err);
            }
            let updated_rec = {
                let st = lock(&self.inner.state);
                st.sessions
                    .get(session_id)
                    .cloned()
                    .ok_or_else(|| ApiError::not_found(format!("session {session_id}")))?
            };
            let mut saved_global = false;
            if req.save_global_default {
                if let (Some(home), Some(m)) = (self.effective_home_dir(), next_model.as_deref()) {
                    persist_global_default(
                        &home,
                        m,
                        next_effort.as_deref(),
                        next_service_tier.as_deref(),
                        next_orch.as_ref(),
                    )?;
                    *lock(&self.inner.model_catalog) = None;
                    saved_global = true;
                }
            }
            self.mark_dirty();
            self.publish_session(updated_rec.clone());
            self.refresh_attention();
            self.flush_snapshot_async().await;
            self.audit(
                "web",
                serde_json::json!({
                    "action": "switch_session_model",
                    "mode": "suspended_config",
                    "session_id": session_id,
                    "model": updated_rec.model,
                    "effort": updated_rec.effort,
                    "service_tier": updated_rec.service_tier,
                    "saved_global_default": saved_global,
                }),
            );
            return Ok(SwitchModelResponse {
                ok: true,
                session_id: session_id.0.clone(),
                mode: "suspended_config".to_string(),
                restarted: false,
                saved_global_default: saved_global,
                session: updated_rec,
            });
        }

        // Determine whether live session supports zero-restart in-place slash commands.
        let cur_is_orch = cur_model
            .as_deref()
            .is_some_and(starfane_adapters::is_fixed_effort_agy_model);
        let next_is_orch = next_model
            .as_deref()
            .is_some_and(starfane_adapters::is_fixed_effort_agy_model);
        let codex_target_default_effort = codex_catalog.as_ref().and_then(|cat| {
            let nm = next_model.as_deref()?;
            cat.models
                .iter()
                .find(|m| m.id.eq_ignore_ascii_case(nm))
                .and_then(|m| m.default_effort.clone())
        });
        let codex_inplace_cmds = if rec_snap.agent == AgentKind::Codex
            && rec_snap.custom_agent.is_none()
            && rec_snap.pane.is_some()
        {
            plan_codex_inplace_commands(
                cur_model.as_deref(),
                next_model.as_deref(),
                cur_effort.as_deref(),
                next_effort.as_deref(),
                cur_service_tier.as_deref(),
                next_service_tier.as_deref(),
                codex_target_default_effort.as_deref(),
                req.save_global_default,
            )
        } else {
            None
        };
        let can_inplace_slash = rec_snap.custom_agent.is_none()
            && rec_snap.pane.is_some()
            && (matches!(rec_snap.agent, AgentKind::Claude | AgentKind::Dsh)
                || codex_inplace_cmds.is_some()
                || (rec_snap.agent == AgentKind::Agy
                    && !cur_is_orch
                    && !next_is_orch
                    && match (cur_model.as_deref(), next_model.as_deref()) {
                        (Some(cm), Some(nm)) => agy_base_model_id(cm) == agy_base_model_id(nm),
                        _ => false,
                    }
                    && next_effort.is_some()));

        // Path 2: Live zero-restart in-place `/model`, `/effort`, or Codex `/fast` injection.
        if can_inplace_slash {
            let cmds: Vec<String> = if let Some(cx_cmds) = codex_inplace_cmds {
                cx_cmds
            } else {
                let mut v: Vec<String> = Vec::new();
                if rec_snap.agent != AgentKind::Agy && next_model != cur_model {
                    if let Some(ref m) = next_model {
                        v.push(format!("/model {m}"));
                    }
                }
                if next_effort != cur_effort {
                    if let Some(ref e) = next_effort {
                        v.push(format!("/effort {e}"));
                    }
                }
                v
            };
            if !cmds.is_empty() {
                let home = self.effective_home_dir();
                let baseline_transcript_len =
                    measure_local_transcript_len(rec_snap.agent, home.as_deref(), &rec_snap);
                for (idx, cmd) in cmds.iter().enumerate() {
                    if idx > 0 {
                        tokio::time::sleep(SLASH_CHAIN_DELAY).await;
                    }
                    self.send_session_keys(session_id, &[], Some(cmd), true)
                        .await?;
                }
                let now = id::now_ms();
                let updated_rec = {
                    let mut st = lock(&self.inner.state);
                    st.model_switch_pins.insert(
                        session_id.clone(),
                        ModelSwitchPin {
                            switched_at_ms: now,
                            prev_model: cur_model.clone(),
                            prev_effort: cur_effort.clone(),
                            baseline_transcript_len,
                            inplace_slash: true,
                        },
                    );
                    let rec = st
                        .sessions
                        .get_mut(session_id)
                        .ok_or_else(|| ApiError::not_found(format!("session {session_id}")))?;
                    rec.model = next_model.clone();
                    rec.effort = next_effort.clone();
                    rec.service_tier = next_service_tier.clone();
                    rec.agy_orchestrator = None;
                    rec.clone()
                };
                if let Some(ref p) = updated_rec.pane {
                    self.invalidate_pane_capture(p);
                    if host_id.as_str() == LOCAL_HOST_ID {
                        let mut dc = lock(&self.inner.discovery_cache);
                        if let Some(meta) = dc.spawned_panes.get_mut(p) {
                            meta.model = next_model.clone();
                            meta.effort = next_effort.clone();
                            meta.service_tier = next_service_tier.clone();
                            meta.agy_orchestrator = None;
                        }
                    }
                }
                let mut saved_global = false;
                if req.save_global_default {
                    if let (Some(h), Some(m)) = (home, next_model.as_deref()) {
                        persist_global_default(
                            &h,
                            m,
                            next_effort.as_deref(),
                            next_service_tier.as_deref(),
                            None,
                        )?;
                        *lock(&self.inner.model_catalog) = None;
                        saved_global = true;
                    }
                }
                self.mark_dirty();
                self.publish_session(updated_rec.clone());
                self.refresh_attention();
                self.flush_snapshot_async().await;
                self.audit(
                    "web",
                    serde_json::json!({
                        "action": "switch_session_model",
                        "mode": "inplace_slash",
                        "session_id": session_id,
                        "commands": cmds,
                        "model": updated_rec.model,
                        "effort": updated_rec.effort,
                        "saved_global_default": saved_global,
                    }),
                );
                return Ok(SwitchModelResponse {
                    ok: true,
                    session_id: session_id.0.clone(),
                    mode: "inplace_slash".to_string(),
                    restarted: false,
                    saved_global_default: saved_global,
                    session: updated_rec,
                });
            }
        }

        // Path 3: Live lossless suspend + resume (`Codex`, `AGY` model/Orchestrator change, custom).
        if rec_snap.pane.is_none() {
            return Err(ApiError::bad_request(
                "session has no live terminal pane for model switch",
            ));
        }

        let old_pin = {
            let mut st = lock(&self.inner.state);
            let old = st.model_switch_pins.insert(
                session_id.clone(),
                ModelSwitchPin {
                    switched_at_ms: id::now_ms(),
                    prev_model: cur_model.clone(),
                    prev_effort: cur_effort.clone(),
                    baseline_transcript_len: None,
                    inplace_slash: false,
                },
            );
            let rec = st
                .sessions
                .get_mut(session_id)
                .ok_or_else(|| ApiError::not_found(format!("session {session_id}")))?;
            rec.model = next_model.clone();
            rec.effort = next_effort.clone();
            rec.service_tier = next_service_tier.clone();
            rec.agy_orchestrator = next_orch.clone();
            old
        };

        if let Err(err) = self.suspend_session(session_id, req.allow_fresh).await {
            let restored = {
                let mut st = lock(&self.inner.state);
                match old_pin {
                    Some(p) => {
                        st.model_switch_pins.insert(session_id.clone(), p);
                    }
                    None => {
                        st.model_switch_pins.remove(session_id);
                    }
                }
                let mut r = None;
                if let Some(rec) = st.sessions.get_mut(session_id) {
                    rec.model = cur_model;
                    rec.effort = cur_effort;
                    rec.service_tier = cur_service_tier;
                    rec.agy_orchestrator = cur_orch;
                    r = Some(rec.clone());
                }
                r
            };
            if let Some(s) = restored {
                self.publish_session(s);
            }
            return Err(err);
        }

        tokio::time::sleep(SUSPEND_BEFORE_RESUME_DELAY).await;
        if let Err(err) = self.resume_session(session_id).await {
            return Err(ApiError::new(
                err.code,
                format!(
                    "已写入新模型配置并安全休眠原会话，但自动唤醒失败（可直接点击「唤醒」重试）：{}",
                    err.message
                ),
            ));
        }

        let updated_rec = {
            let mut st = lock(&self.inner.state);
            st.model_switch_pins.insert(
                session_id.clone(),
                ModelSwitchPin {
                    switched_at_ms: id::now_ms(),
                    prev_model: cur_model,
                    prev_effort: cur_effort,
                    baseline_transcript_len: None,
                    inplace_slash: false,
                },
            );
            st.sessions
                .get(session_id)
                .cloned()
                .ok_or_else(|| ApiError::not_found(format!("session {session_id}")))?
        };

        if let Some(ref p) = updated_rec.pane {
            self.invalidate_pane_capture(p);
        }

        let mut saved_global = false;
        if req.save_global_default {
            if let (Some(home), Some(m)) = (self.effective_home_dir(), next_model.as_deref()) {
                persist_global_default(
                    &home,
                    m,
                    next_effort.as_deref(),
                    next_service_tier.as_deref(),
                    next_orch.as_ref(),
                )?;
                *lock(&self.inner.model_catalog) = None;
                saved_global = true;
            }
        }

        self.audit(
            "web",
            serde_json::json!({
                "action": "switch_session_model",
                "mode": "lossless_resume",
                "session_id": session_id,
                "model": updated_rec.model,
                "effort": updated_rec.effort,
                "service_tier": updated_rec.service_tier,
                "saved_global_default": saved_global,
            }),
        );

        Ok(SwitchModelResponse {
            ok: true,
            session_id: session_id.0.clone(),
            mode: "lossless_resume".to_string(),
            restarted: true,
            saved_global_default: saved_global,
            session: updated_rec,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::StarfaneConfig;
    use starfane_proto::{Confidence, PaneResolution};

    fn test_core(dir: &Path) -> Core {
        let cfg = StarfaneConfig::default();
        Core::new(&crate::DaemonConfig {
            state_dir: dir.join("state"),
            socket: dir.join("state/starfaned.sock"),
            config: cfg,
            web_dir: None,
            foreground: true,
        })
        .unwrap()
    }

    fn mk_session(sid: &str, agent: AgentKind, state: SessionState) -> SessionRecord {
        SessionRecord {
            session_id: SessionId::new(sid),
            agent,
            custom_agent: None,
            pane: Some(PaneId::new("%11")),
            pane_resolution: PaneResolution::Env,
            cwd: Some("/tmp".into()),
            git_root: None,
            model: Some(match agent {
                AgentKind::Agy => "gemini-4-neon-high".into(),
                AgentKind::Codex => "gpt-6.2-sol".into(),
                AgentKind::Claude => "opus".into(),
                AgentKind::Dsh => "deepseek-v4-pro".into(),
                AgentKind::Shell => "zsh".into(),
            }),
            effort: Some("high".into()),
            state,
            state_since_ms: 1_000,
            last_event_id: None,
            last_event_ms: 1_000,
            last_message: None,
            last_error: None,
            parent_session_id: None,
            is_subagent: false,
            subagent_count: 0,
            active_subagents: 0,
            stage: None,
            unread_inbox: 0,
            confidence: Confidence::Exact,
            tmux_target: Some("dev:1.0".into()),
            tmux_label: Some("dev-win".into()),
            discovered_only: false,
            transcript_path: None,
            metrics: None,
            host_id: None,
            host_display_name: None,
            mux_kind: Some("tmux".into()),
            resume_id: Some("res-123".into()),
            suspended_at_ms: (state == SessionState::Suspended).then_some(2_000),
            recovery: None,
            service_tier: None,
            agy_orchestrator: None,
            rollover_from: None,
            rollover_to: None,
        }
    }

    #[tokio::test]
    async fn validates_busy_ended_subagent_tier_and_global_default_constraints() {
        let dir = std::env::temp_dir().join(format!("starfane-ms-val-{}", id::new_id("T")));
        let core = test_core(&dir);
        {
            let mut st = lock(&core.inner.state);
            st.sessions.insert(
                SessionId::new("s-work"),
                mk_session("s-work", AgentKind::Agy, SessionState::Working),
            );
            st.sessions.insert(
                SessionId::new("s-ended"),
                mk_session("s-ended", AgentKind::Claude, SessionState::Ended),
            );
            let mut sub = mk_session("s-sub", AgentKind::Claude, SessionState::Idle);
            sub.is_subagent = true;
            st.sessions.insert(SessionId::new("s-sub"), sub);
            st.sessions.insert(
                SessionId::new("s-sh"),
                mk_session("s-sh", AgentKind::Shell, SessionState::Idle),
            );
            st.sessions.insert(
                SessionId::new("s-cl"),
                mk_session("s-cl", AgentKind::Claude, SessionState::Idle),
            );
        }

        let err_busy = core
            .switch_session_model(
                &SessionId::new("s-work"),
                SwitchModelRequest {
                    model: Some("gemini-4-carbon".into()),
                    effort: Some("high".into()),
                    service_tier: None,
                    agy_orchestrator: None,
                    allow_fresh: false,
                    save_global_default: false,
                },
            )
            .await
            .unwrap_err();
        assert_eq!(err_busy.code, ErrorCode::Conflict);

        let err_ended = core
            .switch_session_model(
                &SessionId::new("s-ended"),
                SwitchModelRequest {
                    model: Some("sonnet".into()),
                    effort: None,
                    service_tier: None,
                    agy_orchestrator: None,
                    allow_fresh: false,
                    save_global_default: false,
                },
            )
            .await
            .unwrap_err();
        assert_eq!(err_ended.code, ErrorCode::BadRequest);

        let err_sub = core
            .switch_session_model(
                &SessionId::new("s-sub"),
                SwitchModelRequest {
                    model: Some("sonnet".into()),
                    effort: None,
                    service_tier: None,
                    agy_orchestrator: None,
                    allow_fresh: false,
                    save_global_default: false,
                },
            )
            .await
            .unwrap_err();
        assert_eq!(err_sub.code, ErrorCode::BadRequest);

        let err_sh = core
            .switch_session_model(
                &SessionId::new("s-sh"),
                SwitchModelRequest {
                    model: Some("opus".into()),
                    effort: None,
                    service_tier: None,
                    agy_orchestrator: None,
                    allow_fresh: false,
                    save_global_default: false,
                },
            )
            .await
            .unwrap_err();
        assert_eq!(err_sh.code, ErrorCode::BadRequest);

        let err_tier = core
            .switch_session_model(
                &SessionId::new("s-cl"),
                SwitchModelRequest {
                    model: Some("sonnet".into()),
                    effort: None,
                    service_tier: Some("ultrafast".into()),
                    agy_orchestrator: None,
                    allow_fresh: false,
                    save_global_default: false,
                },
            )
            .await
            .unwrap_err();
        assert_eq!(err_tier.code, ErrorCode::BadRequest);

        let err_global = core
            .switch_session_model(
                &SessionId::new("s-cl"),
                SwitchModelRequest {
                    model: Some("sonnet".into()),
                    effort: None,
                    service_tier: None,
                    agy_orchestrator: None,
                    allow_fresh: false,
                    save_global_default: true,
                },
            )
            .await
            .unwrap_err();
        assert_eq!(err_global.code, ErrorCode::BadRequest);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn suspended_session_updates_config_without_waking_and_preserves_pane_less() {
        let dir = std::env::temp_dir().join(format!("starfane-ms-susp-{}", id::new_id("T")));
        let core = test_core(&dir);
        {
            let mut st = lock(&core.inner.state);
            let mut s = mk_session("s-susp", AgentKind::Agy, SessionState::Suspended);
            s.pane = None; // Pane-less test still updates config cleanly without spawning tmux
            st.sessions.insert(SessionId::new("s-susp"), s);

            let mut cx = mk_session("s-cx-susp", AgentKind::Codex, SessionState::Suspended);
            cx.pane = None;
            st.sessions.insert(SessionId::new("s-cx-susp"), cx);

            let mut dsh = mk_session("s-dsh-susp", AgentKind::Dsh, SessionState::Suspended);
            dsh.pane = None;
            st.sessions.insert(SessionId::new("s-dsh-susp"), dsh);
        }

        let res = core
            .switch_session_model(
                &SessionId::new("s-susp"),
                SwitchModelRequest {
                    model: Some("gemini-pro-orchestrator-neon".into()),
                    effort: None,
                    service_tier: None,
                    agy_orchestrator: Some(AgyOrchestratorConfig {
                        planner_model: "gemini-4-neon".into(),
                        planner_effort: Some("xhigh".into()),
                        planner_label: None,
                        executor_model: "gemini-4-hydrogen".into(),
                        executor_effort: Some("high".into()),
                        executor_label: None,
                    }),
                    allow_fresh: false,
                    save_global_default: false,
                },
            )
            .await
            .unwrap();
        assert_eq!(res.mode, "suspended_config");
        assert!(!res.restarted);
        assert_eq!(res.session.state, SessionState::Suspended);
        assert_eq!(
            res.session.model.as_deref(),
            Some("gemini-pro-orchestrator-neon")
        );
        assert_eq!(res.session.effort.as_deref(), Some("fixed"));
        let orch = res.session.agy_orchestrator.as_ref().unwrap();
        assert_eq!(orch.planner_label.as_deref(), Some("Gemini Neon (XHigh)"));
        assert_eq!(
            orch.executor_label.as_deref(),
            Some("Gemini Hydrogen (High)")
        );

        let helium_res = core
            .switch_session_model(
                &SessionId::new("s-susp"),
                SwitchModelRequest {
                    model: Some("gemini-helium".into()),
                    effort: Some("high".into()),
                    service_tier: None,
                    agy_orchestrator: None,
                    allow_fresh: false,
                    save_global_default: false,
                },
            )
            .await
            .unwrap();
        assert_eq!(
            helium_res.session.model.as_deref(),
            Some("gemini-helium-high")
        );
        assert_eq!(helium_res.session.effort.as_deref(), Some("high"));

        let dsh_res = core
            .switch_session_model(
                &SessionId::new("s-dsh-susp"),
                SwitchModelRequest {
                    model: Some("sbtunnel/deepseek-v4-pro".into()),
                    effort: Some("off".into()),
                    service_tier: None,
                    agy_orchestrator: None,
                    allow_fresh: false,
                    save_global_default: false,
                },
            )
            .await
            .unwrap();
        assert_eq!(dsh_res.mode, "suspended_config");
        assert_eq!(
            dsh_res.session.model.as_deref(),
            Some("sbtunnel/deepseek-v4-pro")
        );
        assert_eq!(dsh_res.session.effort.as_deref(), Some("off"));

        let dsh_bad = core
            .switch_session_model(
                &SessionId::new("s-dsh-susp"),
                SwitchModelRequest {
                    model: Some("sbtunnel/".into()),
                    effort: None,
                    service_tier: None,
                    agy_orchestrator: None,
                    allow_fresh: false,
                    save_global_default: false,
                },
            )
            .await
            .unwrap_err();
        assert_eq!(dsh_bad.code, ErrorCode::BadRequest);

        let cx_res = core
            .switch_session_model(
                &SessionId::new("s-cx-susp"),
                SwitchModelRequest {
                    model: Some("gpt-6.2-sol".into()),
                    effort: Some("xhigh".into()),
                    service_tier: Some("fast".into()),
                    agy_orchestrator: None,
                    allow_fresh: false,
                    save_global_default: false,
                },
            )
            .await
            .unwrap();
        assert_eq!(cx_res.mode, "suspended_config");
        assert_eq!(cx_res.session.service_tier.as_deref(), Some("priority"));
        assert_eq!(cx_res.session.effort.as_deref(), Some("xhigh"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_agy_global_settings_preserves_unrelated_keys_and_formats_orchestrator() {
        let home = std::env::temp_dir().join(format!("starfane-agy-glob-{}", id::new_id("T")));
        let dir = home.join(".gemini/antigravity-cli");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("settings.json"),
            r#"{
  "allowNonWorkspaceAccess": true,
  "model": "Gemini 4 Neon (High)",
  "permissions": { "allow": ["command(git log)"] },
  "trustedWorkspaces": ["/Users/test/proj"],
  "verbosity": "high"
}
"#,
        )
        .unwrap();

        let catalog = builtin_model_catalog().agy;
        let orch = AgyOrchestratorConfig {
            planner_model: "gemini-4-neon".into(),
            planner_effort: Some("xhigh".into()),
            planner_label: None,
            executor_model: "gemini-4-hydrogen".into(),
            executor_effort: Some("high".into()),
            executor_label: None,
        };
        save_agy_global_settings(
            &home,
            "gemini-pro-orchestrator-neon",
            Some("fixed"),
            Some(&orch),
            &catalog.models,
        )
        .unwrap();

        let saved: Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join("settings.json")).unwrap())
                .unwrap();
        assert_eq!(saved["allowNonWorkspaceAccess"], true);
        assert_eq!(saved["permissions"]["allow"][0], "command(git log)");
        assert_eq!(saved["trustedWorkspaces"][0], "/Users/test/proj");
        assert_eq!(saved["verbosity"], "high");
        assert_eq!(saved["model"], "Orchestrator (Neon)");
        assert_eq!(saved["orchestrator"]["planner"], "Gemini Neon (XHigh)");
        assert_eq!(saved["orchestrator"]["executor"], "Gemini Hydrogen (High)");

        save_agy_global_settings(&home, "gemini-helium", Some("high"), None, &catalog.models)
            .unwrap();
        let saved_helium: Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join("settings.json")).unwrap())
                .unwrap();
        assert_eq!(saved_helium["model"], "Gemini Helium (High)");

        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn save_codex_global_settings_preserves_notify_hooks_and_comments() {
        let home = std::env::temp_dir().join(format!("starfane-codex-glob-{}", id::new_id("T")));
        let dir = home.join(".codex");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("config.toml"),
            r#"# User comment preserved
model = "gpt-6.2-sol"
model_reasoning_effort = "medium"
notify = ["starfane", "hook", "codex", "notify"]

[hooks.state]
"/Users/test/.codex/hooks.json" = "abc123"

[projects."/Users/test/proj"]
trust_level = "trusted"
"#,
        )
        .unwrap();

        save_codex_global_settings(&home, "gpt-6.3-astra", Some("persistent"), Some("priority"))
            .unwrap();

        let text = std::fs::read_to_string(dir.join("config.toml")).unwrap();
        assert!(text.contains("# User comment preserved"));
        assert!(text.contains("model = \"gpt-6.3-astra\""));
        assert!(text.contains("model_reasoning_effort = \"persistent\""));
        assert!(text.contains("service_tier = \"fast\""));
        assert!(text.contains("notify = [\"starfane\", \"hook\", \"codex\", \"notify\"]"));
        assert!(text.contains("[hooks.state]"));
        assert!(text.contains("abc123"));
        assert!(text.contains("trust_level = \"trusted\""));

        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn plan_codex_inplace_commands_routes_safely() {
        // Model-only switch matching target model default effort -> in-place `/model <slug>`.
        assert_eq!(
            plan_codex_inplace_commands(
                Some("gpt-6.3-astra"),
                Some("gpt-6.2-sol"),
                Some("medium"),
                Some("low"),
                Some("default"),
                Some("default"),
                Some("low"),
                false,
            ),
            Some(vec!["/model gpt-6.2-sol".to_string()])
        );
        // Model switch requesting non-default effort -> must use lossless_resume (None).
        assert_eq!(
            plan_codex_inplace_commands(
                Some("gpt-6.3-astra"),
                Some("gpt-6.2-sol"),
                Some("medium"),
                Some("high"),
                Some("default"),
                Some("default"),
                Some("low"),
                false,
            ),
            None
        );
        // Fast toggle without save_global_default -> must use lossless_resume so config.toml is untouched.
        assert_eq!(
            plan_codex_inplace_commands(
                Some("gpt-6.3-astra"),
                Some("gpt-6.3-astra"),
                Some("high"),
                Some("high"),
                Some("default"),
                Some("priority"),
                Some("medium"),
                false,
            ),
            None
        );
        // Fast toggle WITH save_global_default and known current tier -> in-place `/fast`.
        assert_eq!(
            plan_codex_inplace_commands(
                Some("gpt-6.3-astra"),
                Some("gpt-6.3-astra"),
                Some("high"),
                Some("high"),
                Some("default"),
                Some("priority"),
                Some("medium"),
                true,
            ),
            Some(vec!["/fast".to_string()])
        );
        // Ultrafast always uses lossless_resume.
        assert_eq!(
            plan_codex_inplace_commands(
                Some("gpt-6.2-sol"),
                Some("gpt-6.2-sol"),
                Some("low"),
                Some("low"),
                Some("default"),
                Some("ultrafast"),
                Some("low"),
                true,
            ),
            None
        );
    }
}
