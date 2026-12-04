//! Install -> uninstall byte-for-byte roundtrip and doctor tests in isolated temp HOME (contracts §3.1 & §10).

use serde_json::json;
use starfane_adapters::{
    apply_plan, doctor_checks, hook_config_path, install_plan, instructions_path, uninstall_plan,
    DoctorEnv, InstallOptions, Level, Scope,
};
use starfane_proto::{id::now_ms, AgentKind};
use std::fs;
use std::path::PathBuf;

fn temp_home(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "starfane-adapters-rt-{label}-{}-{}",
        std::process::id(),
        now_ms()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn pretty(v: &serde_json::Value) -> String {
    format!("{}\n", serde_json::to_string_pretty(v).unwrap())
}

#[test]
fn claude_install_uninstall_roundtrip_is_byte_identical() {
    let home = temp_home("claude");
    let backups = home.join("backups");
    let starfane_bin = PathBuf::from("/usr/local/bin/starfane");

    let settings_path = hook_config_path(AgentKind::Claude, &home, &Scope::User);
    fs::create_dir_all(settings_path.parent().unwrap()).unwrap();
    let claude_md_path = instructions_path(AgentKind::Claude, &home, &Scope::User).unwrap();
    let original_claude_md = "# User Rules\n\nKeep everything concise.\n";
    fs::write(&claude_md_path, original_claude_md).unwrap();

    // Realistic existing user config with PostToolUse fix-after-edit hook.
    let original = pretty(&json!({
        "env": { "DISABLE_AUTOUPDATER": "1" },
        "hooks": {
            "PostToolUse": [
                {
                    "hooks": [
                        {
                            "command": "bash $HOME/.claude/hooks/fix-after-edit.sh # @claude-code-global:fix-after-edit",
                            "timeout": 30,
                            "type": "command"
                        }
                    ],
                    "matcher": "Edit|MultiEdit|Write"
                }
            ]
        },
        "model": "fable"
    }));
    fs::write(&settings_path, &original).unwrap();

    let opts = InstallOptions {
        scope: Scope::User,
        dry_run: false,
        starfane_bin: starfane_bin.clone(),
        agy_permission_heuristic: false,
        register_mcp: false,
    };

    let plan = install_plan(AgentKind::Claude, &home, &opts).unwrap();
    assert_eq!(plan.file_changes.len(), 2);
    let backup_dir = apply_plan(&plan, &backups).unwrap();
    assert!(backup_dir.exists());
    let installed_md = fs::read_to_string(&claude_md_path).unwrap();
    assert!(installed_md.starts_with(original_claude_md));
    assert!(installed_md.contains("<!-- starfane:collab:begin -->"));

    // Idempotent second install yields zero file changes.
    let plan2 = install_plan(AgentKind::Claude, &home, &opts).unwrap();
    assert!(plan2.file_changes.is_empty(), "install must be idempotent");

    // Existing PostToolUse must still be intact alongside newly installed Stop hook.
    let installed_val: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&settings_path).unwrap()).unwrap();
    assert!(installed_val["hooks"]["PostToolUse"].is_array());
    assert!(installed_val["hooks"]["Stop"].is_array());
    assert!(installed_val["hooks"]["PermissionRequest"].is_array());

    // Uninstall (skip executing real `claude mcp remove` CLI in unit test).
    let mut uplan = uninstall_plan(AgentKind::Claude, &home, &Scope::User, &starfane_bin).unwrap();
    assert_eq!(uplan.commands.len(), 1);
    assert_eq!(uplan.commands[0][0], "claude");
    uplan.commands.clear();
    apply_plan(&uplan, &backups).unwrap();

    let after_uninstall = fs::read_to_string(&settings_path).unwrap();
    assert_eq!(
        after_uninstall, original,
        "Claude settings.json must match original byte-for-byte after install -> uninstall"
    );
    assert_eq!(
        fs::read_to_string(&claude_md_path).unwrap(),
        original_claude_md,
        "CLAUDE.md must match original byte-for-byte after install -> uninstall"
    );

    let _ = fs::remove_dir_all(&home);
}

