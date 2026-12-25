//! Gate / resolution / focus matrix tests (pure) + a sandboxed real-tmux integration test.
//!
//! The integration test (`sandbox_*`) is `#[ignore]`d per contracts §10; run it with
//! `cargo test -p starfane-tmux -- --ignored`. It uses its own `tmux -L starfane-test-gate-<pid>`
//! server (never the user's) and kills it on drop.

use starfane_proto::{AgentKind, GateCheck, PaneId, PaneResolution, SessionState, StageKind};
use starfane_tmux::{
    adaptive_paste_settle_ms, check_injection_gate, check_injection_gate_with_screen,
    detect_auth_login_prompt, detect_blocking_startup_prompt, detect_codex_update_prompt,
    detect_folder_trust_prompt, detect_interactive_permission_prompt,
    detect_interactive_question_prompt, is_bare_slash_command,
    is_heuristic_interactive_prompt_reason, is_paste_stuck_in_prompt, is_user_watching,
    parse_client_line, parse_clients, parse_pane_line, parse_panes, pid_ancestors, resolve_pane,
    validate_pointer_text, ClientInfo, GateConfig, PaneHint, PaneInfo, PaneStatus, SpawnWindow,
    Tmux, TmuxError, FIELD_SEP,
};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

static TEST_INSTANCE_SEQ: AtomicU64 = AtomicU64::new(1);

const NOW: u64 = 1_000_000;

fn pane(id: &str) -> PaneInfo {
    PaneInfo {
        pane_id: PaneId::new(id),
        session_name: "work".into(),
        window_id: "@1".into(),
        window_index: 0,
        pane_index: 0,
        pane_pid: 4242,
        current_command: "claude".into(),
        current_path: "/repo".into(),
        pane_active: true,
        window_active: true,
        session_attached: 1,
        in_mode: false,
        dead: false,
        synchronized: false,
        alternate_on: false,
        cursor_x: 2,
        cursor_y: 10,
        window_name: "code".into(),
        session_group: String::new(),
        history_size: 0,
        pane_height: 24,
    }
}

fn client(session: &str, activity: u64) -> ClientInfo {
    ClientInfo {
        tty: "/dev/ttys001".into(),
        session_name: session.into(),
        activity_s: activity,
        flags: "attached,focused".into(),
        session_group: String::new(),
        window_id: String::new(),
    }
}

fn gate(
    p: &PaneInfo,
    clients: &[ClientInfo],
    state: SessionState,
    agent: AgentKind,
    line: &str,
) -> starfane_proto::GateReport {
    check_injection_gate(p, clients, state, agent, line, &GateConfig::default(), NOW)
}

fn ok_gate(p: &PaneInfo) -> starfane_proto::GateReport {
    gate(p, &[], SessionState::Idle, AgentKind::Claude, "> ")
}

// ---------------------------------------------------------------- gate: individual checks

#[test]
fn gate_all_pass() {
    let r = ok_gate(&pane("%1"));
    assert!(r.passed, "{r:?}");
    assert_eq!(r.checks.len(), 6);
    assert!(r.checks.iter().all(|(_, ok)| *ok));
    assert!(r.detail.is_none());
    let order: Vec<GateCheck> = r.checks.iter().map(|(c, _)| *c).collect();
    assert_eq!(
        order,
        vec![
            GateCheck::PaneAlive,
            GateCheck::NotInMode,
            GateCheck::NotSynchronized,
            GateCheck::AgentIdle,
            GateCheck::UserInactive,
            GateCheck::InputEmpty
        ]
    );
}

#[test]
fn gate_never_reports_ack() {
    let r = ok_gate(&pane("%1"));
    assert!(!r.checks.iter().any(|(c, _)| *c == GateCheck::Ack));
}

#[test]
fn gate_pane_dead() {
    let mut p = pane("%1");
    p.dead = true;
    let r = ok_gate(&p);
    assert!(!r.passed);
    assert_eq!(r.failed_checks(), vec![GateCheck::PaneAlive]);
}

#[test]
fn gate_pane_in_mode() {
    let mut p = pane("%1");
    p.in_mode = true;
    assert_eq!(ok_gate(&p).failed_checks(), vec![GateCheck::NotInMode]);
}

#[test]
fn gate_pane_synchronized() {
    let mut p = pane("%1");
    p.synchronized = true;
    assert_eq!(
        ok_gate(&p).failed_checks(),
        vec![GateCheck::NotSynchronized]
    );
}

#[test]
fn gate_only_idle_state_passes() {
    let p = pane("%1");
    let states = [
        (SessionState::Unknown, false),
        (SessionState::Starting, false),
        (SessionState::Working, false),
        (SessionState::Idle, true),
        (SessionState::NeedsPermission, false),
        (SessionState::NeedsInput, false),
        (SessionState::Error, false),
        (SessionState::Suspended, false),
        (SessionState::Ended, false),
    ];
    for (st, expect) in states {
        let r = gate(&p, &[], st, AgentKind::Claude, "> ");
        assert_eq!(r.passed, expect, "state {st:?}");
        if !expect {
            assert_eq!(r.failed_checks(), vec![GateCheck::AgentIdle], "{st:?}");
            assert!(r.detail.as_deref().unwrap().contains("not Idle"));
        }
    }
}

#[test]
fn gate_user_activity_threshold_is_strict() {
    let p = pane("%1");
    // default user_inactive_secs = 15: need quiet > 15s.
    for (age, expect) in [
        (0, false),
        (1, false),
        (14, false),
        (15, false),
        (16, true),
        (3600, true),
    ] {
        let r = gate(
            &p,
            &[client("work", NOW - age)],
            SessionState::Idle,
            AgentKind::Claude,
            "> ",
        );
        assert_eq!(r.passed, expect, "age {age}s");
        if !expect {
            assert_eq!(r.failed_checks(), vec![GateCheck::UserInactive]);
        }
    }
}

#[test]
fn gate_user_activity_future_timestamp_counts_as_active() {
    let r = gate(
        &pane("%1"),
        &[client("work", NOW + 500)],
        SessionState::Idle,
        AgentKind::Claude,
        "> ",
    );
    assert_eq!(r.failed_checks(), vec![GateCheck::UserInactive]);
}

#[test]
fn gate_user_activity_uses_newest_client_of_same_session_only() {
    let p = pane("%1");
    // Stale client + fresh client in the same session: the fresh one wins → blocked.
    let r = gate(
        &p,
        &[client("work", NOW - 9999), client("work", NOW - 2)],
        SessionState::Idle,
        AgentKind::Claude,
        "> ",
    );
    assert_eq!(r.failed_checks(), vec![GateCheck::UserInactive]);
    // Busy client attached to a *different* session must not block this pane.
    let r = gate(
        &p,
        &[client("other", NOW - 1), client("work", NOW - 300)],
        SessionState::Idle,
        AgentKind::Claude,
        "> ",
    );
    assert!(r.passed, "{r:?}");
}

#[test]
fn gate_custom_user_inactive_secs() {
    let cfg = GateConfig {
        user_inactive_secs: 60,
        ..GateConfig::default()
    };
    let r = check_injection_gate(
        &pane("%1"),
        &[client("work", NOW - 30)],
        SessionState::Idle,
        AgentKind::Claude,
        "> ",
        &cfg,
        NOW,
    );
    assert_eq!(r.failed_checks(), vec![GateCheck::UserInactive]);
}

#[test]
fn gate_input_empty_matrix() {
    let p = pane("%1");
    let cases: &[(AgentKind, &str, bool)] = &[
        // claude
        (AgentKind::Claude, "> ", true),
        (AgentKind::Claude, ">", true), // capture-pane trims trailing blanks
        (AgentKind::Claude, ">    ", true),
        (AgentKind::Claude, "❯\u{a0}", true),
        (AgentKind::Claude, "❯ ", true),
        (AgentKind::Claude, "❯", true),
        (AgentKind::Claude, "│ >                    │", true),
        (AgentKind::Claude, "│ > ", true),
        (AgentKind::Claude, "> fix the bug", false),
        (AgentKind::Claude, "❯ fix the bug", false),
        (AgentKind::Claude, "│ > half typed │", false),
        (AgentKind::Claude, "$ ls", false),
        (AgentKind::Claude, "", false),   // cannot tell → fail closed
        (AgentKind::Claude, "› ", false), // codex prompt is not claude's
        // codex
        (AgentKind::Codex, "› ", true),
        (AgentKind::Codex, "›", true),
        (AgentKind::Codex, "› Ask Codex to do anything", true),
        (AgentKind::Codex, "› draft", false),
        (AgentKind::Codex, "> ", false),
        // agy
        (AgentKind::Agy, "> ", true),
        (AgentKind::Agy, ">", true),
        (AgentKind::Agy, "> /sw", false),
        (
            AgentKind::Agy,
            "Do you trust the contents of this project?",
            false,
        ),
    ];
    for (agent, line, expect) in cases {
        let r = gate(&p, &[], SessionState::Idle, *agent, line);
        assert_eq!(r.passed, *expect, "{agent:?} {line:?}");
        if !expect {
            assert_eq!(r.failed_checks(), vec![GateCheck::InputEmpty], "{line:?}");
        }
    }
    // If cursor_x > 4 on Codex placeholder text, user actually typed it as a draft.
    let mut moved = pane("%1");
    moved.cursor_x = 15;
    let r_typed = gate(
        &moved,
        &[],
        SessionState::Idle,
        AgentKind::Codex,
        "› Ask Codex to do anything",
    );
    assert!(!r_typed.passed);
    assert_eq!(r_typed.failed_checks(), vec![GateCheck::InputEmpty]);
}

#[test]
fn gate_draft_vs_unrecognised_detail() {
    let p = pane("%1");
    let d = gate(&p, &[], SessionState::Idle, AgentKind::Claude, "> hi");
    assert!(d.detail.unwrap().contains("draft"));
    let u = gate(&p, &[], SessionState::Idle, AgentKind::Claude, "~/repo $");
    assert!(u.detail.unwrap().contains("not a recognised idle prompt"));
}

