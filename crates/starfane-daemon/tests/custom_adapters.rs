//! End-to-end integration tests for Declarative External CLI Adapters (`[[custom_agents]]`).

use serde_json::json;
use starfane_adapters::CustomAgentSpec;
use starfane_daemon::{Core, DaemonConfig, StarfaneConfig};
use starfane_proto::{
    id, AgentKind, EmitRequest, EnvCtx, HostId, SessionId, SessionState, PROTO_VERSION,
};

#[tokio::test]
async fn custom_agent_state_ingest_and_host_policy_flow() {
    let dir = std::env::temp_dir().join(format!("sf-custom-e2e-{}", id::new_id("T")));
    std::fs::create_dir_all(&dir).unwrap();

    let mut cfg = StarfaneConfig::default();
    cfg.paths.tmux = "/usr/bin/false".into();
    cfg.zellij.enabled = false;
    cfg.custom_agents = vec![
        CustomAgentSpec {
            id: "opencode".into(),
            preset: Some("opencode".into()),
            default_model: Some("anthropic/claude-sonnet-4".into()),
            allowed_hosts: vec!["local".into()],
            ..CustomAgentSpec::default()
        }
        .resolved()
        .unwrap(),
        CustomAgentSpec {
            id: "aider".into(),
            preset: Some("aider".into()),
            ..CustomAgentSpec::default()
        }
        .resolved()
        .unwrap(),
    ];
    cfg.validate().unwrap();

    let core = Core::new(&DaemonConfig {
        socket: dir.join("starfaned.sock"),
        state_dir: dir.join("state"),
        web_dir: None,
        config: cfg,
        foreground: true,
    })
    .unwrap();

    // 1. `/api/state` exposes `custom_agents` cleanly.
    let state_val = core.state_json().await;
    let custom_arr = state_val["custom_agents"]
        .as_array()
        .expect("custom_agents array in state_json");
    assert_eq!(custom_arr.len(), 2);
    assert_eq!(custom_arr[0]["id"], "opencode");
    assert_eq!(custom_arr[0]["display_name"], "OpenCode");
    assert_eq!(custom_arr[1]["id"], "aider");

    // 2. Hook ingest via `normalize_request_with_custom` creates/updates a custom-agent SessionRecord.
    core.ingest(EmitRequest {
        v: PROTO_VERSION,
        agent: AgentKind::Claude,
        custom_agent: Some("opencode".into()),
        hook_event: Some("session.busy".into()),
        payload: json!({
            "properties": {
                "sessionID": "ses-opencode-101",
                "cwd": dir.to_string_lossy(),
                "model": "anthropic/claude-sonnet-4"
            }
        }),
        env: EnvCtx {
            tmux_pane: Some("%42".into()),
            tmux: Some("/tmp/tmux,1,0".into()),
            ..EnvCtx::default()
        },
        recv_ts_ms: 1_700_000_001_000,
    })
    .await;

    let snap1 = core.snapshot();
    let s1 = snap1
        .sessions
        .iter()
        .find(|s| s.session_id == SessionId::new("ses-opencode-101"))
        .expect("expected ses-opencode-101 in snapshot");
    assert_eq!(s1.custom_agent.as_deref(), Some("opencode"));
    assert_eq!(s1.effective_agent_id(), "opencode");
    assert_eq!(s1.state, SessionState::Working);
    assert_eq!(s1.model.as_deref(), Some("anthropic/claude-sonnet-4"));

    core.ingest(EmitRequest {
        v: PROTO_VERSION,
        agent: AgentKind::Claude,
        custom_agent: Some("opencode".into()),
        hook_event: Some("session.idle".into()),
        payload: json!({
            "properties": {
                "sessionID": "ses-opencode-101",
                "message": "Refactoring complete and all tests pass."
            }
        }),
        env: EnvCtx {
            tmux_pane: Some("%42".into()),
            tmux: Some("/tmp/tmux,1,0".into()),
            ..EnvCtx::default()
        },
        recv_ts_ms: 1_700_000_005_000,
    })
    .await;

    let snap2 = core.snapshot();
    let s2 = snap2
        .sessions
        .iter()
        .find(|s| s.session_id == SessionId::new("ses-opencode-101"))
        .unwrap();
    assert_eq!(s2.state, SessionState::Idle);
    assert_eq!(
        s2.last_message.as_deref(),
        Some("Refactoring complete and all tests pass.")
    );

    // 3. Disallowed host and unknown custom agent are rejected cleanly on spawn.
    let err_host = core
        .spawn_custom_session_with_create_dir(
            "opencode",
            Some(HostId::new("remote-gpu")),
            None,
            None,
            None,
            None,
            None,
            None,
            false,
        )
        .await
        .unwrap_err();
    assert!(err_host.message.contains("allowed_hosts"));

    let err_unknown = core
        .spawn_custom_session_with_create_dir(
            "missing-cli",
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            false,
        )
        .await
        .unwrap_err();
    assert!(err_unknown.message.contains("unknown custom agent"));

    let _ = std::fs::remove_dir_all(&dir);
}