#[test]
fn codex_install_uninstall_preserves_notify_and_existing_hooks_byte_for_byte() {
    let home = temp_home("codex");
    let backups = home.join("backups");
    let starfane_bin = PathBuf::from("/usr/local/bin/starfane");

    let codex_dir = home.join(".codex");
    fs::create_dir_all(&codex_dir).unwrap();

    let config_toml_path = codex_dir.join("config.toml");
    let original_toml = r#"model = "gpt-6.2-sol"
notify = [
    "/Users/demo/.codex/computer-use/SkyComputerUseClient",
    "turn-ended",
]

[hooks.state."/tmp/existing:post_tool_use:0:0"]
trusted_hash = "sha256:deadbeef"
"#;
    fs::write(&config_toml_path, original_toml).unwrap();

    let hooks_path = hook_config_path(AgentKind::Codex, &home, &Scope::User);
    let original_hooks = pretty(&json!({
        "hooks": {
            "PostToolUse": [
                {
                    "hooks": [
                        {
                            "command": "bash '/Users/demo/.codex/hooks/fix-after-edit.sh'",
                            "timeout": 30,
                            "type": "command"
                        }
                    ],
                    "matcher": "Edit|MultiEdit|Write"
                }
            ]
        }
    }));
    fs::write(&hooks_path, &original_hooks).unwrap();

    let opts = InstallOptions {
        scope: Scope::User,
        dry_run: false,
        starfane_bin: starfane_bin.clone(),
        agy_permission_heuristic: false,
        register_mcp: false,
    };

    let plan = install_plan(AgentKind::Codex, &home, &opts).unwrap();
    assert!(
        !plan.notes.is_empty(),
        "Codex plan must include trust-hash note"
    );
    assert_eq!(plan.file_changes.len(), 2);
    assert_eq!(plan.file_changes[0].path, hooks_path);
    let codex_agents_md = instructions_path(AgentKind::Codex, &home, &Scope::User).unwrap();
    assert_eq!(plan.file_changes[1].path, codex_agents_md);
    apply_plan(&plan, &backups).unwrap();

    // Verify config.toml is untouched byte-for-byte!
    assert_eq!(
        fs::read_to_string(&config_toml_path).unwrap(),
        original_toml
    );

    // Doctor must detect Codex notify coexistence and warn on untrusted new hooks.
    let findings = doctor_checks(&DoctorEnv {
        home: home.clone(),
        path_var: String::new(),
        starfane_bin: starfane_bin.clone(),
    });
    assert!(findings
        .iter()
        .any(|f| f.id == "codex.notify" && f.level == Level::Ok));
    assert!(findings
        .iter()
        .any(|f| f.id == "codex.hook_trust" && f.level == Level::Warn));

    // Uninstall and assert hooks.json matches byte-for-byte.
    let mut uplan = uninstall_plan(AgentKind::Codex, &home, &Scope::User, &starfane_bin).unwrap();
    uplan.commands.clear();
    apply_plan(&uplan, &backups).unwrap();

    assert_eq!(fs::read_to_string(&hooks_path).unwrap(), original_hooks);
    assert_eq!(
        fs::read_to_string(&config_toml_path).unwrap(),
        original_toml
    );
    let codex_agents_md = instructions_path(AgentKind::Codex, &home, &Scope::User).unwrap();
    assert!(
        !codex_agents_md.exists(),
        "uninstall must remove newly created Codex AGENTS.md"
    );

    let _ = fs::remove_dir_all(&home);
}