#[test]
fn gate_blocks_folder_trust_prompts_for_codex_claude_and_agy() {
    let p = pane("%1");
    let cfg = GateConfig::default();

    let codex_screen = "\
  Folder access
  /Users/wujie/Work/workflow

  Trust this folder? Codex can read, edit, and run files here, subject to your permission
  settings. Folder settings can run code automatically, even without a model request. Continue
  only if you trust these files. Your trust decision will be saved.

› 1. Trust and continue
  2. Back to Agent Command Center

  enter continue · esc back
";
    assert_eq!(
        detect_folder_trust_prompt(AgentKind::Codex, codex_screen),
        Some("codex waiting for folder trust approval")
    );
    // Even if cursor sits on a blank row below the Codex trust menu, screen check catches it!
    let r_codex = check_injection_gate_with_screen(
        &p,
        &[],
        SessionState::Idle,
        AgentKind::Codex,
        "",
        Some(codex_screen),
        &cfg,
        NOW,
    );
    assert!(!r_codex.passed);
    assert_eq!(r_codex.failed_checks(), vec![GateCheck::InputEmpty]);
    assert!(r_codex
        .detail
        .as_deref()
        .unwrap()
        .contains("codex waiting for folder trust approval"));

    // Single-line cursor on Codex trust option or older prompt text also fails with trust reason.
    for line in [
        "› 1. Trust and continue",
        "Trust this folder?",
        "Do you trust the contents of this directory?",
        "Folder access",
    ] {
        let r = gate(&p, &[], SessionState::Idle, AgentKind::Codex, line);
        assert!(!r.passed, "{line:?}");
        assert_eq!(r.failed_checks(), vec![GateCheck::InputEmpty], "{line:?}");
        assert!(
            r.detail
                .as_deref()
                .unwrap()
                .contains("codex waiting for folder trust approval"),
            "{line:?}: {:?}",
            r.detail
        );
    }

    let claude_screen = "\
────────────────────────────────────────────────────────────────────────────
 Accessing workspace:
 /Users/wujie/Work/new_repo
 Quick safety check: Is this a project you created or one you trust?
 Claude Code'll be able to read, edit, and execute files here.
 Security guide
 ❯ No, exit
   Yes, I trust this folder
 Enter to confirm · Esc to cancel
";
    assert_eq!(
        detect_folder_trust_prompt(AgentKind::Claude, claude_screen),
        Some("claude waiting for folder trust approval")
    );
    let r_claude = check_injection_gate_with_screen(
        &p,
        &[],
        SessionState::Idle,
        AgentKind::Claude,
        "❯ No, exit",
        Some(claude_screen),
        &cfg,
        NOW,
    );
    assert!(!r_claude.passed);
    assert_eq!(r_claude.failed_checks(), vec![GateCheck::InputEmpty]);
    assert!(r_claude
        .detail
        .as_deref()
        .unwrap()
        .contains("claude waiting for folder trust approval"));

    for line in [
        "Do you trust the files in this folder?",
        "Quick safety check: Is this a project you created or one you trust?",
        "❯ Yes, I trust this folder",
    ] {
        let r = gate(&p, &[], SessionState::Idle, AgentKind::Claude, line);
        assert!(!r.passed, "{line:?}");
        assert!(r
            .detail
            .as_deref()
            .unwrap()
            .contains("claude waiting for folder trust approval"));
    }

    let agy_screen = "\
Accessing workspace:
/private/tmp/untrusted
Do you trust the contents of this project?
Antigravity CLI requires permission to read, edit, and execute files here.
> Yes, I trust this folder
  No, exit
  ↑/↓ Navigate · enter Confirm
                                                        Gemini 4 Neon · xhigh
";
    assert_eq!(
        detect_folder_trust_prompt(AgentKind::Agy, agy_screen),
        Some("agy waiting for folder trust approval")
    );
    let r_agy = check_injection_gate_with_screen(
        &p,
        &[],
        SessionState::Idle,
        AgentKind::Agy,
        "Gemini 4 Neon · xhigh",
        Some(agy_screen),
        &cfg,
        NOW,
    );
    assert!(!r_agy.passed);
    assert_eq!(r_agy.failed_checks(), vec![GateCheck::InputEmpty]);
    assert!(r_agy
        .detail
        .as_deref()
        .unwrap()
        .contains("agy waiting for folder trust approval"));

    // False-positive guard: normal chat output discussing trust prompts alongside active chat chrome
    // MUST NOT be misclassified as a trust dialog!
    let normal_codex_chat = "\
• Fixed detection of `Folder access` / `Trust this folder?` / `Trust and continue`.

› Ask Codex to do anything

  GPT-6.2-Sol xhigh · ~/Work/workflow
  ← for agents · ? for shortcuts
";
    assert_eq!(
        detect_folder_trust_prompt(AgentKind::Codex, normal_codex_chat),
        None
    );
    let r_normal = check_injection_gate_with_screen(
        &p,
        &[],
        SessionState::Idle,
        AgentKind::Codex,
        "› Ask Codex to do anything",
        Some(normal_codex_chat),
        &cfg,
        NOW,
    );
    assert!(r_normal.passed, "{r_normal:?}");

    let normal_agy_chat = "\
Implemented trust detection for 'Do you trust the contents of this project?' and 'Yes, I trust this folder'.
────────────────────────────────────────
> 
────────────────────────────────────────
? for shortcuts    auto · Gemini 4 Neon · xhigh
";
    assert_eq!(
        detect_folder_trust_prompt(AgentKind::Agy, normal_agy_chat),
        None
    );
}

#[test]
fn gate_blocks_claude_project_mcp_server_confirmation_prompt() {
    let p = pane("%31");
    let cfg = GateConfig::default();

    // Exact live `%31` (`openkernel-claude`) capture including previous session footer in scrollback above!
    let claude_mcp_screen = "\
────────────────────────────────────────────────────────────────────────────────
❯ 
────────────────────────────────────────────────────────────────────────────────
  ⏵⏵ bypass permissions on (shift+tab to cycle) · ← for agents · ? for shortcuts
❯ claude --allow-dangerously-skip-permissions

────────────────────────────────────────────────────────────────────────────────
  New MCP server found in this project: ida-pro

  MCP servers may execute code or access system resources. All tool calls require approval. Learn more in the MCP documentation.

    Use this MCP server
    Use this and all future MCP servers in this project
  ❯ Continue without using this MCP server

  Enter to confirm · Esc to cancel
";
    assert_eq!(
        detect_folder_trust_prompt(AgentKind::Claude, claude_mcp_screen),
        Some("claude waiting for mcp server approval")
    );
    assert_eq!(
        detect_blocking_startup_prompt(AgentKind::Claude, claude_mcp_screen),
        Some("claude waiting for mcp server approval")
    );
    assert_eq!(
        detect_folder_trust_prompt(AgentKind::Codex, claude_mcp_screen),
        None
    );

    let r = check_injection_gate_with_screen(
        &p,
        &[],
        SessionState::Idle,
        AgentKind::Claude,
        "❯ Continue without using this MCP server",
        Some(claude_mcp_screen),
        &cfg,
        NOW,
    );
    assert!(!r.passed);
    assert_eq!(r.failed_checks(), vec![GateCheck::InputEmpty]);
    assert!(r
        .detail
        .as_deref()
        .unwrap()
        .contains("claude waiting for mcp server approval"));

    // Plural MCP servers variant and single-line cursor checks.
    for line in [
        "❯ Continue without using this MCP server",
        "❯ Use this and all future MCP servers in this project",
        "❯ Use this MCP server",
        "New MCP servers found in this project: ida-pro, playwright",
        "❯ Continue without using these MCP servers",
    ] {
        let r_line = gate(&p, &[], SessionState::Idle, AgentKind::Claude, line);
        assert!(!r_line.passed, "{line:?}");
        assert_eq!(
            r_line.failed_checks(),
            vec![GateCheck::InputEmpty],
            "{line:?}"
        );
        assert!(
            r_line
                .detail
                .as_deref()
                .unwrap()
                .contains("claude waiting for mcp server approval"),
            "{line:?}: {:?}",
            r_line.detail
        );
    }

    // False-positive guard: normal Claude chat discussing MCP server approval alongside live chat chrome.
    let normal_claude_chat = "\
Added detection for 'Continue without using this MCP server' and 'Use this and all future MCP servers in this project'.
────────────────────────────────────────
❯ 
────────────────────────────────────────
  ⏵⏵ bypass permissions on (shift+tab to cycle) · ← for agents
";
    assert_eq!(
        detect_folder_trust_prompt(AgentKind::Claude, normal_claude_chat),
        None
    );
    let r_ok = check_injection_gate_with_screen(
        &p,
        &[],
        SessionState::Idle,
        AgentKind::Claude,
        "❯ ",
        Some(normal_claude_chat),
        &cfg,
        NOW,
    );
    assert!(r_ok.passed, "{r_ok:?}");
}

#[test]
fn gate_blocks_codex_update_available_startup_modal() {
    let p = pane("%1");
    let cfg = GateConfig::default();

    let update_screen = "\
  Update available · 0.167.2 → 0.172.0
  Release notes: https://github.com/openai/codex/releases/latest

› 1. Update now (runs `npm install -g @openai/codex`)
  2. Skip
  3. Skip until next version

  enter continue · esc skip
";
    assert_eq!(
        detect_codex_update_prompt(AgentKind::Codex, update_screen),
        Some("codex waiting on update prompt")
    );
    assert_eq!(
        detect_blocking_startup_prompt(AgentKind::Codex, update_screen),
        Some("codex waiting on update prompt")
    );
    assert_eq!(
        detect_codex_update_prompt(AgentKind::Claude, update_screen),
        None
    );

    // Even when cursor sits on a blank row below the update modal, screen check blocks injection.
    let r = check_injection_gate_with_screen(
        &p,
        &[],
        SessionState::Idle,
        AgentKind::Codex,
        "",
        Some(update_screen),
        &cfg,
        NOW,
    );
    assert!(!r.passed);
    assert_eq!(r.failed_checks(), vec![GateCheck::InputEmpty]);
    assert!(r
        .detail
        .as_deref()
        .unwrap()
        .contains("codex waiting on update prompt"));

    // Single-line cursor on the `› 1. Update now` option is also blocked cleanly.
    for line in [
        "› 1. Update now (runs `npm install -g @openai/codex`)",
        "Update available · 0.167.2 → 0.172.0",
        "enter continue · esc skip",
    ] {
        let r_line = gate(&p, &[], SessionState::Idle, AgentKind::Codex, line);
        assert!(!r_line.passed, "{line:?}");
        assert_eq!(
            r_line.failed_checks(),
            vec![GateCheck::InputEmpty],
            "{line:?}"
        );
        assert!(
            r_line
                .detail
                .as_deref()
                .unwrap()
                .contains("codex waiting on update prompt"),
            "{line:?}: {:?}",
            r_line.detail
        );
    }

    // False-positive guard: normal Codex chat mentioning Update available alongside chat chrome.
    let normal_chat = "\
• Fixed handling of `Update available · 0.167.2 → 0.172.0` and `› 1. Update now`.

› Ask Codex to do anything

  GPT-6.2-Sol xhigh · ~/Work/workflow
  ← for agents · ? for shortcuts
";
    assert_eq!(
        detect_codex_update_prompt(AgentKind::Codex, normal_chat),
        None
    );
    let r_ok = check_injection_gate_with_screen(
        &p,
        &[],
        SessionState::Idle,
        AgentKind::Codex,
        "› Ask Codex to do anything",
        Some(normal_chat),
        &cfg,
        NOW,
    );
    assert!(r_ok.passed, "{r_ok:?}");
}

#[test]
fn gate_agent_without_configured_prompts_fails_closed() {
    let mut cfg = GateConfig::default();
    cfg.idle_prompts.remove(&AgentKind::Codex);
    let r = check_injection_gate(
        &pane("%1"),
        &[],
        SessionState::Idle,
        AgentKind::Codex,
        "› ",
        &cfg,
        NOW,
    );
    assert_eq!(r.failed_checks(), vec![GateCheck::InputEmpty]);
}

#[test]
fn gate_custom_prompt_prefix_is_honoured() {
    let mut cfg = GateConfig::default();
    cfg.idle_prompts
        .insert(AgentKind::Agy, vec!["agy> ".to_string()]);
    let f = |line: &str| {
        check_injection_gate(
            &pane("%1"),
            &[],
            SessionState::Idle,
            AgentKind::Agy,
            line,
            &cfg,
            NOW,
        )
        .passed
    };
    assert!(f("agy> "));
    assert!(f("agy>"));
    assert!(!f("> "));
}

#[test]
fn gate_multiple_failures_are_all_reported() {
    let mut p = pane("%1");
    p.dead = true;
    p.in_mode = true;
    p.synchronized = true;
    let r = gate(
        &p,
        &[client("work", NOW)],
        SessionState::Working,
        AgentKind::Claude,
        "> draft",
    );
    assert!(!r.passed);
    assert_eq!(r.failed_checks().len(), 6);
    assert!(r.detail.is_some());
}

// ---------------------------------------------------------------- gate point 7: slash text

#[test]
fn bare_slash_command_detection() {
    for t in ["/swarm", "/help", "  /boost  ", "/teamwork\t"] {
        assert!(is_bare_slash_command(t), "{t:?}");
    }
    for t in [
        "/swarm starfane: new task T-1, call starfane.read_inbox",
        "starfane: /swarm",
        "starfane: check inbox",
        "/path/to/file is broken",
    ] {
        assert!(!is_bare_slash_command(t), "{t:?}");
    }
}

#[test]
fn pointer_text_validation() {
    let cfg = GateConfig::default();
    assert!(validate_pointer_text(
        "starfane: new task P-1, please call starfane.read_inbox",
        &cfg
    )
    .is_ok());
    assert!(validate_pointer_text("/swarm starfane: task P-1", &cfg).is_ok());
    assert!(
        validate_pointer_text("starfane: 新任务 P-1，请调用 starfane.read_inbox", &cfg).is_ok()
    );

    let bad = [
        "",
        "   ",
        "line1\nline2",
        "line1\rline2",
        "trail\n",
        "esc\x1b[201~injected",
        "nul\0byte",
        "tab\there",
        "/swarm",
        "/boost  ",
    ];
    for t in bad {
        assert!(
            matches!(
                validate_pointer_text(t, &cfg),
                Err(TmuxError::InvalidText(_))
            ),
            "{t:?}"
        );
    }
}

#[test]
fn pointer_text_length_counts_chars_not_bytes() {
    let cfg = GateConfig::default();
    let exact = "字".repeat(cfg.max_pointer_len); // 900 bytes, 300 chars
    assert!(validate_pointer_text(&exact, &cfg).is_ok());
    let over = "字".repeat(cfg.max_pointer_len + 1);
    assert!(matches!(
        validate_pointer_text(&over, &cfg),
        Err(TmuxError::InvalidText(_))
    ));
}

// ---------------------------------------------------------------- is_user_watching

