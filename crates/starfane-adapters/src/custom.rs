//! Declarative External CLI Adapter Protocol (`[[custom_agents]]` & `~/.config/starfane/adapters/*.toml`).
//!
//! Enables users to register community terminal coding CLIs (`aider`, `opencode`, `goose`,
//! `qwen-code`, or arbitrary custom CLIs) with zero Rust code changes:
//! - Interactive L4 spawn & bare-interactive launch argv construction
//! - Session suspend/wake (`resume_args` with `"{resume_id}"` + waiter script generation)
//! - Pure-Rust `ps` / argv flag extraction (`resume_flag`, `model_flag`, `effort_flag`)
//! - Declarative JSON hook normalization (`event_map` + dot-path JSON extractors)

use crate::error::AdapterError;
use crate::normalize::normalize_request;
use crate::spawn::shell_single_quote;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use starfane_proto::{
    id::{new_id, prefix},
    is_valid_custom_agent_id, truncate_chars, AgentKind, Confidence, Effort, EmitRequest, EnvCtx,
    EventDetail, EventId, EventKind, NormalizedEvent, SessionId, PROTO_VERSION,
};
use std::collections::{BTreeMap, HashSet};
use std::path::Path;

const MAX_LAST_MESSAGE_CHARS: usize = 500;
const MAX_TOOL_SUMMARY_CHARS: usize = 200;
const MAX_RESUME_ID_CHARS: usize = 128;

/// Supported built-in preset identifiers for popular community coding CLIs.
pub const CUSTOM_AGENT_PRESETS: [&str; 4] = ["aider", "opencode", "goose", "qwen-code"];

/// Reserved process basenames that a custom adapter must never claim during `ps` discovery.
const RESERVED_PROCESS_NAMES: &[&str] = &[
    "claude",
    "codex",
    "agy",
    "starfane",
    "starfaned",
    "baton",
    "sh",
    "bash",
    "zsh",
    "fish",
    "dash",
    "ksh",
    "csh",
    "tcsh",
    "nu",
    "tmux",
    "zellij",
    "ssh",
    "login",
];

fn default_session_id_field() -> String {
    "session_id".to_string()
}

/// Declarative specification for an external interactive coding CLI adapter.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CustomAgentSpec {
    /// Unique lowercase slug (`[a-z0-9_-]{2,32}`, not colliding with `claude`/`codex`/`agy`/`shell`).
    pub id: String,
    /// Optional built-in community CLI preset (`"aider" | "opencode" | "goose" | "qwen-code"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preset: Option<String>,
    /// Human-friendly display name surfaced in Web UI & suspend banners.
    pub display_name: String,
    /// Executable binary name or path.
    pub bin: String,
    /// Process basenames matched during `tmux` / `zellij` discovery.
    pub process_names: Vec<String>,
    /// Base interactive spawn arguments (supports `"{prompt}"` and `"{cwd}"` placeholders).
    pub spawn_args: Vec<String>,
    /// Optional CLI flag preceding initial prompt (e.g. `"-i"`, `"--prompt"`, `"--message"`).
    /// When `None`, `"{prompt}"` in `spawn_args` is substituted or prompt is appended positionally.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_flag: Option<String>,
    /// Optional CLI flag for model selection (e.g. `"--model"` or `"-m"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_flag: Option<String>,
    /// Optional CLI flag for reasoning effort (e.g. `"--reasoning-effort"` or `"--effort"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort_flag: Option<String>,
    /// Optional CLI flag for working directory (e.g. `"-C"` or `"--cwd"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd_flag: Option<String>,
    /// Default full-permission / non-blocking approval flags appended unless already present.
    pub bypass_permissions_args: Vec<String>,
    /// Interactive resume arguments after `bin` (supports `"{resume_id}"`, e.g. `["--resume", "{resume_id}"]`).
    pub resume_args: Vec<String>,
    /// CLI flag token used to extract `resume_id` from running process argv (e.g. `"--resume"`, `"--session"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_flag: Option<String>,
    /// Declarative mapping from native hook event name to [`EventKind`].
    pub event_map: BTreeMap<String, EventKind>,
    /// Optional dot-path for event name inside JSON payload when `--event` CLI flag is omitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_name_field: Option<String>,
    /// Dot-path JSON extractor for session ID (supports `|` fallbacks, e.g. `"session.id|session_id"`).
    #[serde(default = "default_session_id_field")]
    pub session_id_field: String,
    /// Dot-path JSON extractor for working directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd_field: Option<String>,
    /// Dot-path JSON extractor for assistant message preview.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_message_field: Option<String>,
    /// Dot-path JSON extractor for error message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_field: Option<String>,
    /// Dot-path JSON extractor for transcript file path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcript_path_field: Option<String>,
    /// Dot-path JSON extractor for model name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_field: Option<String>,
    /// Dot-path JSON extractor for subagent ID (defaults to `"agent_id|subagent_id"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagent_id_field: Option<String>,
    /// Optional default model ID surfaced in Web UI `+ 新建交互会话`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_model: Option<String>,
    /// Optional candidate model IDs surfaced in Web UI `+ 新建交互会话`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<String>,
    /// Optional default target host ID (`"local"` or configured `nodes[].id`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_host: Option<String>,
    /// Optional allowed host allowlist (empty = unrestricted).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_hosts: Vec<String>,
}

impl Default for CustomAgentSpec {
    fn default() -> Self {
        Self {
            id: String::new(),
            preset: None,
            display_name: String::new(),
            bin: String::new(),
            process_names: Vec::new(),
            spawn_args: Vec::new(),
            prompt_flag: None,
            model_flag: None,
            effort_flag: None,
            cwd_flag: None,
            bypass_permissions_args: Vec::new(),
            resume_args: Vec::new(),
            resume_flag: None,
            event_map: BTreeMap::new(),
            event_name_field: None,
            session_id_field: default_session_id_field(),
            cwd_field: None,
            last_message_field: None,
            error_field: None,
            transcript_path_field: None,
            model_field: None,
            subagent_id_field: None,
            default_model: None,
            models: Vec::new(),
            default_host: None,
            allowed_hosts: Vec::new(),
        }
    }
}

