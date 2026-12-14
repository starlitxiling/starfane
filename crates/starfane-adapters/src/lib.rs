//! Agent adapters for `claude`, `codex`, and `agy` (contracts §3).
//!
//! Provides hook normalization, non-invasive hook/MCP install & uninstall planning,
//! read-only doctor checks, and strictly interactive L4 spawn command construction.

pub mod custom;
pub mod doctor;
pub mod error;
pub mod install;
pub mod normalize;
pub mod spawn;
pub mod trust;

pub use custom::{
    default_custom_event_map, extract_cli_flag_value, extract_json_dot_path,
    load_custom_agents_dir, normalize_custom_hook, normalize_request_with_custom,
    parse_adapter_toml_str, preset_custom_agent, split_cmdline_words, CustomAgentSpec,
    CUSTOM_AGENT_PRESETS,
};
pub use doctor::{
    codex_doctor_checks, doctor_checks, resolve_agent_bin, resolve_configured_agent_bin, DoctorEnv,
    DoctorFinding, Level,
};
pub use error::AdapterError;
pub use install::{
    apply_plan, hook_config_path, install_plan, instructions_path, uninstall_plan, FileChange,
    InstallOptions, InstallPlan, Scope,
};
pub use normalize::{normalize_hook, normalize_request};
pub use spawn::{
    agy_orchestrator_display_label, build_agy_orchestrator_settings_json, build_l4_spawn_cmd,
    build_resume_cmd, build_tmux_suspend_waiter_script, default_bypass_permission_flag,
    ensure_bypass_permission_arg, format_agy_effort_display, format_agy_model_display_label,
    is_fixed_effort_agy_model, normalize_agy_model_id_for_cli, normalize_codex_approval_policy,
    normalize_codex_sandbox_mode, normalize_codex_service_tier, normalize_dsh_permission_mode,
    push_agy_orchestrator_settings_arg, push_codex_launch_options_args,
    push_codex_service_tier_arg, push_dsh_permission_mode_arg, resolve_agy_model_id,
    shell_single_quote, ResumeRequest, SpawnRequest, DEFAULT_DSH_PERMISSION_MODE,
};
pub use trust::{
    agy_trust_settings_json, codex_mcp_env_vars_override_from_toml, codex_trust_override_arg,
    ensure_ancestor_trust_args, ensure_ancestor_trust_args_remote, ensure_codex_mcp_env_vars_arg,
    evaluate_agy_trust, evaluate_agy_trust_from_json, evaluate_agy_trust_remote,
    evaluate_claude_trust, evaluate_claude_trust_from_json, evaluate_codex_trust,
    evaluate_codex_trust_from_toml, evaluate_codex_trust_remote, FolderTrustDecision,
    CODEX_MCP_ENV_VARS,
};

/// Supported agent names (kept for M0 compatibility).
pub const SUPPORTED_AGENTS: [&str; 3] = ["claude", "codex", "agy"];