#[test]
fn watching_requires_visibility() {
    let fresh = [client("work", NOW - 1)];
    let base = pane("%1");
    assert!(is_user_watching(&base, &fresh, NOW, 30));

    let mut p = base.clone();
    p.session_attached = 0;
    assert!(!is_user_watching(&p, &fresh, NOW, 30));
    let mut p = base.clone();
    p.window_active = false;
    assert!(!is_user_watching(&p, &fresh, NOW, 30));
    let mut p = base;
    p.pane_active = false;
    assert!(!is_user_watching(&p, &fresh, NOW, 30));
}

#[test]
fn watching_activity_recency_threshold() {
    let p = pane("%1");
    for (age, expect) in [
        (0, true),
        (29, true),
        (30, false),
        (31, false),
        (86_400, false),
    ] {
        assert_eq!(
            is_user_watching(&p, &[client("work", NOW - age)], NOW, 30),
            expect,
            "age {age}"
        );
    }
}

#[test]
fn watching_multi_client_focus_events_off() {
    // focus-events off: tmux still reports every attached client as visible. A stale second
    // client must not make the pane look watched, and a fresh one must.
    let p = pane("%1");
    let stale_only = [client("work", NOW - 4000), client("work", NOW - 9000)];
    assert!(!is_user_watching(&p, &stale_only, NOW, 30));
    let one_fresh = [client("work", NOW - 4000), client("work", NOW - 3)];
    assert!(is_user_watching(&p, &one_fresh, NOW, 30));
    // A fresh client on a different session says nothing about this pane.
    let other_session = [client("other", NOW - 1), client("work", NOW - 4000)];
    assert!(!is_user_watching(&p, &other_session, NOW, 30));
}

#[test]
fn watching_attached_without_client_records_is_conservative() {
    assert!(is_user_watching(&pane("%1"), &[], NOW, 30));
    let mut p = pane("%1");
    p.session_attached = 0;
    assert!(!is_user_watching(&p, &[], NOW, 30));
}

#[test]
fn watching_future_activity_is_recent() {
    assert!(is_user_watching(
        &pane("%1"),
        &[client("work", NOW + 9)],
        NOW,
        30
    ));
}

// ---------------------------------------------------------------- resolve_pane

fn hint(agent: AgentKind) -> PaneHint {
    PaneHint {
        agent,
        env_pane: None,
        pid_chain: vec![],
        cwd: None,
    }
}

fn panes3() -> Vec<PaneInfo> {
    let mut a = pane("%1");
    a.pane_pid = 100;
    a.current_path = "/a".into();
    let mut b = pane("%2");
    b.pane_pid = 200;
    b.current_path = "/b".into();
    b.current_command = "codex".into();
    let mut c = pane("%3");
    c.pane_pid = 300;
    c.current_path = "/c".into();
    c.current_command = "zsh".into();
    vec![a, b, c]
}

#[test]
fn resolve_env_wins_over_everything() {
    let mut h = hint(AgentKind::Claude);
    h.env_pane = Some(PaneId::new("%3"));
    h.pid_chain = vec![999, 200];
    h.cwd = Some("/a".into());
    assert_eq!(
        resolve_pane(&panes3(), &h),
        (Some(PaneId::new("%3")), PaneResolution::Env)
    );
}

#[test]
fn resolve_stale_env_falls_through_to_pid_tree() {
    let mut h = hint(AgentKind::Codex);
    h.env_pane = Some(PaneId::new("%99"));
    h.pid_chain = vec![5555, 200, 1];
    assert_eq!(
        resolve_pane(&panes3(), &h),
        (Some(PaneId::new("%2")), PaneResolution::PidTree)
    );
}

#[test]
fn resolve_pid_chain_nearest_ancestor_wins() {
    let mut h = hint(AgentKind::Claude);
    h.pid_chain = vec![7, 300, 100]; // 300 is nearer than 100
    assert_eq!(
        resolve_pane(&panes3(), &h),
        (Some(PaneId::new("%3")), PaneResolution::PidTree)
    );
}

#[test]
fn resolve_pid_beats_cwd() {
    let mut h = hint(AgentKind::Claude);
    h.pid_chain = vec![300];
    h.cwd = Some("/a".into());
    assert_eq!(resolve_pane(&panes3(), &h).1, PaneResolution::PidTree);
}

#[test]
fn resolve_cwd_unique_same_agent() {
    let mut h = hint(AgentKind::Codex);
    h.cwd = Some("/b/".into()); // trailing slash tolerated
    assert_eq!(
        resolve_pane(&panes3(), &h),
        (Some(PaneId::new("%2")), PaneResolution::CwdMatch)
    );
}

#[test]
fn resolve_cwd_requires_same_agent_class() {
    let mut h = hint(AgentKind::Agy);
    h.cwd = Some("/b".into()); // pane %2 runs codex
    assert_eq!(resolve_pane(&panes3(), &h), (None, PaneResolution::Unknown));
    let mut h = hint(AgentKind::Claude);
    h.cwd = Some("/c".into()); // pane %3 runs zsh
    assert_eq!(resolve_pane(&panes3(), &h), (None, PaneResolution::Unknown));
}

#[test]
fn resolve_cwd_ambiguous_is_unknown() {
    let mut ps = panes3();
    let mut dup = pane("%4");
    dup.current_path = "/a".into();
    ps.push(dup);
    let mut h = hint(AgentKind::Claude);
    h.cwd = Some("/a".into());
    assert_eq!(resolve_pane(&ps, &h), (None, PaneResolution::Unknown));
}

#[test]
fn resolve_cwd_ignores_dead_panes() {
    let mut ps = panes3();
    let mut dead = pane("%4");
    dead.current_path = "/a".into();
    dead.dead = true;
    ps.push(dead);
    let mut h = hint(AgentKind::Claude);
    h.cwd = Some("/a".into());
    assert_eq!(
        resolve_pane(&ps, &h),
        (Some(PaneId::new("%1")), PaneResolution::CwdMatch)
    );
}

#[test]
fn resolve_claude_version_style_command() {
    let mut p = pane("%1");
    p.current_command = "2.1.45".into();
    p.current_path = "/r".into();
    let mut h = hint(AgentKind::Claude);
    h.cwd = Some("/r".into());
    assert_eq!(resolve_pane(&[p.clone()], &h).1, PaneResolution::CwdMatch);
    let mut h = hint(AgentKind::Codex);
    h.cwd = Some("/r".into());
    assert_eq!(resolve_pane(&[p], &h).1, PaneResolution::Unknown);
}

#[test]
fn resolve_nothing_known_and_empty_list() {
    assert_eq!(
        resolve_pane(&panes3(), &hint(AgentKind::Claude)),
        (None, PaneResolution::Unknown)
    );
    let mut h = hint(AgentKind::Claude);
    h.env_pane = Some(PaneId::new("%1"));
    h.pid_chain = vec![100];
    h.cwd = Some("/a".into());
    assert_eq!(resolve_pane(&[], &h), (None, PaneResolution::Unknown));
}

#[test]
fn pid_ancestors_walks_up_from_self() {
    let me = std::process::id();
    let chain = pid_ancestors(me, 16);
    assert_eq!(chain.first(), Some(&me));
    assert!(chain.len() <= 16);
    let mut dedup = chain.clone();
    dedup.sort_unstable();
    dedup.dedup();
    assert_eq!(dedup.len(), chain.len(), "no cycles");
    assert!(!chain.contains(&1) && !chain.contains(&0));
    assert_eq!(pid_ancestors(me, 1), vec![me]);
    assert!(pid_ancestors(me, 0).is_empty());
    assert!(pid_ancestors(1, 8).is_empty());
}

// ---------------------------------------------------------------- parsing

fn pane_line(fields: &[&str]) -> String {
    fields.join(&FIELD_SEP.to_string())
}

const GOOD_PANE: [&str; 18] = [
    "%12",
    "my sess",
    "@3",
    "2",
    "1",
    "4242",
    "node",
    "/Users/me/my repo",
    "1",
    "0",
    "2",
    "0",
    "0",
    "1",
    "1",
    "17",
    "9",
    "workflow",
];

#[test]
fn parse_pane_line_ok() {
    let p = parse_pane_line(&pane_line(&GOOD_PANE)).unwrap();
    assert_eq!(p.pane_id, PaneId::new("%12"));
    assert_eq!(p.session_name, "my sess");
    assert_eq!(p.window_id, "@3");
    assert_eq!((p.window_index, p.pane_index, p.pane_pid), (2, 1, 4242));
    assert_eq!(p.current_command, "node");
    assert_eq!(p.current_path, "/Users/me/my repo");
    assert!(p.pane_active && !p.window_active);
    assert_eq!(p.session_attached, 2);
    assert!(!p.in_mode && !p.dead && p.synchronized && p.alternate_on);
    assert_eq!((p.cursor_x, p.cursor_y), (17, 9));
    assert_eq!(p.window_name, "workflow");
    assert_eq!(p.tmux_label(), "my sess-workflow");
}

#[test]
fn parse_pane_line_rejects_malformed() {
    let mut short = GOOD_PANE.to_vec();
    short.pop();
    let mut bad_id = GOOD_PANE;
    bad_id[0] = "12";
    let mut bad_num = GOOD_PANE;
    bad_num[5] = "abc";
    let mut bad_flag = GOOD_PANE;
    bad_flag[8] = "2";
    for line in [
        pane_line(&short),
        pane_line(&bad_id),
        pane_line(&bad_num),
        pane_line(&bad_flag),
        "garbage".to_string(),
    ] {
        assert!(
            matches!(parse_pane_line(&line), Err(TmuxError::Parse(_))),
            "{line:?}"
        );
    }
}

#[test]
fn parse_panes_skips_blank_lines_and_fails_on_bad_line() {
    let l = pane_line(&GOOD_PANE);
    let out = format!("{l}\n\n{l}\n");
    assert_eq!(parse_panes(&out).unwrap().len(), 2);
    assert!(parse_panes("").unwrap().is_empty());
    assert!(parse_panes(&format!("{l}\nbroken\n")).is_err());
}

#[test]
fn parse_clients_ok_and_bad() {
    let line = pane_line(&[
        "/dev/ttys004",
        "work",
        "1700000123",
        "attached,focused,UTF-8",
    ]);
    let c = parse_client_line(&line).unwrap();
    assert_eq!(c.tty, "/dev/ttys004");
    assert_eq!(c.session_name, "work");
    assert_eq!(c.activity_s, 1_700_000_123);
    assert_eq!(c.flags, "attached,focused,UTF-8");
    assert_eq!(
        parse_clients(&format!("{line}\n{line}\n")).unwrap().len(),
        2
    );
    assert!(parse_clients("").unwrap().is_empty());
    assert!(parse_client_line("a\x1fb").is_err());
    assert!(parse_client_line(&pane_line(&["t", "s", "-5", "f"])).is_err());
}

// ---------------------------------------------------------------- no tmux server / binary

fn unique_socket(tag: &str) -> String {
    let seq = TEST_INSTANCE_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("starfane-test-{tag}-{}-{seq}", std::process::id())
}

#[test]
fn missing_server_is_graceful() {
    let t = Tmux::new(PathBuf::from("tmux"), Some(unique_socket("absent")));
    if !t.available() {
        eprintln!("tmux not installed; skipping");
        return;
    }
    assert!(t.list_panes().unwrap().is_empty());
    assert!(t.list_clients().unwrap().is_empty());
    t.kill_server().unwrap();
}

#[test]
fn missing_binary_is_reported() {
    let t = Tmux::new(PathBuf::from("/nonexistent/tmux-bin"), None);
    assert!(!t.available());
    assert!(matches!(t.list_panes(), Err(TmuxError::Io { .. })));
}

#[test]
fn invalid_requests_are_rejected_before_spawning() {
    let t = Tmux::new(PathBuf::from("/nonexistent/tmux-bin"), None);
    let cfg = GateConfig::default();
    // Validation errors must surface before any process is spawned (bin does not exist).
    assert!(matches!(
        t.inject_pointer(&PaneId::new("%1"), "line1\nline2", &cfg),
        Err(TmuxError::InvalidText(_))
    ));
    assert!(matches!(
        t.inject_pointer(&PaneId::new("bogus"), "starfane: hi", &cfg),
        Err(TmuxError::InvalidRequest(_))
    ));
    let mk = |argv: Vec<&str>, env: Vec<(&str, &str)>, session: Option<&str>| SpawnWindow {
        target_session: session.map(String::from),
        create_session: false,
        window_name: "w".into(),
        cwd: PathBuf::from("/tmp"),
        env: env.into_iter().map(|(a, b)| (a.into(), b.into())).collect(),
        argv: argv.into_iter().map(String::from).collect(),
    };
    for req in [
        mk(vec![], vec![], None),
        mk(vec!["/bin/true"], vec![("BAD KEY", "x")], None),
        mk(vec!["/bin/true"], vec![("1X", "x")], None),
        mk(vec!["/bin/true"], vec![], Some("a:b")),
        mk(vec!["/bin/true"], vec![], Some("")),
    ] {
        assert!(
            matches!(t.spawn_window(&req), Err(TmuxError::InvalidRequest(_))),
            "{req:?}"
        );
    }
    assert!(matches!(
        t.set_status(
            &PaneId::new("x"),
            &PaneStatus {
                state: SessionState::Idle,
                role: None,
                pipeline: None
            }
        ),
        Err(TmuxError::InvalidRequest(_))
    ));
}