/// Canonical default `event_map` shared by presets (user `event_map` entries override/extend these).
pub fn default_custom_event_map() -> BTreeMap<String, EventKind> {
    BTreeMap::from([
        ("SessionStart".into(), EventKind::SessionStart),
        ("session_start".into(), EventKind::SessionStart),
        ("session.created".into(), EventKind::SessionStart),
        ("UserPromptSubmit".into(), EventKind::Working),
        ("Working".into(), EventKind::Working),
        ("working".into(), EventKind::Working),
        ("turn_start".into(), EventKind::Working),
        ("session.busy".into(), EventKind::Working),
        ("PreToolUse".into(), EventKind::ToolStart),
        ("tool_start".into(), EventKind::ToolStart),
        ("PostToolUse".into(), EventKind::ToolEnd),
        ("tool_end".into(), EventKind::ToolEnd),
        ("PermissionRequest".into(), EventKind::NeedsPermission),
        ("NeedsPermission".into(), EventKind::NeedsPermission),
        ("needs_permission".into(), EventKind::NeedsPermission),
        ("permission.updated".into(), EventKind::NeedsPermission),
        ("NeedsInput".into(), EventKind::NeedsInput),
        ("needs_input".into(), EventKind::NeedsInput),
        ("Stop".into(), EventKind::TurnComplete),
        ("TurnComplete".into(), EventKind::TurnComplete),
        ("turn_complete".into(), EventKind::TurnComplete),
        ("session.idle".into(), EventKind::TurnComplete),
        ("StopFailure".into(), EventKind::Error),
        ("Error".into(), EventKind::Error),
        ("error".into(), EventKind::Error),
        ("session.error".into(), EventKind::Error),
        ("Interrupt".into(), EventKind::Interrupted),
        ("Interrupted".into(), EventKind::Interrupted),
        ("interrupted".into(), EventKind::Interrupted),
        ("SessionEnd".into(), EventKind::SessionEnd),
        ("session_end".into(), EventKind::SessionEnd),
        ("session.deleted".into(), EventKind::SessionEnd),
        ("SubagentStart".into(), EventKind::SubagentStart),
        ("subagent_start".into(), EventKind::SubagentStart),
        ("SubagentStop".into(), EventKind::SubagentEnd),
        ("subagent_stop".into(), EventKind::SubagentEnd),
        ("TeammateIdle".into(), EventKind::SubagentEnd),
    ])
}

/// Return the built-in template for `"aider" | "opencode" | "goose" | "qwen-code"`.
pub fn preset_custom_agent(preset_name: &str) -> Result<CustomAgentSpec, String> {
    let norm = preset_name.trim().to_ascii_lowercase();
    let base_events = default_custom_event_map();
    match norm.as_str() {
        "aider" => Ok(CustomAgentSpec {
            id: "aider".into(),
            preset: Some("aider".into()),
            display_name: "Aider".into(),
            bin: "aider".into(),
            process_names: vec!["aider".into()],
            spawn_args: Vec::new(),
            prompt_flag: Some("--message".into()),
            model_flag: Some("--model".into()),
            effort_flag: Some("--reasoning-effort".into()),
            cwd_flag: None,
            bypass_permissions_args: vec!["--yes-always".into()],
            resume_args: vec![
                "--restore-chat-history".into(),
                "--chat-history-file".into(),
                "{resume_id}".into(),
            ],
            resume_flag: Some("--chat-history-file".into()),
            event_map: base_events,
            event_name_field: Some("event|hook_event_name".into()),
            session_id_field: "session_id|chat_id".into(),
            cwd_field: Some("cwd|repo_root".into()),
            last_message_field: Some("last_assistant_message|last_message|message".into()),
            error_field: Some("error|error_message".into()),
            transcript_path_field: Some("transcript_path|chat_history_file".into()),
            model_field: Some("model".into()),
            subagent_id_field: Some("agent_id|subagent_id".into()),
            default_model: None,
            models: Vec::new(),
            default_host: None,
            allowed_hosts: Vec::new(),
        }),
        "opencode" => Ok(CustomAgentSpec {
            id: "opencode".into(),
            preset: Some("opencode".into()),
            display_name: "OpenCode".into(),
            bin: "opencode".into(),
            process_names: vec!["opencode".into()],
            spawn_args: Vec::new(),
            prompt_flag: Some("--prompt".into()),
            model_flag: Some("--model".into()),
            effort_flag: None,
            cwd_flag: None,
            bypass_permissions_args: Vec::new(),
            resume_args: vec!["--session".into(), "{resume_id}".into()],
            resume_flag: Some("--session".into()),
            event_map: base_events,
            event_name_field: Some("type|event|hook_event_name".into()),
            session_id_field: "session_id|sessionID|properties.sessionID|session.id".into(),
            cwd_field: Some("cwd|properties.cwd".into()),
            last_message_field: Some(
                "last_assistant_message|last_message|properties.message|message".into(),
            ),
            error_field: Some("error|properties.error.message|properties.error".into()),
            transcript_path_field: Some("transcript_path".into()),
            model_field: Some("model|properties.model".into()),
            subagent_id_field: Some("agent_id|subagent_id".into()),
            default_model: None,
            models: Vec::new(),
            default_host: None,
            allowed_hosts: Vec::new(),
        }),
        "goose" => Ok(CustomAgentSpec {
            id: "goose".into(),
            preset: Some("goose".into()),
            display_name: "Goose".into(),
            bin: "goose".into(),
            process_names: vec!["goose".into()],
            spawn_args: vec!["session".into()],
            prompt_flag: Some("--text".into()),
            model_flag: Some("--model".into()),
            effort_flag: None,
            cwd_flag: None,
            bypass_permissions_args: Vec::new(),
            resume_args: vec![
                "session".into(),
                "--resume".into(),
                "--name".into(),
                "{resume_id}".into(),
            ],
            resume_flag: Some("--name".into()),
            event_map: base_events,
            event_name_field: Some("event|hook_event_name|type".into()),
            session_id_field: "session_id|session.id|name".into(),
            cwd_field: Some("cwd|working_dir".into()),
            last_message_field: Some("last_assistant_message|last_message|message".into()),
            error_field: Some("error".into()),
            transcript_path_field: Some("transcript_path|session_file".into()),
            model_field: Some("model|provider_model".into()),
            subagent_id_field: Some("agent_id|subagent_id".into()),
            default_model: None,
            models: Vec::new(),
            default_host: None,
            allowed_hosts: Vec::new(),
        }),
        "qwen-code" => Ok(CustomAgentSpec {
            id: "qwen-code".into(),
            preset: Some("qwen-code".into()),
            display_name: "Qwen Code".into(),
            bin: "qwen".into(),
            process_names: vec!["qwen".into(), "qwen-code".into()],
            spawn_args: Vec::new(),
            prompt_flag: Some("-i".into()),
            model_flag: Some("--model".into()),
            effort_flag: None,
            cwd_flag: None,
            bypass_permissions_args: vec!["--yolo".into()],
            resume_args: vec!["--resume".into(), "{resume_id}".into()],
            resume_flag: Some("--resume".into()),
            event_map: base_events,
            event_name_field: Some("hook_event_name|hookEventName|event".into()),
            session_id_field: "session_id|conversationId".into(),
            cwd_field: Some("cwd".into()),
            last_message_field: Some("last_assistant_message|last_message|message".into()),
            error_field: Some("error".into()),
            transcript_path_field: Some("transcript_path|transcriptPath".into()),
            model_field: Some("model|modelName".into()),
            subagent_id_field: Some("agent_id|subagent_id".into()),
            default_model: None,
            models: Vec::new(),
            default_host: None,
            allowed_hosts: Vec::new(),
        }),
        _ => Err(format!(
            "unknown custom_agents preset {:?} (supported: {})",
            preset_name,
            CUSTOM_AGENT_PRESETS.join(", ")
        )),
    }
}