#[test]
fn agy_install_uninstall_removes_created_file_and_preserves_existing_groups() {
    let home = temp_home("agy");
    let backups = home.join("backups");
    let starfane_bin = PathBuf::from("/usr/local/bin/starfane");

    // Case 1: hooks.json did not exist -> install creates it, uninstall deletes it cleanly.
    let hooks_path = hook_config_path(AgentKind::Agy, &home, &Scope::User);
    assert!(!hooks_path.exists());

    let opts = InstallOptions {
        scope: Scope::User,
        dry_run: false,
        starfane_bin: starfane_bin.clone(),
        agy_permission_heuristic: true,
        register_mcp: false,
    };

    let plan = install_plan(AgentKind::Agy, &home, &opts).unwrap();
    apply_plan(&plan, &backups).unwrap();
    assert!(hooks_path.exists());

    let val: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&hooks_path).unwrap()).unwrap();
    assert!(val["starfane"]["SessionStart"].is_array());
    assert!(val["starfane"]["PreInvocation"].is_array());
    assert!(val["starfane"]["Stop"].is_array());
    assert!(val["starfane"]["PreToolUse"].is_array());
    assert!(val["starfane"]["PostToolUse"].is_array());

    let mut uplan = uninstall_plan(AgentKind::Agy, &home, &Scope::User, &starfane_bin).unwrap();
    uplan.commands.clear();
    apply_plan(&uplan, &backups).unwrap();
    assert!(
        !hooks_path.exists(),
        "uninstall must delete agy hooks.json when only starfane group existed"
    );

    // Case 2: hooks.json already has a user hook group -> byte-for-byte preserved.
    fs::create_dir_all(hooks_path.parent().unwrap()).unwrap();
    let original = pretty(&json!({
        "user-lint": {
            "PostToolUse": [
                {
                    "hooks": [
                        {
                            "command": "./lint.sh",
                            "type": "command"
                        }
                    ],
                    "matcher": "edit_file"
                }
            ]
        }
    }));
    fs::write(&hooks_path, &original).unwrap();

    let plan2 = install_plan(AgentKind::Agy, &home, &opts).unwrap();
    apply_plan(&plan2, &backups).unwrap();

    let mut uplan2 = uninstall_plan(AgentKind::Agy, &home, &Scope::User, &starfane_bin).unwrap();
    uplan2.commands.clear();
    apply_plan(&uplan2, &backups).unwrap();

    assert_eq!(fs::read_to_string(&hooks_path).unwrap(), original);
    assert!(
        !instructions_path(AgentKind::Agy, &home, &Scope::User)
            .unwrap()
            .exists(),
        "uninstall must delete newly created AGY AGENTS.md"
    );

    let _ = fs::remove_dir_all(&home);
}

#[test]
fn claude_install_replaces_stale_binary_path_hooks_without_duplication() {
    let home = temp_home("claude-stale");
    let backups = home.join("backups");
    let new_bin = PathBuf::from("/Users/demo/.local/bin/starfane");
    let settings_path = hook_config_path(AgentKind::Claude, &home, &Scope::User);
    fs::create_dir_all(settings_path.parent().unwrap()).unwrap();

    fs::write(
        &settings_path,
        pretty(&json!({
            "hooks": {
                "Stop": [
                    {
                        "hooks": [{
                            "command": "/old/target/release/starfane emit --agent claude --event Stop",
                            "timeout": 5,
                            "type": "command"
                        }]
                    }
                ]
            }
        })),
    )
    .unwrap();

    let opts = InstallOptions {
        scope: Scope::User,
        dry_run: false,
        starfane_bin: new_bin,
        agy_permission_heuristic: false,
        register_mcp: false,
    };
    let plan = install_plan(AgentKind::Claude, &home, &opts).unwrap();
    apply_plan(&plan, &backups).unwrap();

    let saved: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&settings_path).unwrap()).unwrap();
    let stops = saved["hooks"]["Stop"].as_array().unwrap();
    assert_eq!(
        stops.len(),
        1,
        "stale starfane Stop hook must be replaced, not duplicated"
    );
    let cmd = stops[0]["hooks"][0]["command"].as_str().unwrap();
    assert!(cmd.starts_with("/Users/demo/.local/bin/starfane emit --agent claude --event Stop"));

    let _ = fs::remove_dir_all(&home);
}