// ---------------------------------------------------------------- real tmux sandbox

/// Owns a private tmux server; kills it (and removes the scratch dir) on drop, even on panic.
struct Sandbox {
    tmux: Tmux,
    dir: PathBuf,
}

impl Sandbox {
    fn new() -> Option<Sandbox> {
        let seq = TEST_INSTANCE_SEQ.fetch_add(1, Ordering::Relaxed);
        let socket = format!("starfane-test-gate-{}-{seq}", std::process::id());
        let tmux = Tmux::new(PathBuf::from("tmux"), Some(socket));
        if !tmux.available() {
            return None;
        }
        let dir =
            std::env::temp_dir().join(format!("starfane-tmux-gate-{}-{seq}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create sandbox dir");
        let dir = dir.canonicalize().expect("canonicalize sandbox dir");
        Some(Sandbox { tmux, dir })
    }
    fn file(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        if let Err(e) = self.tmux.kill_server() {
            eprintln!("sandbox kill-server failed: {e}");
        }
        if let Err(e) = std::fs::remove_dir_all(&self.dir) {
            eprintln!("sandbox cleanup failed: {e}");
        }
    }
}

fn wait_for(path: &Path, what: &str) -> Vec<u8> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Ok(bytes) = std::fs::read(path) {
            if !bytes.is_empty() {
                return bytes;
            }
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {what}: {}",
            path.display()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn wait_exists(path: &Path, what: &str) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !path.exists() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn spawn_sh(sb: &Sandbox, name: &str, script: &str, bind: &str) -> PaneId {
    sb.tmux
        .spawn_window(&SpawnWindow {
            target_session: None,
            create_session: true,
            window_name: name.into(),
            cwd: sb.dir.clone(),
            env: vec![("STARFANE_BIND".into(), bind.into())],
            argv: vec!["/bin/sh".into(), "-c".into(), script.into()],
        })
        .expect("spawn_window")
}

#[test]
#[ignore = "needs tmux; run with `cargo test -p starfane-tmux -- --ignored`"]
fn sandbox_spawn_list_inject_status() {
    let Some(sb) = Sandbox::new() else {
        panic!("tmux is required for this ignored test");
    };
    let ready = sb.file("ready_line");
    let got_line = sb.file("got_line");
    let bind_out = sb.file("bind_out");

    // Pane A: cooked tty, prints the line it receives after a paste + Enter.
    let script_a = format!(
        "printf '%s' \"$STARFANE_BIND\" > '{bind}'; : > '{ready}'; IFS= read -r line; printf '%s' \"$line\" > '{got}'; sleep 30",
        bind = bind_out.display(),
        ready = ready.display(),
        got = got_line.display()
    );
    let pane_a = spawn_sh(&sb, "agent-a", &script_a, "B-TESTTOKEN");
    wait_exists(&ready, "pane A ready");

    // STARFANE_BIND reached the child; default detached session "agent-session" was created directly on window 0.
    assert_eq!(wait_for(&bind_out, "STARFANE_BIND"), b"B-TESTTOKEN");
    let panes = sb.tmux.list_panes().expect("list_panes");
    let a = panes
        .iter()
        .find(|p| p.pane_id == pane_a)
        .expect("pane A listed");
    assert_eq!(a.session_name, starfane_tmux::DEFAULT_DETACHED_SESSION);
    assert_eq!(a.window_name, "agent-a");
    assert_eq!(panes.len(), 1, "no stray shell window created: {panes:?}");
    assert!(!a.dead && !a.in_mode && !a.synchronized);
    assert!(a.pane_pid > 1);
    assert_eq!(
        Path::new(&a.current_path).canonicalize().unwrap(),
        sb.dir,
        "cwd is honoured"
    );
    // Detached sandbox: nobody is watching, no clients.
    assert_eq!(a.session_attached, 0);
    assert!(sb.tmux.list_clients().unwrap().is_empty());
    assert!(!is_user_watching(a, &[], 0, 30));

    // PID-tree resolution against the real pane pid.
    let (resolved, via) = resolve_pane(
        &panes,
        &PaneHint {
            agent: AgentKind::Claude,
            env_pane: None,
            pid_chain: vec![999_999, a.pane_pid],
            cwd: None,
        },
    );
    assert_eq!(
        (resolved, via),
        (Some(pane_a.clone()), PaneResolution::PidTree)
    );

    // L2 injection: text must arrive intact as one line, submitted by C-m.
    let cfg = GateConfig::default();
    let text = "starfane: 新任务 P-1，请调用 starfane.read_inbox ($HOME `x` 'q' \"d\")";
    sb.tmux
        .inject_pointer(&pane_a, text, &cfg)
        .expect("inject_pointer");
    assert_eq!(
        String::from_utf8(wait_for(&got_line, "pane A line")).unwrap(),
        text
    );

    // The paste buffer must not leak (paste-buffer -d).
    let bufs = std::process::Command::new("tmux")
        .args([
            "-L",
            sb.tmux.socket_name.as_deref().unwrap(),
            "list-buffers",
        ])
        .output()
        .expect("list-buffers");
    assert!(
        String::from_utf8_lossy(&bufs.stdout).trim().is_empty(),
        "leaked buffers"
    );

    // Pane B: raw mode + bracketed-paste enabled; verify exact bytes: ESC[200~ text ESC[201~ CR.
    let ready_b = sb.file("ready_raw");
    let got_raw = sb.file("got_raw");
    let text_b = "starfane: raw check /swarm P-2";
    let expected_len = 6 + text_b.len() + 6 + 1;
    let script_b = format!(
        "printf '\\033[?2004h'; stty raw -echo; : > '{ready}'; dd bs=1 count={n} of='{got}' 2>/dev/null; sleep 30",
        ready = ready_b.display(),
        n = expected_len,
        got = got_raw.display()
    );
    let pane_b = spawn_sh(&sb, "agent-b", &script_b, "B-RAW");
    wait_exists(&ready_b, "pane B ready");
    std::thread::sleep(Duration::from_millis(200)); // let tmux register mode 2004 + raw tty
    sb.tmux
        .inject_pointer(&pane_b, text_b, &cfg)
        .expect("inject raw");
    let raw = wait_for(&got_raw, "pane B bytes");
    assert_eq!(raw, format!("\x1b[200~{text_b}\x1b[201~\r").into_bytes());

    // Validation failures never touch the pane.
    assert!(matches!(
        sb.tmux.inject_pointer(&pane_b, "/swarm", &cfg),
        Err(TmuxError::InvalidText(_))
    ));

    // Status options set / overwritten / cleared.
    let status = PaneStatus {
        state: SessionState::NeedsPermission,
        role: Some(StageKind::Implement),
        pipeline: Some("P-ABC".into()),
    };
    sb.tmux.set_status(&pane_a, &status).expect("set_status");
    let show = |opt: &str| -> String {
        let o = std::process::Command::new("tmux")
            .args([
                "-L",
                sb.tmux.socket_name.as_deref().unwrap(),
                "show-options",
                "-pqv",
                "-t",
                pane_a.as_str(),
                opt,
            ])
            .output()
            .expect("show-options");
        String::from_utf8_lossy(&o.stdout).trim().to_string()
    };
    assert_eq!(show("@starfane_state"), "needs_permission");
    assert_eq!(show("@agent_state"), "needs_permission");
    assert_eq!(show("@starfane_role"), "implement");
    assert_eq!(show("@starfane_pipeline"), "P-ABC");
    sb.tmux
        .set_status(
            &pane_a,
            &PaneStatus {
                state: SessionState::Idle,
                role: None,
                pipeline: None,
            },
        )
        .unwrap();
    assert_eq!(show("@starfane_state"), "idle");
    assert_eq!(show("@starfane_role"), "");
    sb.tmux.clear_status(&pane_a).unwrap();
    assert_eq!(show("@starfane_state"), "");
    assert_eq!(show("@agent_state"), "");

    // cursor_line reads a real screen line; bell write succeeds on a live pane tty.
    let cur = sb.tmux.cursor_line(&pane_a, 0).expect("cursor_line");
    assert!(!cur.contains('\n'));
    sb.tmux.ring_bell(&pane_a).expect("ring_bell");

    // remain-on-exit failed: a crashing command leaves a dead pane we can still list.
    let crash = spawn_sh(&sb, "crash", "sleep 0.5; exit 3", "B-CRASH");
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let ps = sb.tmux.list_panes().unwrap();
        if ps.iter().any(|p| p.pane_id == crash && p.dead) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "crashed pane did not stay as dead"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    let dead = sb
        .tmux
        .list_panes()
        .unwrap()
        .into_iter()
        .find(|p| p.pane_id == crash)
        .unwrap();
    let r = check_injection_gate(
        &dead,
        &[],
        SessionState::Idle,
        AgentKind::Claude,
        "> ",
        &cfg,
        NOW,
    );
    assert_eq!(r.failed_checks(), vec![GateCheck::PaneAlive]);

    // Explicit, non-existent target session with create_session=false is an error.
    let err = sb.tmux.spawn_window(&SpawnWindow {
        target_session: Some("nope".into()),
        create_session: false,
        window_name: "x".into(),
        cwd: sb.dir.clone(),
        env: vec![],
        argv: vec!["/bin/true".into()],
    });
    assert!(matches!(err, Err(TmuxError::Command { .. })), "{err:?}");

    // Explicit non-existent target session with create_session=true auto-creates the session cleanly.
    let p_custom = sb
        .tmux
        .spawn_window(&SpawnWindow {
            target_session: Some("custom-auto".into()),
            create_session: true,
            window_name: "win-0".into(),
            cwd: sb.dir.clone(),
            env: vec![],
            argv: vec!["/bin/sh".into(), "-c".into(), "sleep 30".into()],
        })
        .unwrap();
    let custom_panes: Vec<_> = sb
        .tmux
        .list_panes()
        .unwrap()
        .into_iter()
        .filter(|p| p.session_name == "custom-auto")
        .collect();
    assert_eq!(custom_panes.len(), 1);
    assert_eq!(custom_panes[0].pane_id, p_custom);
    assert_eq!(custom_panes[0].window_name, "win-0");
    assert_eq!(
        sb.tmux.list_sessions().unwrap(),
        vec![
            starfane_tmux::DEFAULT_DETACHED_SESSION.to_string(),
            "custom-auto".to_string()
        ]
    );

    // Focusing a detached pane selects its window/pane without requiring an attached client.
    let focus_res = sb.tmux.focus_pane(&p_custom).unwrap();
    assert_eq!(focus_res.pane_id, p_custom);
    assert_eq!(focus_res.session_name, "custom-auto");
    assert!(focus_res.switched_client.is_none());

    // Explicit existing session works.
    let p2 = sb
        .tmux
        .spawn_window(&SpawnWindow {
            target_session: Some(starfane_tmux::DEFAULT_DETACHED_SESSION.into()),
            create_session: false,
            window_name: "again".into(),
            cwd: sb.dir.clone(),
            env: vec![],
            argv: vec!["/bin/sh".into(), "-c".into(), "sleep 30".into()],
        })
        .unwrap();
    assert!(sb
        .tmux
        .list_panes()
        .unwrap()
        .iter()
        .any(|p| p.pane_id == p2));

    // Drop kills the server; verify via a second handle after explicit drop.
    let socket = sb.tmux.clone();
    drop(sb);
    assert!(
        socket.list_panes().unwrap().is_empty(),
        "server must be gone after drop"
    );
}

#[test]
#[ignore = "needs tmux; run with `cargo test -p starfane-tmux -- --ignored`"]
fn sandbox_backup_and_restore_layout_idempotently() {
    use starfane_tmux::{
        build_snapshot, load_latest_snapshot, save_snapshot_to_dir, PaneAgentHint, RestoreOptions,
    };
    use std::collections::HashMap;

    let Some(sb) = Sandbox::new() else {
        panic!("tmux is required for this ignored test");
    };
    let dir_a = sb.dir.join("proj-a");
    let dir_b = sb.dir.join("proj-b");
    std::fs::create_dir_all(&dir_a).unwrap();
    std::fs::create_dir_all(&dir_b).unwrap();

    // Session 1 (`work`): window 0 (`main`) with 2 split panes + window 1 (`agent`).
    let p_w0 = sb
        .tmux
        .spawn_window(&SpawnWindow {
            target_session: Some("work".into()),
            create_session: true,
            window_name: "main".into(),
            cwd: dir_a.clone(),
            env: vec![],
            argv: vec!["/bin/sh".into(), "-c".into(), "sleep 30".into()],
        })
        .unwrap();
    let split_out = std::process::Command::new(&sb.tmux.bin)
        .args([
            "-L",
            sb.tmux.socket_name.as_deref().unwrap(),
            "split-window",
            "-h",
            "-d",
            "-P",
            "-F",
            "#{pane_id}",
            "-t",
            p_w0.as_str(),
            "-c",
            &dir_b.to_string_lossy(),
            "--",
            "/bin/sh",
            "-c",
            "sleep 30",
        ])
        .output()
        .unwrap();
    assert!(split_out.status.success(), "{split_out:?}");

    let p_w1 = sb
        .tmux
        .spawn_window(&SpawnWindow {
            target_session: Some("work".into()),
            create_session: false,
            window_name: "agent".into(),
            cwd: dir_b.clone(),
            env: vec![],
            argv: vec!["/bin/sh".into(), "-c".into(), "sleep 30".into()],
        })
        .unwrap();

    // Session 2 (`spot`): single window (`zsh`).
    let _p_spot = sb
        .tmux
        .spawn_window(&SpawnWindow {
            target_session: Some("spot".into()),
            create_session: true,
            window_name: "zsh".into(),
            cwd: sb.dir.clone(),
            env: vec![],
            argv: vec!["/bin/sh".into(), "-c".into(), "sleep 30".into()],
        })
        .unwrap();

    let windows = sb.tmux.list_windows().unwrap();
    let panes = sb.tmux.list_panes().unwrap();
    assert_eq!(windows.len(), 3);
    assert_eq!(panes.len(), 4);

    let mut hints = HashMap::new();
    hints.insert(
        p_w1,
        PaneAgentHint {
            agent: AgentKind::Codex,
            resume_id: Some("11111111-2222-4333-8444-555555555555".into()),
            model: Some("gpt-5".into()),
            ..Default::default()
        },
    );
    let snap = build_snapshot(&windows, &panes, &[], &hints, &[], 123_456);
    let backup_dir = sb.dir.join("tmux-backups");
    let save_out = save_snapshot_to_dir(&backup_dir, &snap, 5, false).unwrap();
    assert!(save_out.saved);

    // Simulate reboot: kill the entire sandbox tmux server.
    sb.tmux.kill_server().unwrap();
    assert!(sb.tmux.list_sessions().unwrap().is_empty());

    let (_, loaded) = load_latest_snapshot(&backup_dir).unwrap().unwrap();
    let opts_dry = RestoreOptions {
        restore_agents: true,
        restore_bypass_permissions: false,
        dry_run: true,
        claude_bin: "claude".into(),
        codex_bin: "echo codex-dry".into(),
        ..Default::default()
    };
    let dry_rep = sb.tmux.restore_snapshot(&loaded, &opts_dry).unwrap();
    assert!(dry_rep.dry_run);
    assert_eq!(dry_rep.restored_sessions, vec!["spot", "work"]);
    assert_eq!(dry_rep.restored_windows, 3);
    assert_eq!(dry_rep.restored_panes, 4);
    assert_eq!(dry_rep.resumed_agents.len(), 1);
    assert!(
        sb.tmux.list_sessions().unwrap().is_empty(),
        "dry_run must not start tmux server"
    );

    // Real restore (without running external codex CLI in sandbox: disable agent resume on first assert,
    // or use a harmless no-op command — wait: test `echo` via `codex_bin = "/bin/echo"`).
    let opts_real = RestoreOptions {
        restore_agents: true,
        restore_bypass_permissions: false,
        dry_run: false,
        claude_bin: "/bin/echo".into(),
        codex_bin: "/bin/echo".into(),
        ..Default::default()
    };
    let rep = sb.tmux.restore_snapshot(&loaded, &opts_real).unwrap();
    assert!(!rep.dry_run);
    assert_eq!(rep.restored_sessions, vec!["spot", "work"]);
    assert!(rep.skipped_sessions.is_empty());
    assert_eq!(rep.restored_windows, 3);
    assert_eq!(rep.restored_panes, 4);
    assert_eq!(rep.resumed_agents.len(), 1);
    assert!(rep.warnings.is_empty(), "warnings: {:?}", rep.warnings);

    let restored_sessions = sb.tmux.list_sessions().unwrap();
    assert_eq!(restored_sessions, vec!["spot", "work"]);
    let restored_windows = sb.tmux.list_windows().unwrap();
    let restored_panes = sb.tmux.list_panes().unwrap();
    assert_eq!(restored_windows.len(), 3);
    assert_eq!(restored_panes.len(), 4);

    // Idempotent second restore skips both existing sessions without duplicating anything.
    let rep2 = sb.tmux.restore_snapshot(&loaded, &opts_real).unwrap();
    assert!(rep2.restored_sessions.is_empty());
    assert_eq!(rep2.skipped_sessions, vec!["spot", "work"]);
    assert_eq!(rep2.restored_windows, 0);
    assert_eq!(rep2.restored_panes, 0);
}

#[test]
fn gate_and_watching_ignore_background_window_and_respect_session_group() {
    // Active client viewing window @1 must NOT block injection into background window @2 of the same session.
    let mut bg = pane("%9");
    bg.window_id = "@2".into();
    bg.window_active = false;
    let mut active_client = client("work", NOW - 1);
    active_client.window_id = "@1".into();

    let r = gate(
        &bg,
        &[active_client.clone()],
        SessionState::Idle,
        AgentKind::Claude,
        "> ",
    );
    assert!(r.passed, "background window should not be blocked: {r:?}");
    assert!(!is_user_watching(&bg, &[active_client], NOW, 30));

    // Client in a grouped sibling session viewing window @2 MUST be detected as watching & active.
    bg.session_group = "grp-work".into();
    let grouped_client = ClientInfo {
        tty: "/dev/ttys009".into(),
        session_name: "work-mirror".into(),
        activity_s: NOW - 2,
        flags: "attached,focused".into(),
        session_group: "grp-work".into(),
        window_id: "@2".into(),
    };
    assert!(is_user_watching(
        &bg,
        std::slice::from_ref(&grouped_client),
        NOW,
        30
    ));
    let r_grp = gate(
        &bg,
        &[grouped_client],
        SessionState::Idle,
        AgentKind::Claude,
        "> ",
    );
    assert_eq!(r_grp.failed_checks(), vec![GateCheck::UserInactive]);
}

#[test]
fn parse_extended_pane_and_client_lines() {
    let mut ext_pane = GOOD_PANE.to_vec();
    ext_pane.extend(["grp-main", "1234", "48"]);
    let p = parse_pane_line(&pane_line(&ext_pane)).unwrap();
    assert_eq!(p.session_group, "grp-main");
    assert_eq!(p.history_size, 1234);
    assert_eq!(p.pane_height, 48);

    let ext_client = pane_line(&[
        "/dev/ttys004",
        "work",
        "1700000123",
        "attached,active-pane",
        "grp-main",
        "@7",
    ]);
    let c = parse_client_line(&ext_client).unwrap();
    assert_eq!(c.session_group, "grp-main");
    assert_eq!(c.window_id, "@7");
}

#[test]
#[ignore = "needs tmux; run with `cargo test -p starfane-tmux -- --ignored`"]
fn sandbox_batch_capture_and_paginated_scrollback() {
    use starfane_tmux::CaptureRequest;
    let Some(sb) = Sandbox::new() else {
        return;
    };
    let p1 = sb
        .tmux
        .spawn_window(&SpawnWindow {
            target_session: Some("scroll".into()),
            create_session: true,
            window_name: "w1".into(),
            cwd: sb.dir.clone(),
            env: Vec::new(),
            argv: vec![
                "/bin/sh".into(),
                "-c".into(),
                "i=1; while [ $i -le 120 ]; do echo LINE_$i; i=$((i+1)); done; sleep 10".into(),
            ],
        })
        .unwrap();
    let p2 = sb
        .tmux
        .spawn_window(&SpawnWindow {
            target_session: Some("scroll".into()),
            create_session: false,
            window_name: "w2".into(),
            cwd: sb.dir.clone(),
            env: Vec::new(),
            argv: vec![
                "/bin/sh".into(),
                "-c".into(),
                "echo PANE_TWO_MARKER; sleep 10".into(),
            ],
        })
        .unwrap();

    // Poll until LINE_120 appears in p1.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(t) = sb.tmux.capture_pane_tail(&p1, 20) {
            if t.contains("LINE_120") {
                break;
            }
        }
        assert!(Instant::now() < deadline, "timed out waiting for LINE_120");
        std::thread::sleep(Duration::from_millis(50));
    }