fn clean_opt(opt: &Option<String>) -> Option<String> {
    opt.as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn has_control_chars(s: &str) -> bool {
    s.chars().any(char::is_control)
}

fn validate_flag_token(ctx: &str, field: &str, raw: &Option<String>) -> Result<(), String> {
    let Some(val) = raw.as_deref() else {
        return Ok(());
    };
    let trimmed = val.trim();
    if trimmed.is_empty() || has_control_chars(trimmed) || trimmed.chars().any(char::is_whitespace)
    {
        return Err(format!(
            "custom_agents[{ctx}].{field} {val:?} must be a single non-empty token without whitespace or control chars"
        ));
    }
    Ok(())
}

impl CustomAgentSpec {
    /// Expand preset defaults (if `preset` is set), populate derived defaults (`display_name`, `bin`,
    /// `process_names`, `session_id_field`, `cwd_field`), and validate all fields strictly.
    pub fn resolved(&self) -> Result<CustomAgentSpec, String> {
        let mut out = if let Some(raw_preset) = clean_opt(&self.preset) {
            let mut base = preset_custom_agent(&raw_preset)?;
            if !self.id.trim().is_empty() {
                base.id = self.id.trim().to_string();
            }
            if !self.display_name.trim().is_empty() {
                base.display_name = self.display_name.trim().to_string();
            }
            if !self.bin.trim().is_empty() {
                base.bin = self.bin.trim().to_string();
            }
            if !self.process_names.is_empty() {
                base.process_names = self.process_names.clone();
            }
            if !self.spawn_args.is_empty() {
                base.spawn_args = self.spawn_args.clone();
            }
            if let Some(pf) = clean_opt(&self.prompt_flag) {
                base.prompt_flag = Some(pf);
            }
            if let Some(mf) = clean_opt(&self.model_flag) {
                base.model_flag = Some(mf);
            }
            if let Some(ef) = clean_opt(&self.effort_flag) {
                base.effort_flag = Some(ef);
            }
            if let Some(cf) = clean_opt(&self.cwd_flag) {
                base.cwd_flag = Some(cf);
            }
            if !self.bypass_permissions_args.is_empty() {
                base.bypass_permissions_args = self.bypass_permissions_args.clone();
            }
            if !self.resume_args.is_empty() {
                base.resume_args = self.resume_args.clone();
            }
            if let Some(rf) = clean_opt(&self.resume_flag) {
                base.resume_flag = Some(rf);
            }
            for (k, v) in &self.event_map {
                base.event_map.insert(k.trim().to_string(), *v);
            }
            if let Some(ef) = clean_opt(&self.event_name_field) {
                base.event_name_field = Some(ef);
            }
            let sid_trimmed = self.session_id_field.trim();
            if !sid_trimmed.is_empty() && sid_trimmed != "session_id" {
                base.session_id_field = sid_trimmed.to_string();
            }
            if let Some(f) = clean_opt(&self.cwd_field) {
                base.cwd_field = Some(f);
            }
            if let Some(f) = clean_opt(&self.last_message_field) {
                base.last_message_field = Some(f);
            }
            if let Some(f) = clean_opt(&self.error_field) {
                base.error_field = Some(f);
            }
            if let Some(f) = clean_opt(&self.transcript_path_field) {
                base.transcript_path_field = Some(f);
            }
            if let Some(f) = clean_opt(&self.model_field) {
                base.model_field = Some(f);
            }
            if let Some(f) = clean_opt(&self.subagent_id_field) {
                base.subagent_id_field = Some(f);
            }
            base.default_model = clean_opt(&self.default_model);
            base.models = self
                .models
                .iter()
                .map(|m| m.trim().to_string())
                .filter(|m| !m.is_empty())
                .collect();
            base.default_host = clean_opt(&self.default_host);
            base.allowed_hosts = self
                .allowed_hosts
                .iter()
                .map(|h| h.trim().to_string())
                .filter(|h| !h.is_empty())
                .collect();
            base
        } else {
            let id = self.id.trim().to_string();
            let bin = if self.bin.trim().is_empty() {
                id.clone()
            } else {
                self.bin.trim().to_string()
            };
            let display_name = if self.display_name.trim().is_empty() {
                id.clone()
            } else {
                self.display_name.trim().to_string()
            };
            let mut event_map = if self.event_map.is_empty() {
                default_custom_event_map()
            } else {
                BTreeMap::new()
            };
            for (k, v) in &self.event_map {
                event_map.insert(k.trim().to_string(), *v);
            }
            CustomAgentSpec {
                id,
                preset: None,
                display_name,
                bin,
                process_names: self.process_names.clone(),
                spawn_args: self.spawn_args.clone(),
                prompt_flag: clean_opt(&self.prompt_flag),
                model_flag: clean_opt(&self.model_flag),
                effort_flag: clean_opt(&self.effort_flag),
                cwd_flag: clean_opt(&self.cwd_flag),
                bypass_permissions_args: self.bypass_permissions_args.clone(),
                resume_args: self.resume_args.clone(),
                resume_flag: clean_opt(&self.resume_flag),
                event_map,
                event_name_field: clean_opt(&self.event_name_field),
                session_id_field: if self.session_id_field.trim().is_empty() {
                    default_session_id_field()
                } else {
                    self.session_id_field.trim().to_string()
                },
                cwd_field: clean_opt(&self.cwd_field).or_else(|| Some("cwd".into())),
                last_message_field: clean_opt(&self.last_message_field)
                    .or_else(|| Some("last_assistant_message|last_message|message".into())),
                error_field: clean_opt(&self.error_field).or_else(|| Some("error".into())),
                transcript_path_field: clean_opt(&self.transcript_path_field)
                    .or_else(|| Some("transcript_path".into())),
                model_field: clean_opt(&self.model_field).or_else(|| Some("model".into())),
                subagent_id_field: clean_opt(&self.subagent_id_field)
                    .or_else(|| Some("agent_id|subagent_id".into())),
                default_model: clean_opt(&self.default_model),
                models: self
                    .models
                    .iter()
                    .map(|m| m.trim().to_string())
                    .filter(|m| !m.is_empty())
                    .collect(),
                default_host: clean_opt(&self.default_host),
                allowed_hosts: self
                    .allowed_hosts
                    .iter()
                    .map(|h| h.trim().to_string())
                    .filter(|h| !h.is_empty())
                    .collect(),
            }
        };

        // Ensure process_names defaults to `[basename(bin)]` and trims cleanly.
        let bin_base = out
            .bin
            .rsplit('/')
            .next()
            .unwrap_or(out.bin.as_str())
            .trim()
            .to_ascii_lowercase();
        let mut normalized_procs = Vec::new();
        for raw_p in &out.process_names {
            let p = raw_p.trim().to_ascii_lowercase();
            if !p.is_empty() && !normalized_procs.contains(&p) {
                normalized_procs.push(p);
            }
        }
        if normalized_procs.is_empty() && !bin_base.is_empty() {
            normalized_procs.push(bin_base);
        }
        out.process_names = normalized_procs;

        out.validate()?;
        Ok(out)
    }

    /// Strict validation of a [`CustomAgentSpec`].
    pub fn validate(&self) -> Result<(), String> {
        if let Some(ref p) = self.preset {
            let norm = p.trim().to_ascii_lowercase();
            if !CUSTOM_AGENT_PRESETS.contains(&norm.as_str()) {
                return Err(format!(
                    "unknown custom_agents preset {p:?} (supported: {})",
                    CUSTOM_AGENT_PRESETS.join(", ")
                ));
            }
        }
        let id = self.id.trim();
        if !is_valid_custom_agent_id(id) {
            return Err(format!(
                "invalid custom_agents[].id {id:?}: must match lowercase `[a-z0-9_-]{{2,32}}`, not start with '-', and not collide with claude/codex/agy/shell"
            ));
        }
        if self.display_name.trim().is_empty() || has_control_chars(&self.display_name) {
            return Err(format!(
                "custom_agents[{id}].display_name must be non-empty and free of control chars"
            ));
        }
        let bin = self.bin.trim();
        if bin.is_empty() || has_control_chars(bin) {
            return Err(format!(
                "custom_agents[{id}].bin must be non-empty and free of control chars"
            ));
        }
        if self.process_names.is_empty() {
            return Err(format!(
                "custom_agents[{id}].process_names must contain at least one executable name"
            ));
        }
        for proc_name in &self.process_names {
            let p = proc_name.trim();
            let lower = p.to_ascii_lowercase();
            if p.is_empty()
                || p.contains('/')
                || p.contains('\\')
                || p.chars().any(char::is_whitespace)
                || has_control_chars(p)
            {
                return Err(format!(
                    "custom_agents[{id}].process_names entry {proc_name:?} must be a bare executable basename"
                ));
            }
            if RESERVED_PROCESS_NAMES.contains(&lower.as_str()) {
                return Err(format!(
                    "custom_agents[{id}].process_names entry {proc_name:?} is reserved and cannot be claimed"
                ));
            }
        }

        validate_flag_token(id, "prompt_flag", &self.prompt_flag)?;
        validate_flag_token(id, "model_flag", &self.model_flag)?;
        validate_flag_token(id, "effort_flag", &self.effort_flag)?;
        validate_flag_token(id, "cwd_flag", &self.cwd_flag)?;
        validate_flag_token(id, "resume_flag", &self.resume_flag)?;

        for (field, list) in [
            ("spawn_args", &self.spawn_args),
            ("bypass_permissions_args", &self.bypass_permissions_args),
            ("resume_args", &self.resume_args),
        ] {
            for arg in list {
                if arg.trim().is_empty() || has_control_chars(arg) {
                    return Err(format!(
                        "custom_agents[{id}].{field} contains empty or control-character argument {arg:?}"
                    ));
                }
            }
        }

        for k in self.event_map.keys() {
            if k.trim().is_empty() || has_control_chars(k) {
                return Err(format!(
                    "custom_agents[{id}].event_map keys must be non-empty and free of control chars"
                ));
            }
        }

        let sid_field = self.session_id_field.trim();
        if sid_field.is_empty() || has_control_chars(sid_field) {
            return Err(format!(
                "custom_agents[{id}].session_id_field must be non-empty and free of control chars"
            ));
        }
        for (fname, opt_path) in [
            ("event_name_field", &self.event_name_field),
            ("cwd_field", &self.cwd_field),
            ("last_message_field", &self.last_message_field),
            ("error_field", &self.error_field),
            ("transcript_path_field", &self.transcript_path_field),
            ("model_field", &self.model_field),
        ] {
            if let Some(v) = opt_path {
                if v.trim().is_empty() || has_control_chars(v) {
                    return Err(format!(
                        "custom_agents[{id}].{fname} cannot be blank or contain control chars"
                    ));
                }
            }
        }

        Ok(())
    }

    /// True when spawning this custom agent on `host_id` is permitted (`allowed_hosts` empty = unrestricted).
    pub fn is_host_allowed(&self, host_id: &str) -> bool {
        if self.allowed_hosts.is_empty() {
            return true;
        }
        let target = host_id.trim();
        let target = if target.is_empty() {
            starfane_proto::LOCAL_HOST_ID
        } else {
            target
        };
        self.allowed_hosts.iter().any(|h| h.trim() == target)
    }

    /// Build interactive launch argv (`prompt = Some(...)` for initial message, `None` for bare interactive).
    pub fn build_spawn_cmd(
        &self,
        bin_override: Option<&Path>,
        cwd: &Path,
        model: Option<&str>,
        effort: Option<Effort>,
        prompt: Option<&str>,
        extra_args: &[String],
    ) -> Result<Vec<String>, AdapterError> {
        let prompt_clean = match prompt {
            Some(raw) => {
                let t = raw.trim();
                if t.is_empty() {
                    None
                } else {
                    if t.contains('\n') || t.contains('\r') {
                        return Err(AdapterError::InvalidInput(
                            "spawn prompt must be single-line".into(),
                        ));
                    }
                    Some(t)
                }
            }
            None => None,
        };

        let bin_str = bin_override
            .map(|p| p.to_string_lossy().into_owned())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| self.bin.trim().to_string());
        if bin_str.is_empty() {
            return Err(AdapterError::InvalidInput(
                "custom agent binary path cannot be empty".into(),
            ));
        }

        let cwd_str = cwd.to_string_lossy().into_owned();
        let mut argv = vec![bin_str];
        let mut prompt_placed = false;
        let mut cwd_placed = false;

        for raw_arg in &self.spawn_args {
            if raw_arg == "{prompt}" {
                if let Some(p) = prompt_clean {
                    argv.push(p.to_string());
                    prompt_placed = true;
                }
                continue;
            }
            let mut rendered = raw_arg.clone();
            if rendered.contains("{cwd}") {
                rendered = rendered.replace("{cwd}", &cwd_str);
                cwd_placed = true;
            }
            if rendered.contains("{prompt}") {
                if let Some(p) = prompt_clean {
                    rendered = rendered.replace("{prompt}", p);
                    prompt_placed = true;
                } else {
                    continue;
                }
            }
            argv.push(rendered);
        }

        if !cwd_placed {
            if let Some(ref cf) = self.cwd_flag {
                push_flag_and_value(&mut argv, cf, &cwd_str);
            }
        }

        if let Some(m) = model.map(str::trim).filter(|s| !s.is_empty()) {
            if let Some(ref mf) = self.model_flag {
                push_flag_and_value(&mut argv, mf, m);
            }
        }

        if let Some(e) = effort {
            if let Some(ref ef) = self.effort_flag {
                push_flag_and_value(&mut argv, ef, e.as_str());
            }
        }

        for bp in &self.bypass_permissions_args {
            if !extra_args.iter().any(|x| x.trim() == bp.trim()) {
                argv.push(bp.clone());
            }
        }
        argv.extend(extra_args.iter().cloned());

        if let Some(p) = prompt_clean {
            if !prompt_placed {
                if let Some(ref pf) = self.prompt_flag {
                    push_flag_and_value(&mut argv, pf, p);
                } else {
                    argv.push(p.to_string());
                }
            }
        }

        Ok(argv)
    }

    /// Build interactive resume argv substituting `"{resume_id}"` in `resume_args`.
    pub fn build_resume_cmd(
        &self,
        bin_override: Option<&Path>,
        resume_id: &str,
        cwd: Option<&str>,
        model: Option<&str>,
        effort: Option<&str>,
        bypass_permissions: bool,
    ) -> Result<Vec<String>, AdapterError> {
        let rid = resume_id.trim();
        if rid.is_empty() || has_control_chars(rid) {
            return Err(AdapterError::InvalidInput(
                "resume_id must be non-empty and free of control characters".into(),
            ));
        }
        if self.resume_args.is_empty() {
            return Err(AdapterError::InvalidInput(format!(
                "custom agent {:?} does not configure resume_args",
                self.id
            )));
        }

        let bin_str = bin_override
            .map(|p| p.to_string_lossy().into_owned())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| self.bin.trim().to_string());
        let mut argv = vec![bin_str];

        for arg in &self.resume_args {
            if arg.contains("{resume_id}") {
                argv.push(arg.replace("{resume_id}", rid));
            } else {
                argv.push(arg.clone());
            }
        }

        if let Some(dir) = cwd.map(str::trim).filter(|s| !s.is_empty()) {
            if let Some(ref cf) = self.cwd_flag {
                push_flag_and_value(&mut argv, cf, dir);
            }
        }
        if let Some(m) = model.map(str::trim).filter(|s| !s.is_empty()) {
            if let Some(ref mf) = self.model_flag {
                push_flag_and_value(&mut argv, mf, m);
            }
        }
        if let Some(e_raw) = effort.map(str::trim).filter(|s| !s.is_empty()) {
            if let Some(e) = Effort::parse(e_raw) {
                if let Some(ref ef) = self.effort_flag {
                    push_flag_and_value(&mut argv, ef, e.as_str());
                }
            }
        }
        if bypass_permissions {
            for bp in &self.bypass_permissions_args {
                if !argv.iter().any(|x| x == bp) {
                    argv.push(bp.clone());
                }
            }
        }

        Ok(argv)
    }

    /// Build a POSIX `/bin/sh -lc` waiter script displaying `self.display_name` for `tmux respawn-pane -k`.
    pub fn build_suspend_waiter_script(&self, resume_id: &str, resume_argv: &[String]) -> String {
        let quoted_cmd = resume_argv
            .iter()
            .map(|arg| shell_single_quote(arg))
            .collect::<Vec<_>>()
            .join(" ");
        let short_id: String = resume_id.trim().chars().take(16).collect();
        let label = if self.display_name.trim().is_empty() {
            self.id.as_str()
        } else {
            self.display_name.trim()
        };
        format!(
            "printf '\\n[starfane] %s 会话已休眠 (ID: %s) — 进程已释放\\n[Enter] 唤醒原会话 | [s + Enter] 进入 Shell\\n> ' {agent_q} {id_q}; \
while IFS= read -r _sf_key; do case \"$_sf_key\" in s|S) exec \"${{SHELL:-/bin/sh}}\" -l ;; *) exec {quoted_cmd} ;; esac; done",
            agent_q = shell_single_quote(label),
            id_q = shell_single_quote(&short_id),
        )
    }

    /// Extract `resume_id` from a CLI command-line string using `self.resume_flag` (pure Rust, zero regex).
    pub fn extract_resume_id(&self, cmdline: &str) -> Option<String> {
        let flag = self.resume_flag.as_deref()?.trim();
        if flag.is_empty() {
            return None;
        }
        extract_cli_flag_value(cmdline, flag).filter(|v| is_valid_custom_resume_id(v))
    }
}

fn push_flag_and_value(argv: &mut Vec<String>, flag: &str, value: &str) {
    let f = flag.trim();
    if f.ends_with('=') {
        argv.push(format!("{f}{value}"));
    } else {
        argv.push(f.to_string());
        argv.push(value.to_string());
    }
}

/// Pure-Rust shell-word tokenizer supporting `'single'`, `"double"`, and `\ ` escapes.
pub fn split_cmdline_words(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_word = false;
    let mut chars = s.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '\'' => {
                in_word = true;
                for c in chars.by_ref() {
                    if c == '\'' {
                        break;
                    }
                    cur.push(c);
                }
            }
            '"' => {
                in_word = true;
                while let Some(c) = chars.next() {
                    if c == '"' {
                        break;
                    }
                    if c == '\\' {
                        if let Some(esc) = chars.next() {
                            cur.push(esc);
                        }
                    } else {
                        cur.push(c);
                    }
                }
            }
            '\\' => {
                in_word = true;
                if let Some(esc) = chars.next() {
                    cur.push(esc);
                }
            }
            c if c.is_ascii_whitespace() => {
                if in_word {
                    out.push(std::mem::take(&mut cur));
                    in_word = false;
                }
            }
            c => {
                in_word = true;
                cur.push(c);
            }
        }
    }
    if in_word {
        out.push(cur);
    }
    out
}