    // 1. Batched capture captures both panes in one tmux invocation.
    let batch = sb.tmux.capture_panes_tail_batch(&[(&p1, 10), (&p2, 10)]);
    assert!(batch.get(&p1).is_some_and(|t| t.contains("LINE_120")));
    assert!(batch
        .get(&p2)
        .is_some_and(|t| t.contains("PANE_TWO_MARKER")));

    // 2. Tail capture reports has_more + next_before_line, and paging backwards reaches LINE_1 without gaps.
    let tail = sb
        .tmux
        .capture_pane(&p1, &CaptureRequest::tail(40))
        .unwrap();
    assert!(tail.text.contains("LINE_120"));
    assert!(tail.has_more, "expected scrollback history: {tail:?}");
    let cursor = tail.next_before_line.expect("next_before_line");
    let earlier = sb
        .tmux
        .capture_pane(&p1, &CaptureRequest::page_before(cursor, 200))
        .unwrap();
    assert!(earlier.text.contains("LINE_1"), "earlier: {}", earlier.text);
    assert!(!earlier.has_more);
    assert_eq!(earlier.start_line, 0);

    // 3. Full capture (`all = true`) returns from LINE_1 through LINE_120.
    let full = sb.tmux.capture_pane(&p1, &CaptureRequest::full()).unwrap();
    assert!(full.text.contains("LINE_1"));
    assert!(full.text.contains("LINE_120"));
    assert!(!full.has_more);
    assert_eq!(full.start_line, 0);
}

#[test]
fn claude_placeholder_prompt_and_adaptive_settle_and_stuck_detection() {
    // 1. Claude Code 2.1 ghost placeholder hint counts as empty only when cursor sits at prompt start.
    let mut claude_pane = pane("%23");
    claude_pane.cursor_x = 2;
    let r_empty = gate(
        &claude_pane,
        &[],
        SessionState::Idle,
        AgentKind::Claude,
        "❯\u{a0}Try \"fix lint errors\"",
    );
    assert!(
        r_empty.passed,
        "placeholder should count as empty: {r_empty:?}"
    );

    claude_pane.cursor_x = 22;
    let r_typed = gate(
        &claude_pane,
        &[],
        SessionState::Idle,
        AgentKind::Claude,
        "❯\u{a0}Try \"fix lint errors\"",
    );
    assert_eq!(r_typed.failed_checks(), vec![GateCheck::InputEmpty]);

    // 2. Adaptive paste settle scales up for multiline/long payloads while keeping short lines fast.
    assert_eq!(adaptive_paste_settle_ms(0, "a\nb\nc"), 0);
    assert_eq!(adaptive_paste_settle_ms(250, "hello"), 250);
    let multiline = "第一行说明\n第二行说明\n第三行说明\n第四行很长的追问内容";
    let ml_settle = adaptive_paste_settle_ms(250, multiline);
    assert!(
        (400..=900).contains(&ml_settle),
        "unexpected multiline settle: {ml_settle}"
    );
    let huge = format!("{}\n{}", "x".repeat(2000), "y\n".repeat(20));
    assert_eq!(adaptive_paste_settle_ms(250, &huge), 900);
    assert_eq!(adaptive_paste_settle_ms(1200, &huge), 1200);

    // 3. Stuck-in-prompt detection catches unsubmitted text & paste badges without false positives.
    let pre_agy = "前一条助手回复\n────────────────────\n>\n────────────────────\n? for shortcuts";
    let stuck_agy = "前一条助手回复\n────────────────────\n> 当前接 Sharpa 时的两个注意项：需要改成4踏板\n────────────────────\n? for shortcuts";
    assert!(is_paste_stuck_in_prompt(
        AgentKind::Agy,
        pre_agy,
        stuck_agy,
        2,
        "当前接 Sharpa 时的两个注意项：需要改成4踏板"
    ));

    let pre_claude = "assistant reply\n────────────────────\n❯ \n────────────────────";
    let stuck_badge =
        "assistant reply\n────────────────────\n❯ [Pasted text #1 +4 lines]\n────────────────────";
    assert!(is_paste_stuck_in_prompt(
        AgentKind::Claude,
        pre_claude,
        stuck_badge,
        2,
        "line1\nline2\nline3\nline4"
    ));

    // Submitted message scrolled above divider while cursor sits on clean empty prompt -> NOT stuck.
    let submitted_agy = "> 当前接 Sharpa 时的两个注意项：需要改成4踏板\n────────────────────\n>\n────────────────────\n? for shortcuts";
    assert!(!is_paste_stuck_in_prompt(
        AgentKind::Agy,
        pre_agy,
        submitted_agy,
        2,
        "当前接 Sharpa 时的两个注意项：需要改成4踏板"
    ));

    // Active thinking/streaming state below submitted prompt -> NOT stuck.
    let thinking_agy =
        "> 当前接 Sharpa 时的两个注意项：需要改成4踏板\n⠋ Thinking... (esc to interrupt)";
    assert!(!is_paste_stuck_in_prompt(
        AgentKind::Agy,
        pre_agy,
        thinking_agy,
        1,
        "当前接 Sharpa 时的两个注意项：需要改成4踏板"
    ));

    // Shell panes are never flagged for retry-Enter.
    assert!(!is_paste_stuck_in_prompt(
        AgentKind::Shell,
        pre_agy,
        stuck_agy,
        2,
        "当前接 Sharpa 时的两个注意项：需要改成4踏板"
    ));

    // Cooked-mode DSH echoes submitted `❯ <prompt>` above the cursor while thinking/streaming:
    // cursor on a subsequent blank or `[thought]` line must NOT be flagged as stuck.
    let pre_dsh = "[deepseek-harness] session=dd133784 model=deepseek-flash (ready)\n❯ ";
    let submitted_dsh =
        "[deepseek-harness] session=dd133784 model=deepseek-flash (ready)\n❯ [图片: /tmp/a.png]你先看看这个会话\n\n[thought] 正在查看";
    assert!(!is_paste_stuck_in_prompt(
        AgentKind::Dsh,
        pre_dsh,
        submitted_dsh,
        2,
        "[图片: /tmp/a.png]你先看看这个会话"
    ));
    assert!(!is_paste_stuck_in_prompt(
        AgentKind::Dsh,
        pre_dsh,
        submitted_dsh,
        3,
        "[图片: /tmp/a.png]你先看看这个会话"
    ));
    // Reproduces 40-row bottom-scroll case where Enter advances cursor onto trailing blank row
    // `cursor_y >= lines.len()` after trailing newlines are stripped: must NOT clamp back up onto
    // the already-submitted echoed `❯ <prompt>` line!
    let bottom_scrolled_dsh =
        "[deepseek-harness] session=dd133784 model=deepseek-flash (ready)\n❯ 你从mockaddress.com生成信息，然后注册google账号";
    assert!(!is_paste_stuck_in_prompt(
        AgentKind::Dsh,
        pre_dsh,
        bottom_scrolled_dsh,
        2,
        "你从mockaddress.com生成信息，然后注册google账号"
    ));
    // Same scenario with trailing blank row preserved (`lines[2] == ""`, `cursor_y == 2`).
    let bottom_scrolled_with_blank =
        "[deepseek-harness] session=dd133784 model=deepseek-flash (ready)\n❯ 你从mockaddress.com生成信息，然后注册google账号\n\n";
    assert!(!is_paste_stuck_in_prompt(
        AgentKind::Dsh,
        pre_dsh,
        bottom_scrolled_with_blank,
        2,
        "你从mockaddress.com生成信息，然后注册google账号"
    ));
    // Genuine unsubmitted paste sitting directly on the DSH cursor line IS still detected.
    let stuck_dsh =
        "[deepseek-harness] session=dd133784 model=deepseek-flash (ready)\n❯ [图片: /tmp/a.png]你先看看这个会话";
    assert!(is_paste_stuck_in_prompt(
        AgentKind::Dsh,
        pre_dsh,
        stuck_dsh,
        1,
        "[图片: /tmp/a.png]你先看看这个会话"
    ));

    // Exact live `%73` reproduction: immediately after Enter, `dsh-bridge.mjs` / `dsh-session`
    // renders `\r\x1b[K⠋ Thinking… (Esc / Ctrl+C to cancel)` on the row directly below
    // `❯ <submitted_prompt>` (no blank separator line!), or wraps `[thought]` / `●` / `⎿` lines.
    // None of those post-submit states may ever falsely report `is_paste_stuck_in_prompt == true`.
    let spinner_dsh = "\
[deepseek-harness] session=dd133784-5d76-4625-941c-246210102f46 model=deepseek-v4.1-flash-1214 effort=default cwd=/Users/xiling/Work/Einsia\n\
[deepseek-harness] permissions=danger-full-access | commands: /help, /status, /model [id], /effort [lvl], /new, /clear, /exit\n\
\n\
❯ 我已经装好了gmail，你看看然后再试试\n\
⠋ Thinking… (Esc / Ctrl+C to cancel)";
    assert!(!is_paste_stuck_in_prompt(
        AgentKind::Dsh,
        pre_dsh,
        spinner_dsh,
        4,
        "我已经装好了gmail，你看看然后再试试"
    ));

    // Wrapped `[thought]` continuation line where cursor sits on the wrapped plain-text line
    // (`r into Claude app.`) below `[thought]` without an intervening blank line above `[thought]`.
    let wrapped_thought_dsh = "\
[deepseek-harness] session=dd133784 model=deepseek-v4.1-flash-1214\n\
❯ 我已经装好了gmail，你看看然后再试试\n\
[thought] The user installed Gmail themselves. Let me check the emulator state and enter\n\
into Claude app.";
    assert!(!is_paste_stuck_in_prompt(
        AgentKind::Dsh,
        pre_dsh,
        wrapped_thought_dsh,
        3,
        "我已经装好了gmail，你看看然后再试试"
    ));

    // Tool call + tool result (`⎿ [completed] ...`) + active spinner directly below prompt.
    let tool_dsh = "\
[deepseek-harness] session=dd133784 model=deepseek-v4.1-flash-1214\n\
❯ 我已经装好了gmail，你看看然后再试试\n\
● bash(adb devices)\n\
  ⎿ [completed] emulator-5554 device\n\
⠴ Thinking… (Esc / Ctrl+C to cancel)";
    for cy in [2u32, 3, 4] {
        assert!(
            !is_paste_stuck_in_prompt(
                AgentKind::Dsh,
                pre_dsh,
                tool_dsh,
                cy,
                "我已经装好了gmail，你看看然后再试试"
            ),
            "cy={cy} falsely reported stuck"
        );
    }
}

#[test]
fn exit_copy_mode_recovers_scrolled_tmux_pane() {
    let Some(sb) = Sandbox::new() else {
        return;
    };
    let ready = sb.file("ready_cm");
    let got = sb.file("got_cm");
    let script = format!(
        ": > '{ready}'; IFS= read -r line; printf '%s' \"$line\" > '{got}'; sleep 30",
        ready = ready.display(),
        got = got.display()
    );
    let p = spawn_sh(&sb, "agy-cm", &script, "B-CM");
    wait_exists(&ready, "copy-mode pane ready");

    // Enter tmux copy-mode (reproducing user scrolling up on an alt=0 AGY pane).
    let st = std::process::Command::new(&sb.tmux.bin)
        .args([
            "-L",
            sb.tmux.socket_name.as_deref().unwrap(),
            "copy-mode",
            "-t",
            p.as_str(),
        ])
        .status()
        .expect("tmux copy-mode");
    assert!(st.success());
    let before = sb
        .tmux
        .list_panes()
        .unwrap()
        .into_iter()
        .find(|x| x.pane_id == p)
        .unwrap();
    assert!(before.in_mode, "pane must be in copy-mode");
    assert_eq!(sb.tmux.pane_mode(&p).unwrap(), "copy-mode");

    // Safely cancel copy-mode and inject message without leaking keys into PTY.
    assert!(sb.tmux.exit_copy_mode(&p).unwrap());
    let after = sb
        .tmux
        .list_panes()
        .unwrap()
        .into_iter()
        .find(|x| x.pane_id == p)
        .unwrap();
    assert!(!after.in_mode, "pane must have exited copy-mode");

    let cfg = GateConfig::default();
    sb.tmux
        .inject_interactive(&p, "RECOVERED_AFTER_COPY_MODE", &cfg)
        .unwrap();
    assert_eq!(
        String::from_utf8(wait_for(&got, "delivered line after copy-mode")).unwrap(),
        "RECOVERED_AFTER_COPY_MODE"
    );
}

#[test]
fn kill_pane_validates_strict_pane_id_before_exec() {
    // Use `/usr/bin/false` so any unintended subprocess call would yield `TmuxError::Command`,
    // proving invalid targets fail strictly in `valid_pane` with `TmuxError::InvalidRequest`.
    let tmux = Tmux::new(PathBuf::from("/usr/bin/false"), None);
    for bad in [
        "",
        "%",
        "12",
        "teleop",
        "teleop:3",
        "teleop:3.0",
        "%12a",
        "%12; echo pwn",
        "zj:work/1",
        "local:%12",
    ] {
        let err = tmux.kill_pane(&PaneId::new(bad)).unwrap_err();
        assert!(
            matches!(err, TmuxError::InvalidRequest(_)),
            "expected InvalidRequest for {bad:?}, got {err:?}"
        );
    }
}

#[test]
fn kill_pane_closes_single_pane_window_and_preserves_sibling_split_pane() {
    let Some(sb) = Sandbox::new() else {
        return;
    };

    // Window 0 (`solo`): 1 pane (`p_solo`).
    let p_solo = sb
        .tmux
        .spawn_window(&SpawnWindow {
            target_session: Some("close-test".into()),
            create_session: true,
            window_name: "solo".into(),
            cwd: sb.dir.clone(),
            env: vec![],
            argv: vec!["/bin/sh".into(), "-c".into(), "sleep 30".into()],
        })
        .unwrap();

    // Window 1 (`split`): 2 split panes (`p_left` + `p_right`).
    let p_left = sb
        .tmux
        .spawn_window(&SpawnWindow {
            target_session: Some("close-test".into()),
            create_session: false,
            window_name: "split".into(),
            cwd: sb.dir.clone(),
            env: vec![],
            argv: vec!["/bin/sh".into(), "-c".into(), "sleep 30".into()],
        })
        .unwrap();
    let split_out = std::process::Command::new(&sb.tmux.bin)
        .args([
            "-L",
            sb.tmux.socket_name.as_deref().unwrap(),
            "split-window",
            "-h",
            "-d",
            "-P",
            "-F",
            "#{pane_id}",
            "-t",
            p_left.as_str(),
            "-c",
            &sb.dir.to_string_lossy(),
            "--",
            "/bin/sh",
            "-c",
            "sleep 30",
        ])
        .output()
        .unwrap();
    assert!(split_out.status.success(), "{split_out:?}");
    let p_right = PaneId::new(String::from_utf8_lossy(&split_out.stdout).trim());

    assert_eq!(sb.tmux.list_windows().unwrap().len(), 2);
    assert_eq!(sb.tmux.list_panes().unwrap().len(), 3);

    // 1. Killing `p_solo` closes the 1-pane `solo` window while keeping `split` alive.
    sb.tmux.kill_pane(&p_solo).unwrap();
    let wins_after_solo = sb.tmux.list_windows().unwrap();
    assert_eq!(wins_after_solo.len(), 1);
    assert_eq!(wins_after_solo[0].window_name, "split");
    let panes_after_solo = sb.tmux.list_panes().unwrap();
    assert!(!panes_after_solo.iter().any(|p| p.pane_id == p_solo));
    assert!(panes_after_solo.iter().any(|p| p.pane_id == p_left));
    assert!(panes_after_solo.iter().any(|p| p.pane_id == p_right));

    // 2. Killing an already-gone pane is idempotent.
    sb.tmux.kill_pane(&p_solo).unwrap();

    // 3. Killing `p_left` in the 2-pane split window preserves sibling `p_right`!
    sb.tmux.kill_pane(&p_left).unwrap();
    let panes_after_split = sb.tmux.list_panes().unwrap();
    assert_eq!(panes_after_split.len(), 1);
    assert_eq!(panes_after_split[0].pane_id, p_right);
    assert_eq!(sb.tmux.list_windows().unwrap().len(), 1);
}