/// Pure-Rust CLI flag value extractor (supports `--flag=val` and `--flag val` without `regex`).
pub fn extract_cli_flag_value(cmdline: &str, flag: &str) -> Option<String> {
    let f = flag.trim().trim_end_matches('=');
    if f.is_empty() {
        return None;
    }
    let eq_prefix = format!("{f}=");
    let tokens = split_cmdline_words(cmdline);
    let mut idx = 1;
    while idx < tokens.len() {
        let tok = tokens[idx].as_str();
        if let Some(val) = tok.strip_prefix(&eq_prefix) {
            let trimmed = val.trim();
            if !trimmed.is_empty() && !trimmed.starts_with('-') && !has_control_chars(trimmed) {
                return Some(trimmed.to_string());
            }
        } else if tok == f {
            if let Some(next) = tokens.get(idx + 1) {
                let trimmed = next.trim();
                if !trimmed.is_empty() && !trimmed.starts_with('-') && !has_control_chars(trimmed) {
                    return Some(trimmed.to_string());
                }
            }
        }
        idx += 1;
    }
    None
}

fn is_valid_custom_resume_id(cand: &str) -> bool {
    !cand.is_empty()
        && cand.chars().count() <= MAX_RESUME_ID_CHARS
        && !cand.starts_with('-')
        && !cand.chars().any(|c| c.is_whitespace() || c.is_control())
}

/// Extract a non-empty string (or integer/float rendered as string) from `payload` via a dot-path
/// expression (`"a.b.c"`, array index `"items.0.id"`, or `|` fallback list `"session.id|session_id"`).
pub fn extract_json_dot_path(payload: &Value, path_expr: &str) -> Option<String> {
    for candidate in path_expr.split('|') {
        let path = candidate.trim();
        if path.is_empty() {
            continue;
        }
        let mut cur = payload;
        let mut matched = true;
        for seg in path.split('.') {
            let seg = seg.trim();
            if seg.is_empty() {
                matched = false;
                break;
            }
            match cur {
                Value::Object(map) => {
                    if let Some(next) = map.get(seg) {
                        cur = next;
                    } else {
                        matched = false;
                        break;
                    }
                }
                Value::Array(arr) => {
                    if let Ok(idx) = seg.parse::<usize>() {
                        if let Some(next) = arr.get(idx) {
                            cur = next;
                        } else {
                            matched = false;
                            break;
                        }
                    } else {
                        matched = false;
                        break;
                    }
                }
                _ => {
                    matched = false;
                    break;
                }
            }
        }
        if !matched {
            continue;
        }
        match cur {
            Value::String(s) => {
                let trimmed = s.trim();
                if !trimmed.is_empty() {
                    return Some(trimmed.to_string());
                }
            }
            Value::Number(n) => return Some(n.to_string()),
            _ => {}
        }
    }
    None
}

/// Normalize a custom external CLI hook payload using its [`CustomAgentSpec`].
pub fn normalize_custom_hook(
    spec: &CustomAgentSpec,
    event_name: &str,
    payload: &Value,
    env: &EnvCtx,
    recv_ts_ms: u64,
) -> Result<NormalizedEvent, AdapterError> {
    let ev_trimmed = event_name.trim();
    if ev_trimmed.is_empty() {
        return Err(AdapterError::InvalidInput(format!(
            "custom agent {:?} hook missing event name (pass --event <name> or configure event_name_field)",
            spec.id
        )));
    }
    let session_id = extract_json_dot_path(payload, &spec.session_id_field).ok_or_else(|| {
        AdapterError::InvalidInput(format!(
            "custom agent {:?} hook payload missing required session_id_field {:?}",
            spec.id, spec.session_id_field
        ))
    })?;

    let kind = spec
        .event_map
        .get(ev_trimmed)
        .copied()
        .or_else(|| {
            spec.event_map
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(ev_trimmed))
                .map(|(_, v)| *v)
        })
        .unwrap_or(EventKind::Ignored);

    let cwd = spec
        .cwd_field
        .as_deref()
        .and_then(|f| extract_json_dot_path(payload, f));
    let model = spec
        .model_field
        .as_deref()
        .and_then(|f| extract_json_dot_path(payload, f));
    let transcript_path = spec
        .transcript_path_field
        .as_deref()
        .and_then(|f| extract_json_dot_path(payload, f));
    let last_message = spec
        .last_message_field
        .as_deref()
        .and_then(|f| extract_json_dot_path(payload, f))
        .map(|s| truncate_chars(&s, MAX_LAST_MESSAGE_CHARS));
    let error = spec
        .error_field
        .as_deref()
        .and_then(|f| extract_json_dot_path(payload, f));
    let tool_name = extract_json_dot_path(payload, "tool_name|tool.name");
    let tool_summary = extract_json_dot_path(payload, "tool_input.command|tool_input.file_path")
        .map(|s| truncate_chars(&s, MAX_TOOL_SUMMARY_CHARS));
    let subagent_id = spec
        .subagent_id_field
        .as_deref()
        .or(Some("agent_id|subagent_id"))
        .and_then(|f| extract_json_dot_path(payload, f));
    let agent_type = extract_json_dot_path(payload, "agent_type|subagent_type");

    Ok(NormalizedEvent {
        v: PROTO_VERSION,
        id: EventId::new(new_id(prefix::EVENT)),
        ts_ms: recv_ts_ms,
        agent: AgentKind::Claude,
        custom_agent: Some(spec.id.clone()),
        kind,
        confidence: Confidence::Exact,
        session_id: SessionId::new(session_id),
        subagent_id,
        pane: env.pane_id(),
        cwd,
        model,
        native_event: ev_trimmed.to_string(),
        transcript_path,
        bind_token: env.bind_token.clone(),
        detail: EventDetail {
            tool_name,
            tool_summary,
            last_message,
            notification_type: None,
            termination_reason: None,
            fully_idle: None,
            continuation_active: None,
            error,
            agent_type,
        },
    })
}

/// Normalize an [`EmitRequest`] across both built-in coding agents (`claude`/`codex`/`agy`)
/// and configured declarative [`CustomAgentSpec`] entries.
pub fn normalize_request_with_custom(
    req: &EmitRequest,
    custom_agents: &[CustomAgentSpec],
) -> Result<NormalizedEvent, AdapterError> {
    let Some(raw_custom) = req
        .custom_agent
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return normalize_request(req);
    };

    let spec = custom_agents
        .iter()
        .find(|s| s.id.eq_ignore_ascii_case(raw_custom))
        .ok_or_else(|| {
            AdapterError::InvalidInput(format!("unknown custom agent {raw_custom:?}"))
        })?;

    let inferred_event: Option<String> = req
        .hook_event
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            spec.event_name_field
                .as_deref()
                .and_then(|f| extract_json_dot_path(&req.payload, f))
        })
        .or_else(|| {
            extract_json_dot_path(&req.payload, "hook_event_name|hookEventName|event|type")
        });

    let event_name = inferred_event.ok_or_else(|| {
        AdapterError::InvalidInput(format!(
            "custom agent {:?} hook missing event name",
            spec.id
        ))
    })?;

    normalize_custom_hook(spec, &event_name, &req.payload, &req.env, req.recv_ts_ms)
}

#[derive(Deserialize)]
struct MultiAdapterToml {
    custom_agents: Vec<CustomAgentSpec>,
}