#[test]
fn detect_interactive_question_prompts_across_agy_claude_and_codex() {
    // 1. Live AGY `ask_question` multi-select capture (with Write-in + esc to cancel status bar).
    let agy_multi = "\
Question
────────────────────────────────────────────────────────────────────────────────

Question 1/4: 希望支持哪些传输方式？

> 1. [ ] (Recommended) Wi-Fi (PTP/IP) + USB-C 有线 (USB PTP) 双模
  2. [x] 仅 Wi-Fi 无线传输（PTP/IP，无线替代 SnapBridge）
  3. [ ] 仅 USB-C 有线直连（插线导图，速度最快）
  4. [ ] 手机内置本地 FTP 服务端（适合 Z8/Z9/Z6III 等原生支持 FTP 的机身）
  5. Write-in...

  ↑/↓ Navigate · → Next · space Toggle · enter Submit · esc Skip
esc to cancel                         auto · Orchestrator · Gemini 4 Neon · high
";
    assert_eq!(
        detect_interactive_question_prompt(AgentKind::Agy, agy_multi),
        Some("interactive question awaiting selection in AGY")
    );
    assert_eq!(
        detect_blocking_startup_prompt(AgentKind::Agy, agy_multi),
        Some("interactive question awaiting selection in AGY")
    );
    assert!(is_heuristic_interactive_prompt_reason(
        detect_interactive_question_prompt(AgentKind::Agy, agy_multi)
    ));

    // 2. AGY active Write-in box mode.
    let agy_writein = "\
Question 1/4: 希望支持哪些传输方式？

Write-in:
> 优先 Wi-Fi + USB 备份

  enter Submit · esc Back
";
    assert_eq!(
        detect_interactive_question_prompt(AgentKind::Agy, agy_writein),
        Some("interactive question awaiting selection in AGY")
    );

    // 3. Claude Code `AskUserQuestion` single-select and multi-select with tab strip + ANSI colors.
    let claude_single = "\
\x1b[1mWhich auth method should the API use?\x1b[0m

❯ 1. OAuth 2.0 (Recommended)
     Standard delegated token flow
  2. Session cookies
  3. Type something.

Enter to select · ↑/↓ to navigate · Esc to cancel
";
    assert_eq!(
        detect_interactive_question_prompt(AgentKind::Claude, claude_single),
        Some("interactive question awaiting selection in Claude")
    );

    let claude_multi_tabs = "\
☐ Auth  ☐ Storage  ✔ Submit

Select storage backends:
❯ 1. [✓] PostgreSQL
  2. [ ] SQLite
  3. [ ] Type something.

Space to toggle · ↑/↓ to navigate · Tab/←/→ switch · Enter to confirm · Esc to cancel
";
    assert_eq!(
        detect_interactive_question_prompt(AgentKind::Claude, claude_multi_tabs),
        Some("interactive question awaiting selection in Claude")
    );

    // 4. Codex CLI `request_user_input` including Codex's bottom `context left` status line.
    let codex_q = "\
Question 1/3
Where should we run integration tests?

› 1. Docker Compose (Recommended)
  2. Local native binaries
  3. None of the above

tab or esc to add notes · enter to submit
gpt-5.4 high · 88% context left · ~/Work/workflow
";
    assert_eq!(
        detect_interactive_question_prompt(AgentKind::Codex, codex_q),
        Some("interactive question awaiting selection in Codex")
    );
    assert!(is_heuristic_interactive_prompt_reason(
        detect_interactive_question_prompt(AgentKind::Codex, codex_q)
    ));

    // 5. Negative guards: Shell pane, normal chat lists with active composer chrome, and scrolled-up old menus.
    assert_eq!(
        detect_interactive_question_prompt(AgentKind::Shell, agy_multi),
        None
    );

    let normal_chat_with_numbered_list = "\
Here are the options:
> 1. [ ] Option A
  2. [ ] Option B
Enter to select · ↑/↓ to navigate · Esc to cancel

────────────────────────────────────────
› Ask Codex to do anything
  ? for shortcuts · 91% context left
";
    assert_eq!(
        detect_interactive_question_prompt(AgentKind::Codex, normal_chat_with_numbered_list),
        None
    );

    let scrolled_up_old_question = "\
Question 1/2: Pick one
> 1. Option A
  2. Option B
Enter to select · ↑/↓ to navigate · Esc to cancel

Done choosing Option A.
Now editing crates/starfane-daemon/src/core/discover.rs
Running cargo test
Finished step 1
Finished step 2
Waiting for next prompt
";
    assert_eq!(
        detect_interactive_question_prompt(AgentKind::Claude, scrolled_up_old_question),
        None
    );
    assert!(!is_heuristic_interactive_prompt_reason(None));
    assert!(!is_heuristic_interactive_prompt_reason(Some(
        "hook reported permission timeout"
    )));
}

#[test]
fn detect_interactive_permission_prompts_and_negative_guards() {
    let agy_cmd_perm = "\
Command
────────────────────────────────────────────────────────────────────────────────

  Reason: Check the starfane API health and sessions endpoint cleanly without
  shell injection errors.

  Requesting permission for:
    curl -s http://127.0.0.1:7878/api/sessions | python3 -c \"import sys, json; print(len(json.load(sys.stdin)))\"

Run this command?

> 1. Yes, run command
  2. Yes, and allow this command pattern in this workspace
  3. Always allow commands from `starfane` workspace (or similar)
  4. No, cancel

  ↑/↓ Navigate · tab Amend · ctrl+g edit/expand command
esc to cancel                         auto · Gemini 4 Neon · high
";
    assert_eq!(
        detect_interactive_permission_prompt(AgentKind::Agy, agy_cmd_perm),
        Some("command permission awaiting approval in AGY")
    );
    assert_eq!(
        detect_interactive_question_prompt(AgentKind::Agy, agy_cmd_perm),
        None,
        "permission approval modal must not double-classify as an ask_question prompt"
    );
    assert_eq!(
        detect_blocking_startup_prompt(AgentKind::Agy, agy_cmd_perm),
        Some("command permission awaiting approval in AGY")
    );
    assert!(is_heuristic_interactive_prompt_reason(Some(
        "command permission awaiting approval in AGY"
    )));
    assert_eq!(
        detect_interactive_permission_prompt(AgentKind::Shell, agy_cmd_perm),
        None
    );

    // Claude / Codex command permission prompts also classify as interactive permissions.
    let claude_perm = "\
Bash command

  git status --short
  Do you want to proceed?

❯ 1. Yes
  2. Yes, and don't ask again for git status commands in ~/Work/workflow
  3. No

Esc to cancel · Tab to amend
";
    assert_eq!(
        detect_interactive_permission_prompt(AgentKind::Claude, claude_perm),
        Some("command permission awaiting approval in Claude")
    );

    // Negative guard: normal ask_question with Yes / No options stays NeedsInput (Question), not Permission.
    let agy_yes_no_question = "\
Question
────────────────────────────────────────────────────────────────────────────────

Question 1/2: Enable FTP backup mode?

> 1. Yes
  2. No
  3. Write-in...

  ↑/↓ Navigate · → Next · enter Submit · esc Skip
esc to cancel
";
    assert_eq!(
        detect_interactive_permission_prompt(AgentKind::Agy, agy_yes_no_question),
        None
    );
    assert_eq!(
        detect_interactive_question_prompt(AgentKind::Agy, agy_yes_no_question),
        Some("interactive question awaiting selection in AGY")
    );

    // Real AGY screenshot capture with wrapped underscore divider lines and 3-line bottom footer.
    let agy_cmd_perm_screenshot = "\
Command
____________________________________________________________________________________________________
______

Reason: The command permanently deletes pre-existing application files, user data,
preferences, and a DMG file outside the workspace using rm -rf.
Requesting permission for:
  setopt null_glob

  echo \"=== 1. Check if MuMu/Unlock touched /etc/hosts or LaunchAgents/Daemons recently ===\"
  ls -la /etc/hosts
  … (38 lines hidden)

Run this command?
> 1. Yes, run command
  2. Yes, and always allow in this conversation for commands that start with 'setopt'
  3. Yes, and always allow for commands that start with 'setopt' (Persist to settings.json)
  4. No, cancel

  ↑/↓ Navigate · tab Amend · ctrl+g edit/expand command
esc to cancel
auto · Gemini 4 Neon · high
";
    assert_eq!(
        detect_interactive_permission_prompt(AgentKind::Agy, agy_cmd_perm_screenshot),
        Some("command permission awaiting approval in AGY")
    );
    assert_eq!(
        detect_interactive_question_prompt(AgentKind::Agy, agy_cmd_perm_screenshot),
        None
    );
}

#[test]
fn gate_allows_inactive_sibling_split_pane_when_not_synchronized() {
    let mut sibling = pane("%2");
    sibling.pane_active = false;
    sibling.synchronized = false;
    let r = gate(
        &sibling,
        &[client("work", NOW - 1)],
        SessionState::Idle,
        AgentKind::Claude,
        "> ",
    );
    assert!(
        r.passed,
        "expected non-synchronized sibling pane to pass: {r:?}"
    );

    // When panes are synchronized, active sibling client still blocks both Sync and UserInactive.
    sibling.synchronized = true;
    let r_sync = gate(
        &sibling,
        &[client("work", NOW - 1)],
        SessionState::Idle,
        AgentKind::Claude,
        "> ",
    );
    assert!(!r_sync.passed);
    let failed = r_sync.failed_checks();
    assert!(failed.contains(&GateCheck::NotSynchronized));
    assert!(failed.contains(&GateCheck::UserInactive));

    // Focused active pane strictly enforces user_inactive threshold.
    let active = pane("%1");
    let r_active = gate(
        &active,
        &[client("work", NOW - 1)],
        SessionState::Idle,
        AgentKind::Claude,
        "> ",
    );
    assert_eq!(r_active.failed_checks(), vec![GateCheck::UserInactive]);
}

#[test]
fn dst_gate_focus_safety_and_dsh_post_submit_invariants() {
    struct SplitMix64(u64);
    impl SplitMix64 {
        fn next_u64(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^ (z >> 31)
        }
        fn gen_range(&mut self, upper: usize) -> usize {
            (self.next_u64() as usize) % upper
        }
    }

    const SPINNERS: [char; 10] = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];
    const PAYLOADS: [&str; 5] = [
        "我已经装好了gmail，你看看然后再试试",
        "继续排查 mac-xiling 的 session.lock\n顺便看下日志",
        "check status",
        "[图片: /Users/xiling/.cache/starfane/inputs/a.png] 看看这张图",
        "先跑测试再汇报结果",
    ];
    let cfg = GateConfig::default();
    let pre_dsh = "[deepseek-harness] session=dd133784 model=deepseek-v4.1-flash-1214\n❯ ";

    for seed in 0..64u64 {
        let mut rng = SplitMix64(0xD540_6A7E_0000_0000 ^ seed);
        let mut now_s = 10_000u64;
        let mut trace: Vec<String> = Vec::new();

        for step in 0..80usize {
            now_s += (rng.gen_range(25) as u64) + 1;
            let payload = PAYLOADS[rng.gen_range(PAYLOADS.len())];
            let mut p = pane("%73");
            p.session_name = "zyj".to_string();
            p.pane_active = rng.gen_range(4) != 0;
            p.window_active = rng.gen_range(4) != 0;
            p.synchronized = rng.gen_range(16) == 0;
            p.in_mode = rng.gen_range(16) == 0;

            let has_human = rng.gen_range(3) == 0;
            p.session_attached = u32::from(has_human);
            let human_age = rng.gen_range(30) as u64;
            let clients = if has_human {
                vec![client("zyj", now_s.saturating_sub(human_age))]
            } else {
                Vec::new()
            };

            // Invariant 1: Focus safety — whenever `is_user_watching` is true, gate MUST reject
            // with `GateCheck::UserInactive` (zero accidental injection into an actively watched pane).
            let watching =
                starfane_tmux::is_user_watching(&p, &clients, now_s, cfg.user_inactive_secs);
            let gate_rep = check_injection_gate(
                &p,
                &clients,
                SessionState::Idle,
                AgentKind::Dsh,
                "❯ ",
                &cfg,
                now_s,
            );
            trace.push(format!(
                "step={step} now={now_s} watch={watching} sync={} mode={} passed={}",
                p.synchronized, p.in_mode, gate_rep.passed
            ));
            if trace.len() > 8 {
                trace.remove(0);
            }
            if watching {
                assert!(
                    !gate_rep.passed && gate_rep.failed_checks().contains(&GateCheck::UserInactive),
                    "DST focus safety violated: seed={seed} step={step} trace={trace:?} rep={gate_rep:?}"
                );
            }

            // Invariant 2: DSH post-submit cursor transition deterministic classification:
            // - Unsubmitted single/multi-line draft with cursor on draft line -> stuck == true
            // - Any submitted state (blank row, Braille spinner, `[thought]` + wrapped lines,
            //   `● tool(...)`, `⎿ [completed]`, `[permission]`) -> stuck == false.
            let scenario = rng.gen_range(7);
            let echoed = payload;
            let echo_lines = echoed.lines().count() as u32;
            match scenario {
                0 => {
                    // Unsubmitted draft: cursor sits on the last line of the pasted draft.
                    let screen = format!("[deepseek-harness] session=dd133784\n❯ {echoed}");
                    let cy = 1 + echo_lines.saturating_sub(1);
                    let stuck =
                        is_paste_stuck_in_prompt(AgentKind::Dsh, pre_dsh, &screen, cy, payload);
                    assert!(
                        stuck,
                        "DST missed unsubmitted DSH draft: seed={seed} step={step} cy={cy} payload={payload:?} trace={trace:?}"
                    );
                }
                1 => {
                    // Submitted -> immediate Braille spinner line (exact `%73` failure mode).
                    let sp = SPINNERS[rng.gen_range(SPINNERS.len())];
                    let screen = format!(
                        "[deepseek-harness] session=dd133784\n❯ {echoed}\n{sp} Thinking… (Esc / Ctrl+C to cancel)"
                    );
                    let cy = 1 + echo_lines;
                    let stuck =
                        is_paste_stuck_in_prompt(AgentKind::Dsh, pre_dsh, &screen, cy, payload);
                    assert!(
                        !stuck,
                        "DST false Unconfirmed on DSH spinner: seed={seed} step={step} cy={cy} screen={screen:?} trace={trace:?}"
                    );
                }
                2 => {
                    // Submitted -> multi-line wrapped `[thought]` with cursor on continuation line.
                    let screen = format!(
                        "[deepseek-harness] session=dd133784\n❯ {echoed}\n[thought] first thought line\nwrapped continuation without prefix"
                    );
                    let cy = 1 + echo_lines + 1;
                    let stuck =
                        is_paste_stuck_in_prompt(AgentKind::Dsh, pre_dsh, &screen, cy, payload);
                    assert!(
                        !stuck,
                        "DST false Unconfirmed on wrapped DSH thought: seed={seed} step={step} cy={cy} trace={trace:?}"
                    );
                }
                3 => {
                    // Submitted -> `● tool(...)` and `⎿ [completed] ...`
                    let screen = format!(
                        "[deepseek-harness] session=dd133784\n❯ {echoed}\n● bash(ls -la)\n  ⎿ [completed] total 8"
                    );
                    let cy = 1 + echo_lines + (rng.gen_range(2) as u32);
                    let stuck =
                        is_paste_stuck_in_prompt(AgentKind::Dsh, pre_dsh, &screen, cy, payload);
                    assert!(
                        !stuck,
                        "DST false Unconfirmed on DSH tool output: seed={seed} step={step} cy={cy} trace={trace:?}"
                    );
                }
                4 => {
                    // Submitted -> cursor scrolled to trailing blank row (`cy >= lines.len()`).
                    let screen = format!("[deepseek-harness] session=dd133784\n❯ {echoed}");
                    let cy = 1 + echo_lines;
                    let stuck =
                        is_paste_stuck_in_prompt(AgentKind::Dsh, pre_dsh, &screen, cy, payload);
                    assert!(
                        !stuck,
                        "DST false Unconfirmed on DSH bottom blank scroll: seed={seed} step={step} cy={cy} trace={trace:?}"
                    );
                }
                5 => {
                    // Submitted -> permission block opened.
                    let screen = format!(
                        "[deepseek-harness] session=dd133784\n❯ {echoed}\n────────────────────────────────────────\nPermission\nRequesting permission for: bash"
                    );
                    let cy = 1 + echo_lines + 2;
                    let stuck =
                        is_paste_stuck_in_prompt(AgentKind::Dsh, pre_dsh, &screen, cy, payload);
                    assert!(
                        !stuck,
                        "DST false Unconfirmed on DSH permission dialog: seed={seed} step={step} cy={cy} trace={trace:?}"
                    );
                }
                _ => {
                    // Submitted -> `[dsh] turn error: ...` or `^C [cancelling turn]`.
                    let screen = format!(
                        "[deepseek-harness] session=dd133784\n❯ {echoed}\n^C [cancelling turn]"
                    );
                    let cy = 1 + echo_lines;
                    let stuck =
                        is_paste_stuck_in_prompt(AgentKind::Dsh, pre_dsh, &screen, cy, payload);
                    assert!(
                        !stuck,
                        "DST false Unconfirmed on DSH cancel line: seed={seed} step={step} cy={cy} trace={trace:?}"
                    );
                }
            }
        }
    }
}

#[test]
fn agy_long_chinese_soft_wrapped_prompt_detected_stuck_even_across_narrow_wraps() {
    let pre = "这样发出去既给足了方案，又把边界立得非常清楚。\n──────────────────────────────\n>\n──────────────────────────────\n\nauto · Gemini Neon · high";
    let msg = "先按照1定了，想想我们要实现什么吧，然后他们数据保存路径这块，记住我们走离线，然后会需要放一个触发开始的接口给他们（结束状态这块可能也要考虑一下，这个你参考一下trigger的离线吧，记住也要pull一下最新的仓库，可能有的仓库是有更新的)，然后上传这块他们是很多的小文件，为了日后可能兼容他们的日志，这块我们针对小文件专门做一个打包上传再解压的这种比较好吧，然后这里也得做好传输校验，传输fallback这种";

    // 1. Exact 5-row wrapped AGY prompt box from live `%52` screenshot (cursor parked on footer row 8).
    let post_wrapped = "这样发出去既给足了方案，又把边界立得非常清楚。\n\
──────────────────────────────\n\
> 先按照1定了，想想我们要实现什么吧，然后他们数据保存路径这块，记住我们走离线，然后会需要放一个触发开始的接口给他们（结束\n\
状态这块可能也要考\n\
  虑一下，这个你参考一下trigger的离线吧，记住也要pull一下最新的仓库，可能有的仓库是有更新的)，然后上传这块他们是很多的\n\
小文件，为了日后可能\n\
  兼容他们的日志，这块我们针对小文件专门做一个打包上传再解压的这种比较好吧，然后这里也得做好传输校验，传输fallback这种\n\
──────────────────────────────\n\
\n\
auto · Gemini Neon · high";
    assert!(
        is_paste_stuck_in_prompt(AgentKind::Agy, pre, post_wrapped, 9, msg),
        "wrapped multi-row AGY paste must be detected as stuck even when cursor sits on footer"
    );

    // 2. Narrow 14-char column wrap splitting right inside BOTH the 24-char head and tail needles!
    let post_narrow = "前文\n\
────────────────────\n\
> 先按照1定了，想想\n\
  我们要实现什么吧，\n\
  然后他们数据保存路\n\
  径这块，传输校验，\n\
  传输fallback\n\
  这种\n\
────────────────────\n\
auto · Gemini Neon · high";
    assert!(
        is_paste_stuck_in_prompt(AgentKind::Agy, pre, post_narrow, 5, msg),
        "whitespace-compact needle match must catch soft wraps inside 24-char head/tail needles"
    );

    // 3. Adaptive settle scales up for 242-char CJK paste (726 UTF-8 bytes > 250ms base).
    let settle = adaptive_paste_settle_ms(250, msg);
    assert!(
        settle >= 350,
        "expected >=350ms settle for 726-byte CJK paste, got {settle}"
    );
}

#[test]
fn dst_gate_oauth_and_startup_modal_never_injects_and_allows_normal_chat_scrollback() {
    struct SplitMix64(u64);
    impl SplitMix64 {
        fn next_u64(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^ (z >> 31)
        }
        fn gen_range(&mut self, upper: usize) -> usize {
            (self.next_u64() as usize) % upper
        }
    }

    let agy_oauth_err = "     ▄▀▀▄\n    ▀▀▀▀▀▀\n\n Got an error: token exchange failed: oauth2: \"invalid_grant\" \"Malformed auth code.\"\n\n Press any key to go back.\n\n  shift+up/down Navigate";
    let agy_oauth_code =
        "Antigravity CLI\nremote SSH session detected\nPaste the authorization code below:\n> ";
    let agy_login_menu =
        "Antigravity CLI\nSelect login method:\n> Sign in with Google\n  Other sign-in options";
    let claude_oauth = "Claude Code\nSelect login method\n❯ Claude account with subscription\n  Anthropic Console account";
    let codex_oauth = "OpenAI Codex\nSign in with ChatGPT\n› 1. Sign in with ChatGPT\n  2. Provide API key\n  3. Device code";

    assert_eq!(
        detect_auth_login_prompt(AgentKind::Agy, agy_oauth_err),
        Some("agy waiting for oauth sign-in")
    );
    assert_eq!(
        detect_blocking_startup_prompt(AgentKind::Agy, agy_oauth_code),
        Some("agy waiting for oauth sign-in")
    );
    assert!(is_heuristic_interactive_prompt_reason(
        detect_auth_login_prompt(AgentKind::Agy, agy_login_menu)
    ));

    let modals: &[(AgentKind, &str, &str)] = &[
        (AgentKind::Agy, agy_oauth_err, "  shift+up/down Navigate"),
        (AgentKind::Agy, agy_oauth_code, "> "),
        (AgentKind::Agy, agy_login_menu, "> Sign in with Google"),
        (
            AgentKind::Claude,
            claude_oauth,
            "❯ Claude account with subscription",
        ),
        (AgentKind::Codex, codex_oauth, "› 1. Sign in with ChatGPT"),
    ];

    let cfg = GateConfig::default();
    for seed in 0..48u64 {
        let mut rng = SplitMix64(0x0A17_6A7E_0000_0000 ^ seed);
        let mut now_s = 50_000u64;
        let mut trace: Vec<String> = Vec::new();

        for step in 0..60usize {
            now_s += (rng.gen_range(30) as u64) + 1;
            let (agent, modal_screen, cursor_line) = modals[rng.gen_range(modals.len())];
            let mut p = pane("%78");
            p.session_name = "starfane-sessions".into();
            p.pane_active = rng.gen_range(3) != 0;
            p.window_active = rng.gen_range(3) != 0;
            let attached = rng.gen_range(3) == 0;
            p.session_attached = u32::from(attached);
            let clients = if attached {
                let age = rng.gen_range(40) as u64;
                vec![client("starfane-sessions", now_s.saturating_sub(age))]
            } else {
                Vec::new()
            };

            let is_modal = rng.gen_range(2) == 0;
            if is_modal {
                let rep = check_injection_gate_with_screen(
                    &p,
                    &clients,
                    SessionState::Idle,
                    agent,
                    cursor_line,
                    Some(modal_screen),
                    &cfg,
                    now_s,
                );
                trace.push(format!(
                    "step={step} modal=true agent={agent} passed={}",
                    rep.passed
                ));
                if trace.len() > 8 {
                    trace.remove(0);
                }
                assert!(
                    !rep.passed && rep.failed_checks().contains(&GateCheck::InputEmpty),
                    "DST OAuth modal injection leak: seed={seed} step={step} agent={agent} rep={rep:?} trace={trace:?}"
                );
            } else {
                // Historical conversation merely quotes OAuth text above live bottom chat chrome.
                let (idle_prompt, footer) = match agent {
                    AgentKind::Agy => (
                        "> ",
                        "? for shortcuts                      auto · Gemini Carbon · high",
                    ),
                    AgentKind::Claude => ("❯ ", "? for shortcuts"),
                    _ => ("› ", "100% context left · ? for shortcuts"),
                };
                let normal_chat = format!(
                    "Earlier error log:\n{modal_screen}\n────────────────────────\n{idle_prompt}\n────────────────────────\n{footer}"
                );
                assert_eq!(
                    detect_auth_login_prompt(agent, &normal_chat),
                    None,
                    "DST false-positive OAuth modal on normal chat: seed={seed} step={step} agent={agent} trace={trace:?}"
                );
                let watching = is_user_watching(&p, &clients, now_s, cfg.user_inactive_secs);
                let rep = check_injection_gate_with_screen(
                    &p,
                    &clients,
                    SessionState::Idle,
                    agent,
                    idle_prompt,
                    Some(&normal_chat),
                    &cfg,
                    now_s,
                );
                if watching {
                    assert!(
                        !rep.passed && rep.failed_checks().contains(&GateCheck::UserInactive),
                        "DST focus safety violated: seed={seed} step={step} rep={rep:?} trace={trace:?}"
                    );
                }
            }
        }
    }
}