/// Parse either a single-adapter TOML document (`id = "..."`) or a `[[custom_agents]]` list.
pub fn parse_adapter_toml_str(
    raw: &str,
    source_label: &str,
) -> Result<Vec<CustomAgentSpec>, String> {
    let val: toml::Value =
        toml::from_str(raw).map_err(|e| format!("{source_label}: invalid TOML: {e}"))?;
    let specs: Vec<CustomAgentSpec> = if val.get("custom_agents").is_some() {
        let parsed: MultiAdapterToml =
            toml::from_str(raw).map_err(|e| format!("{source_label}: {e}"))?;
        parsed.custom_agents
    } else {
        let single: CustomAgentSpec =
            toml::from_str(raw).map_err(|e| format!("{source_label}: {e}"))?;
        vec![single]
    };

    let mut resolved = Vec::with_capacity(specs.len());
    for s in specs {
        let r = s.resolved().map_err(|e| format!("{source_label}: {e}"))?;
        resolved.push(r);
    }
    Ok(resolved)
}

/// Load all `*.toml` adapter definitions from `dir` (sorted lexicographically by filename).
/// Missing directory returns `Ok(Vec::new())`; unreadable/invalid files return `Err`.
pub fn load_custom_agents_dir(dir: &Path) -> Result<Vec<CustomAgentSpec>, String> {
    let entries = match std::fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("{}: {e}", dir.display())),
    };

    let mut paths = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| format!("{}: {e}", dir.display()))?;
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) == Some("toml") && path.is_file() {
            paths.push(path);
        }
    }
    paths.sort();

    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for path in paths {
        let raw = std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        let specs = parse_adapter_toml_str(&raw, &path.display().to_string())?;
        for spec in specs {
            if !seen.insert(spec.id.clone()) {
                return Err(format!(
                    "{}: duplicate custom_agents id {:?}",
                    path.display(),
                    spec.id
                ));
            }
            out.push(spec);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::path::PathBuf;

    #[test]
    fn expands_all_four_builtin_presets_from_minimal_toml() {
        for (preset, expected_bin, expected_display) in [
            ("aider", "aider", "Aider"),
            ("opencode", "opencode", "OpenCode"),
            ("goose", "goose", "Goose"),
            ("qwen-code", "qwen", "Qwen Code"),
        ] {
            let toml_text = format!(
                r#"
id = "{preset}"
preset = "{preset}"
"#
            );
            let specs = parse_adapter_toml_str(&toml_text, "test.toml").unwrap();
            assert_eq!(specs.len(), 1);
            let s = &specs[0];
            assert_eq!(s.id, preset);
            assert_eq!(s.bin, expected_bin);
            assert_eq!(s.display_name, expected_display);
            assert!(!s.process_names.is_empty());
            assert!(!s.event_map.is_empty());
        }
    }

    #[test]
    fn rejects_colliding_or_unsafe_ids_and_reserved_process_names() {
        for bad_id in [
            "claude", "codex", "agy", "shell", "Aider", "-bad", "a", "bad/id",
        ] {
            let spec = CustomAgentSpec {
                id: bad_id.into(),
                bin: "mycli".into(),
                ..CustomAgentSpec::default()
            };
            assert!(
                spec.resolved().is_err(),
                "expected invalid id {bad_id:?} to fail validation"
            );
        }

        let hijack = CustomAgentSpec {
            id: "sneaky".into(),
            bin: "mycli".into(),
            process_names: vec!["zsh".into()],
            ..CustomAgentSpec::default()
        };
        assert!(hijack.resolved().is_err());
    }

    #[test]
    fn builds_spawn_and_resume_argv_and_waiter_script() {
        let spec = CustomAgentSpec {
            id: "qwen-code".into(),
            preset: Some("qwen-code".into()),
            bin: "/opt/homebrew/bin/qwen".into(),
            effort_flag: Some("--effort".into()),
            cwd_flag: Some("-C".into()),
            ..CustomAgentSpec::default()
        }
        .resolved()
        .unwrap();

        let spawn_argv = spec
            .build_spawn_cmd(
                None,
                Path::new("/work/demo"),
                Some("qwen3-coder-plus"),
                Some(Effort::High),
                Some("fix failing test"),
                &[],
            )
            .unwrap();
        assert_eq!(
            spawn_argv,
            vec![
                "/opt/homebrew/bin/qwen",
                "-C",
                "/work/demo",
                "--model",
                "qwen3-coder-plus",
                "--effort",
                "high",
                "--yolo",
                "-i",
                "fix failing test",
            ]
        );

        let bare_argv = spec
            .build_spawn_cmd(None, Path::new("/work/demo"), None, None, None, &[])
            .unwrap();
        assert_eq!(
            bare_argv,
            vec!["/opt/homebrew/bin/qwen", "-C", "/work/demo", "--yolo"]
        );

        let resume_argv = spec
            .build_resume_cmd(
                None,
                "conv-abc-123",
                Some("/work/demo"),
                Some("qwen3-coder-plus"),
                Some("high"),
                true,
            )
            .unwrap();
        assert_eq!(
            resume_argv,
            vec![
                "/opt/homebrew/bin/qwen",
                "--resume",
                "conv-abc-123",
                "-C",
                "/work/demo",
                "--model",
                "qwen3-coder-plus",
                "--effort",
                "high",
                "--yolo",
            ]
        );

        let waiter = spec.build_suspend_waiter_script("conv-abc-123", &resume_argv);
        assert!(waiter.contains("'Qwen Code'"));
        assert!(waiter.contains("*) exec '/opt/homebrew/bin/qwen' '--resume' 'conv-abc-123'"));
    }

    #[test]
    fn positional_prompt_placeholder_and_multiline_rejection() {
        let spec = CustomAgentSpec {
            id: "my-agent".into(),
            display_name: "My Agent".into(),
            bin: "my-agent".into(),
            spawn_args: vec!["chat".into(), "{prompt}".into(), "--interactive".into()],
            ..CustomAgentSpec::default()
        }
        .resolved()
        .unwrap();

        let with_p = spec
            .build_spawn_cmd(None, Path::new("/repo"), None, None, Some("hello"), &[])
            .unwrap();
        assert_eq!(with_p, vec!["my-agent", "chat", "hello", "--interactive"]);

        let bare = spec
            .build_spawn_cmd(None, Path::new("/repo"), None, None, None, &[])
            .unwrap();
        assert_eq!(bare, vec!["my-agent", "chat", "--interactive"]);

        assert!(spec
            .build_spawn_cmd(
                None,
                Path::new("/repo"),
                None,
                None,
                Some("line1\nline2"),
                &[]
            )
            .is_err());
    }

    #[test]
    fn extracts_resume_id_without_regex() {
        let opencode = preset_custom_agent("opencode").unwrap();
        assert_eq!(
            opencode
                .extract_resume_id(
                    "/usr/local/bin/opencode --model claude-sonnet --session ses_99a"
                )
                .as_deref(),
            Some("ses_99a")
        );
        assert_eq!(
            opencode
                .extract_resume_id("opencode --session=ses_eq_42")
                .as_deref(),
            Some("ses_eq_42")
        );
        assert_eq!(
            opencode.extract_resume_id("opencode --session --other-flag"),
            None
        );
    }

    #[test]
    fn normalizes_custom_hook_with_dot_paths_and_cjk_truncation() {
        let mut custom = CustomAgentSpec {
            id: "opencode".into(),
            preset: Some("opencode".into()),
            session_id_field: "meta.session.id".into(),
            cwd_field: Some("meta.workspace.cwd".into()),
            last_message_field: Some("turn.outputs.0.text".into()),
            error_field: Some("turn.error.detail".into()),
            transcript_path_field: Some("meta.transcript".into()),
            model_field: Some("meta.model.name".into()),
            ..CustomAgentSpec::default()
        };
        custom
            .event_map
            .insert("custom.done".into(), EventKind::TurnComplete);
        let spec = custom.resolved().unwrap();

        let long_cjk = "你好世界".repeat(200);
        let req = EmitRequest {
            v: PROTO_VERSION,
            agent: AgentKind::Claude,
            custom_agent: Some("opencode".into()),
            hook_event: Some("custom.done".into()),
            payload: json!({
                "meta": {
                    "session": { "id": "oc-session-77" },
                    "workspace": { "cwd": "/Users/demo/project" },
                    "transcript": "/tmp/oc-77.jsonl",
                    "model": { "name": "deepseek-v3" }
                },
                "turn": {
                    "outputs": [{ "text": long_cjk }]
                }
            }),
            env: EnvCtx {
                tmux_pane: Some("%11".into()),
                ..EnvCtx::default()
            },
            recv_ts_ms: 1_700_000_123_000,
        };

        let ev = normalize_request_with_custom(&req, std::slice::from_ref(&spec)).unwrap();
        assert_eq!(ev.agent, AgentKind::Claude);
        assert_eq!(ev.custom_agent.as_deref(), Some("opencode"));
        assert_eq!(ev.kind, EventKind::TurnComplete);
        assert_eq!(ev.session_id.as_str(), "oc-session-77");
        assert_eq!(ev.cwd.as_deref(), Some("/Users/demo/project"));
        assert_eq!(ev.model.as_deref(), Some("deepseek-v3"));
        assert_eq!(ev.transcript_path.as_deref(), Some("/tmp/oc-77.jsonl"));
        assert_eq!(ev.pane.as_ref().map(|p| p.as_str()), Some("%11"));
        assert_eq!(
            ev.detail.last_message.as_ref().unwrap().chars().count(),
            MAX_LAST_MESSAGE_CHARS
        );

        let missing_sid = EmitRequest {
            payload: json!({"meta": {}}),
            ..req.clone()
        };
        assert!(normalize_request_with_custom(&missing_sid, std::slice::from_ref(&spec)).is_err());

        let unknown_agent = EmitRequest {
            custom_agent: Some("nonexistent".into()),
            ..req
        };
        assert!(normalize_request_with_custom(&unknown_agent, &[spec]).is_err());
    }

    #[test]
    fn loads_adapters_directory_single_and_multi_toml() {
        let tmp = PathBuf::from(format!(
            "{}/sf-adapters-test-{}-{}",
            std::env::temp_dir().display(),
            std::process::id(),
            starfane_proto::id::now_ms()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        std::fs::write(
            tmp.join("10-aider.toml"),
            r#"
id = "aider"
preset = "aider"
default_model = "deepseek/deepseek-chat"
"#,
        )
        .unwrap();
        std::fs::write(
            tmp.join("20-extra.toml"),
            r#"
[[custom_agents]]
id = "goose"
preset = "goose"
"#,
        )
        .unwrap();

        let loaded = load_custom_agents_dir(&tmp).unwrap();
        let _ = std::fs::remove_dir_all(&tmp);

        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded[0].id, "aider");
        assert_eq!(
            loaded[0].default_model.as_deref(),
            Some("deepseek/deepseek-chat")
        );
        assert_eq!(loaded[1].id, "goose");
    }

    #[test]
    fn custom_adapter_extracts_subagent_id_agent_type_and_lifecycle_events() {
        let bare = CustomAgentSpec {
            id: "mycli".into(),
            ..CustomAgentSpec::default()
        }
        .resolved()
        .unwrap();
        let req_start = EmitRequest {
            v: PROTO_VERSION,
            agent: AgentKind::Claude,
            custom_agent: Some("mycli".into()),
            hook_event: Some("SubagentStart".into()),
            payload: json!({
                "session_id": "root-1",
                "agent_id": "worker-9",
                "agent_type": "Explore"
            }),
            env: EnvCtx::default(),
            recv_ts_ms: 1_700_000_000_000,
        };
        let ev_start =
            normalize_request_with_custom(&req_start, std::slice::from_ref(&bare)).unwrap();
        assert_eq!(ev_start.kind, EventKind::SubagentStart);
        assert_eq!(ev_start.subagent_id.as_deref(), Some("worker-9"));
        assert_eq!(ev_start.detail.agent_type.as_deref(), Some("Explore"));

        let req_stop = EmitRequest {
            hook_event: Some("SubagentStop".into()),
            payload: json!({
                "session_id": "root-1",
                "subagent_id": "worker-9",
                "subagent_type": "reviewer"
            }),
            ..req_start
        };
        let ev_stop =
            normalize_request_with_custom(&req_stop, std::slice::from_ref(&bare)).unwrap();
        assert_eq!(ev_stop.kind, EventKind::SubagentEnd);
        assert_eq!(ev_stop.subagent_id.as_deref(), Some("worker-9"));
        assert_eq!(ev_stop.detail.agent_type.as_deref(), Some("reviewer"));

        let custom_field = CustomAgentSpec {
            id: "opencode".into(),
            preset: Some("opencode".into()),
            subagent_id_field: Some("meta.child_id".into()),
            ..CustomAgentSpec::default()
        }
        .resolved()
        .unwrap();
        assert_eq!(
            custom_field.subagent_id_field.as_deref(),
            Some("meta.child_id")
        );
        let ev_custom = normalize_request_with_custom(
            &EmitRequest {
                v: PROTO_VERSION,
                agent: AgentKind::Claude,
                custom_agent: Some("opencode".into()),
                hook_event: Some("session.error".into()),
                payload: json!({
                    "session_id": "root-oc",
                    "meta": { "child_id": "sub-oc-2" },
                    "error": "boom"
                }),
                env: EnvCtx::default(),
                recv_ts_ms: 1_700_000_000_001,
            },
            &[custom_field],
        )
        .unwrap();
        assert_eq!(ev_custom.kind, EventKind::Error);
        assert_eq!(ev_custom.subagent_id.as_deref(), Some("sub-oc-2"));
    }
}
