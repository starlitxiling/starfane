use super::*;
use crate::config::{NotifierConfig, NotifierKind, StarfaneConfig};
use crate::im::discord::DISCORD_INTENTS;
use axum::{
    extract::State,
    routing::{get, patch, post},
    Json, Router,
};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use starfane_proto::{AgentKind, PaneId, SessionId, SessionRecord};
use starfane_tmux::{
    InteractivePromptKind, InteractivePromptOption, ParsedInteractivePrompt, WriteInTrigger,
};
use std::sync::{Arc, Mutex};
use tokio::net::TcpListener;
use tokio_tungstenite::accept_async;
use tokio_tungstenite::tungstenite::Message;

fn temp_test_core(cfg: StarfaneConfig) -> (Core, std::path::PathBuf) {
    let root = std::env::temp_dir().join(format!(
        "starfane-im-test-{}",
        starfane_proto::id::new_id("T")
    ));
    let core = Core::new(&crate::DaemonConfig {
        state_dir: root.join("state"),
        socket: root.join("state/starfaned.sock"),
        config: cfg,
        web_dir: None,
        foreground: true,
    })
    .unwrap();
    (core, root)
}

fn shutdown_core(core: &Core) {
    let _ = core.inner.shutdown_tx.send(true);
    core.inner.shutdown.notify_waiters();
}

#[test]
fn parse_im_command_and_sanitize_works() {
    assert_eq!(sanitize_im_text("<@U01ABC> /snap 45"), "/snap 45");
    assert_eq!(sanitize_im_text("<@!999111>   !status"), "!status");
    assert_eq!(try_parse_im_command("/help").unwrap(), Ok(ImCommand::Help));
    assert_eq!(
        try_parse_im_command("/snap 40").unwrap(),
        Ok(ImCommand::Snap { lines: Some(40) })
    );
    assert_eq!(
        try_parse_im_command("/bind %58").unwrap(),
        Ok(ImCommand::Bind {
            target: "%58".into()
        })
    );
    assert_eq!(
        try_parse_im_command("/spawn codex host=mac-xiling dir=/tmp/app tmux=starfane-sessions")
            .unwrap(),
        Ok(ImCommand::Spawn {
            agent: AgentKind::Codex,
            host: Some("mac-xiling".into()),
            dir: Some("/tmp/app".into()),
            tmux: Some("starfane-sessions".into()),
        })
    );
    assert_eq!(
        try_parse_im_command("/mute 30m").unwrap(),
        Ok(ImCommand::Mute { secs: Some(1800) })
    );
    assert!(try_parse_im_command("hello normal text").is_none());
}

#[test]
fn action_registry_compact_and_overflow_fallback() {
    let reg = Arc::new(Mutex::new(ActionRegistry::default()));
    let p_short = ImActionPayload::PromptOption {
        session_id: "s-123".into(),
        opt_index: 0,
        active_index: 1,
        multi_select: false,
        label: "Yes".into(),
    };
    let compact = encode_compact_or_registry(&reg, p_short);
    assert!(compact.starts_with("sf:opt:0:1:0:s-123"));
    assert!(compact.len() <= 96);
    let resolved = reg.lock().unwrap().resolve(&compact, None).unwrap();
    match resolved {
        ImActionPayload::PromptOption {
            session_id,
            opt_index,
            active_index,
            multi_select,
            ..
        } => {
            assert_eq!(session_id, "s-123");
            assert_eq!(opt_index, 0);
            assert_eq!(active_index, 1);
            assert!(!multi_select);
        }
        other => panic!("unexpected payload: {other:?}"),
    }

    // Extra-long session ID uses bounded ActionRegistry token <= 96 chars.
    let long_sid = "mac-xiling:".to_string() + &"a".repeat(120);
    let p_long = ImActionPayload::SessionSnap {
        session_id: long_sid.clone(),
    };
    let tok = encode_compact_or_registry(&reg, p_long);
    assert!(tok.starts_with("sf:a:"));
    assert!(tok.len() < 32);
    assert_eq!(
        reg.lock().unwrap().resolve(&tok, None),
        Some(ImActionPayload::SessionSnap {
            session_id: long_sid
        })
    );
}

#[tokio::test]
async fn silent_mode_isolates_unrelated_sessions() {
    let mut cfg = StarfaneConfig::default();
    cfg.paths.tmux = "/usr/bin/false".into();
    cfg.zellij.enabled = false;
    cfg.web.auth_enabled = false;
    let nc = NotifierConfig {
        id: "slack-qa".into(),
        kind: NotifierKind::Slack,
        interactive: true,
        silent: true,
        app_token: "xapp-test".into(),
        bot_token: "xoxb-test".into(),
        channel: Some("C0TEST".into()),
        test_tmux_sessions: vec!["sf-im-qa".into()],
        ..NotifierConfig::default()
    };
    nc.validate().unwrap();
    cfg.notifiers.push(nc.clone());

    let (core, root) = temp_test_core(cfg);
    let dispatcher = ImDispatcher::new(core.clone(), nc);

    let make_notice = |sid: &str, pane: &str| Notice {
        key: format!("turn-{sid}"),
        kind: NoticeKind::TurnComplete,
        title: "Turn complete".into(),
        body_md: "Done.".into(),
        pipeline_id: None,
        session_id: Some(SessionId::new(sid)),
        review_id: None,
        actions: Vec::new(),
        binding_form: Vec::new(),
        reply_session: Some(SessionReplyTarget::basic(
            SessionId::new(sid),
            Some(PaneId::new(pane)),
            None,
            AgentKind::Claude,
        )),
        target_chat_override: None,
        interactive_prompt: None,
    };

    // Unbound normal session -> suppressed by `silent = true`
    let suppressed = ImOutboundNotice {
        targets: vec!["slack-qa".into()],
        notice: make_notice("s-normal", "%10"),
        tmux_session: Some("workflow".into()),
        force_deliver: false,
    };
    assert!(!dispatcher.should_deliver_outbound(&suppressed));

    // Session inside `test_tmux_sessions` -> allowed
    let test_tmux_allowed = ImOutboundNotice {
        targets: vec!["slack-qa".into()],
        notice: make_notice("s-qa", "%99"),
        tmux_session: Some("sf-im-qa".into()),
        force_deliver: false,
    };
    assert!(dispatcher.should_deliver_outbound(&test_tmux_allowed));

    // Explicitly forced (`force_deliver = true`) -> allowed
    let forced = ImOutboundNotice {
        force_deliver: true,
        ..suppressed.clone()
    };
    assert!(dispatcher.should_deliver_outbound(&forced));

    // Once a thread is recorded in `notifier_threads`, future notices pass `silent = true`
    dispatcher.record_thread(
        suppressed.notice.reply_session.as_ref().unwrap(),
        "C0TEST",
        "17000.001",
        "17000.001",
        "sig",
    );
    assert!(dispatcher.should_deliver_outbound(&suppressed));

    shutdown_core(&core);
    let _ = tokio::fs::remove_dir_all(&root).await;
}

#[tokio::test]
async fn slack_socket_mode_roundtrip_and_silent_isolation() {
    #[derive(Default)]
    struct MockSlackState {
        posts: Vec<Value>,
        updates: Vec<Value>,
        ws_acks: Vec<Value>,
    }

    let state = Arc::new(Mutex::new(MockSlackState::default()));

    // 1. Bind mock Slack WS endpoint
    let ws_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ws_addr = ws_listener.local_addr().unwrap();
    let ws_url = format!("ws://{ws_addr}/link");

    let st_ws = state.clone();
    let (ws_connected_tx, ws_connected_rx) = tokio::sync::oneshot::channel::<()>();
    let ws_connected_tx = Arc::new(Mutex::new(Some(ws_connected_tx)));
    let ws_connected_tx_srv = ws_connected_tx.clone();
    let (trigger_event_tx, mut trigger_event_rx) = tokio::sync::mpsc::unbounded_channel::<Value>();

    tokio::spawn(async move {
        if let Ok((stream, _)) = ws_listener.accept().await {
            let mut ws = accept_async(stream).await.unwrap();
            let _ = ws
                .send(Message::Text(
                    json!({ "type": "hello", "num_connections": 1 })
                        .to_string()
                        .into(),
                ))
                .await;
            if let Some(tx) = ws_connected_tx_srv.lock().unwrap().take() {
                let _ = tx.send(());
            }
            loop {
                tokio::select! {
                    Some(ev) = trigger_event_rx.recv() => {
                        let _ = ws.send(Message::Text(ev.to_string().into())).await;
                    }
                    frame = ws.next() => {
                        match frame {
                            Some(Ok(Message::Text(txt))) => {
                                if let Ok(v) = serde_json::from_str::<Value>(&txt) {
                                    st_ws.lock().unwrap().ws_acks.push(v);
                                }
                            }
                            Some(Ok(Message::Close(_))) | None => break,
                            _ => {}
                        }
                    }
                }
            }
        }
    });

    // 2. Bind mock Slack Web API HTTP server
    let api_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api_addr = api_listener.local_addr().unwrap();
    let api_base = format!("http://{api_addr}");
    let ws_url_for_http = ws_url.clone();

    let app = Router::new()
        .route(
            "/apps.connections.open",
            post({
                let u = ws_url_for_http.clone();
                move || {
                    let u = u.clone();
                    async move { Json(json!({ "ok": true, "url": u })) }
                }
            }),
        )
        .route(
            "/auth.test",
            post(|| async { Json(json!({ "ok": true, "user_id": "UBOT01" })) }),
        )
        .route(
            "/chat.postMessage",
            post(
                |State(st): State<Arc<Mutex<MockSlackState>>>, Json(body): Json<Value>| async move {
                    let mut g = st.lock().unwrap();
                    let ts = format!("1700000.{:03}", g.posts.len() + 1);
                    g.posts.push(body);
                    Json(json!({ "ok": true, "ts": ts }))
                },
            ),
        )
        .route(
            "/chat.update",
            post(
                |State(st): State<Arc<Mutex<MockSlackState>>>, Json(body): Json<Value>| async move {
                    st.lock().unwrap().updates.push(body);
                    Json(json!({ "ok": true }))
                },
            ),
        )
        .with_state(state.clone());

    tokio::spawn(async move {
        let _ = axum::serve(api_listener, app).await;
    });

    // 3. Spin up Core + Slack adapter
    let mut cfg = StarfaneConfig::default();
    cfg.paths.tmux = "/usr/bin/false".into();
    cfg.zellij.enabled = false;
    cfg.web.auth_enabled = false;
    cfg.notifiers.push(NotifierConfig {
        id: "slack-mock".into(),
        kind: NotifierKind::Slack,
        interactive: true,
        silent: true,
        app_token: "xapp-mock".into(),
        bot_token: "xoxb-mock".into(),
        channel: Some("C0TEST".into()),
        api_base_url: Some(api_base.clone()),
        test_tmux_sessions: vec!["sf-im-qa".into()],
        ..NotifierConfig::default()
    });
    let (core, root) = temp_test_core(cfg);
    // Insert active session in Core so `/status` sees it
    {
        let mut st = crate::core::lock(&core.inner.state);
        let rec: SessionRecord = serde_json::from_value(json!({
            "session_id": "s-qa-1",
            "agent": "dsh",
            "state": "working",
            "pane": "%77",
            "tmux_label": "sf-im-qa:0.0"
        }))
        .unwrap();
        st.sessions.insert(SessionId::new("s-qa-1"), rec);
    }

    let rx = core.subscribe_im_notices();
    let dispatcher = ImDispatcher::new(core.clone(), core.config().notifiers[0].clone());
    tokio::spawn(slack::run_adapter(dispatcher, rx));

    tokio::time::timeout(Duration::from_secs(5), ws_connected_rx)
        .await
        .expect("Slack mock WS never connected")
        .unwrap();

    // Emit unrelated notice -> must remain silent
    let _ = core.inner.im_notice_tx.send(ImOutboundNotice {
        targets: vec!["slack-mock".into()],
        notice: Notice {
            key: "other-turn".into(),
            kind: NoticeKind::TurnComplete,
            title: "Other".into(),
            body_md: "Skip me".into(),
            pipeline_id: None,
            session_id: Some(SessionId::new("s-other")),
            review_id: None,
            actions: Vec::new(),
            binding_form: Vec::new(),
            reply_session: Some(SessionReplyTarget::basic(
                SessionId::new("s-other"),
                Some(PaneId::new("%2")),
                None,
                AgentKind::Claude,
            )),
            target_chat_override: None,
            interactive_prompt: None,
        },
        tmux_session: Some("geometry-annotation".into()),
        force_deliver: false,
    });

    // Emit test-session notice -> must post root anchor to Slack
    let _ = core.inner.im_notice_tx.send(ImOutboundNotice {
        targets: vec!["slack-mock".into()],
        notice: Notice {
            key: "qa-blocked".into(),
            kind: NoticeKind::Blocked,
            title: "Run cargo test?".into(),
            body_md: "Approve command execution".into(),
            pipeline_id: None,
            session_id: Some(SessionId::new("s-qa-1")),
            review_id: None,
            actions: Vec::new(),
            binding_form: Vec::new(),
            reply_session: Some(SessionReplyTarget::basic(
                SessionId::new("s-qa-1"),
                Some(PaneId::new("%77")),
                Some("sf-im-qa:0.0".into()),
                AgentKind::Dsh,
            )),
            target_chat_override: None,
            interactive_prompt: Some(ParsedInteractivePrompt {
                kind: InteractivePromptKind::Permission,
                header: Some("Bash command".into()),
                title: "Allow tool?".into(),
                reason: Some("Run workspace test".into()),
                command_preview: Some("cargo test".into()),
                options: vec![
                    InteractivePromptOption {
                        index: 0,
                        number: 1,
                        label: "Yes".into(),
                        description: None,
                        active: true,
                        checked: false,
                        recommended: true,
                        is_write_in: false,
                        write_in_trigger: WriteInTrigger::Direct,
                    },
                    InteractivePromptOption {
                        index: 1,
                        number: 2,
                        label: "No".into(),
                        description: None,
                        active: false,
                        checked: false,
                        recommended: false,
                        is_write_in: false,
                        write_in_trigger: WriteInTrigger::Direct,
                    },
                ],
                active_index: 0,
                multi_select: false,
                in_write_in_mode: false,
                step_current: None,
                step_total: None,
                has_prev: false,
                has_next: false,
                has_amend: false,
                has_expand: false,
            }),
        },
        tmux_session: Some("sf-im-qa".into()),
        force_deliver: false,
    });

    // Send an inbound Socket Mode slash/events_api command `/status`
    let _ = trigger_event_tx.send(json!({
        "envelope_id": "env-001",
        "type": "events_api",
        "payload": {
            "event": {
                "type": "message",
                "user": "U123HUMAN",
                "channel": "C0TEST",
                "ts": "1700009.001",
                "text": "/status"
            }
        }
    }));

    // Wait up to 4s for ACK + chat.postMessage calls
    let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
    loop {
        let (acks, posts) = {
            let g = state.lock().unwrap();
            (g.ws_acks.len(), g.posts.len())
        };
        if acks >= 1 && posts >= 2 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for Slack posts/acks: acks={acks}, posts={posts}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    {
        let g = state.lock().unwrap();
        assert_eq!(g.ws_acks[0]["envelope_id"], "env-001");
        assert!(g.posts.iter().any(|p| p["text"]
            .as_str()
            .is_some_and(|t| t.contains("Run cargo test?"))));
        assert!(g
            .posts
            .iter()
            .all(|p| !p["text"].as_str().is_some_and(|t| t.contains("Skip me"))));
        assert!(g
            .posts
            .iter()
            .any(|p| p["text"].as_str().is_some_and(|t| t.contains("s-qa-1"))));
    }

    shutdown_core(&core);
    let _ = tokio::fs::remove_dir_all(&root).await;
}

#[tokio::test]
async fn discord_forum_gateway_roundtrip_and_interaction_ack() {
    #[derive(Default)]
    struct MockDiscordState {
        forum_threads: Vec<Value>,
        thread_patches: Vec<Value>,
        messages: Vec<Value>,
        msg_patches: Vec<Value>,
        interaction_acks: Vec<Value>,
        identifies: Vec<Value>,
    }

    let state = Arc::new(Mutex::new(MockDiscordState::default()));

    // 1. Mock Discord Gateway WS server
    let ws_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ws_addr = ws_listener.local_addr().unwrap();
    let ws_url = format!("ws://{ws_addr}/?v=10&encoding=json");

    let st_ws = state.clone();
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<()>();
    let ready_tx = Arc::new(Mutex::new(Some(ready_tx)));
    let (inject_ws_tx, mut inject_ws_rx) = tokio::sync::mpsc::unbounded_channel::<Value>();

    tokio::spawn(async move {
        if let Ok((stream, _)) = ws_listener.accept().await {
            let mut ws = accept_async(stream).await.unwrap();
            // Send OP 10 Hello
            let _ = ws
                .send(Message::Text(
                    json!({ "op": 10, "d": { "heartbeat_interval": 45000 } })
                        .to_string()
                        .into(),
                ))
                .await;
            loop {
                tokio::select! {
                    Some(pkt) = inject_ws_rx.recv() => {
                        let _ = ws.send(Message::Text(pkt.to_string().into())).await;
                    }
                    frame = ws.next() => {
                        match frame {
                            Some(Ok(Message::Text(txt))) => {
                                if let Ok(v) = serde_json::from_str::<Value>(&txt) {
                                    if v.get("op").and_then(Value::as_u64) == Some(2) {
                                        st_ws.lock().unwrap().identifies.push(v);
                                        let _ = ws
                                            .send(Message::Text(
                                                json!({
                                                    "op": 0,
                                                    "s": 1,
                                                    "t": "READY",
                                                    "d": {
                                                        "session_id": "gw-sess-1",
                                                        "resume_gateway_url": ws_url,
                                                        "user": { "id": "999000BOT" }
                                                    }
                                                })
                                                .to_string()
                                                .into(),
                                            ))
                                            .await;
                                        if let Some(tx) = ready_tx.lock().unwrap().take() {
                                            let _ = tx.send(());
                                        }
                                    }
                                }
                            }
                            Some(Ok(Message::Close(_))) | None => break,
                            _ => {}
                        }
                    }
                }
            }
        }
    });

    // 2. Mock Discord REST API
    let api_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api_addr = api_listener.local_addr().unwrap();
    let api_base = format!("http://{api_addr}");

    let app = Router::new()
        .route(
            "/channels/{id}",
            get(|| async {
                Json(json!({
                    "id": "1579762434212630559",
                    "type": 15,
                    "available_tags": [
                        { "id": "tag-run", "name": "Running" },
                        { "id": "tag-app", "name": "Approval" },
                        { "id": "tag-idle", "name": "Idle" },
                        { "id": "tag-err", "name": "Error" }
                    ]
                }))
            })
            .patch(|State(st): State<Arc<Mutex<MockDiscordState>>>, Json(body): Json<Value>| async move {
                st.lock().unwrap().thread_patches.push(body);
                Json(json!({ "ok": true }))
            }),
        )
        .route(
            "/channels/{id}/threads",
            post(|State(st): State<Arc<Mutex<MockDiscordState>>>, Json(body): Json<Value>| async move {
                st.lock().unwrap().forum_threads.push(body);
                Json(json!({
                    "id": "88000111222",
                    "message": { "id": "88000111222" }
                }))
            }),
        )
        .route(
            "/channels/{id}/messages",
            post(|State(st): State<Arc<Mutex<MockDiscordState>>>, Json(body): Json<Value>| async move {
                st.lock().unwrap().messages.push(body);
                Json(json!({ "id": "770001" }))
            }),
        )
        .route(
            "/channels/{id}/messages/{mid}",
            patch(|State(st): State<Arc<Mutex<MockDiscordState>>>, Json(body): Json<Value>| async move {
                st.lock().unwrap().msg_patches.push(body);
                Json(json!({ "id": "88000111222" }))
            }),
        )
        .route(
            "/interactions/{iid}/{itok}/callback",
            post(|State(st): State<Arc<Mutex<MockDiscordState>>>, Json(body): Json<Value>| async move {
                st.lock().unwrap().interaction_acks.push(body);
                Json(json!({}))
            }),
        )
        .with_state(state.clone());

    tokio::spawn(async move {
        let _ = axum::serve(api_listener, app).await;
    });

    // 3. Start Core + Discord adapter
    let mut cfg = StarfaneConfig::default();
    cfg.paths.tmux = "/usr/bin/false".into();
    cfg.zellij.enabled = false;
    cfg.web.auth_enabled = false;
    cfg.notifiers.push(NotifierConfig {
        id: "discord-mock".into(),
        kind: NotifierKind::Discord,
        interactive: true,
        silent: true,
        bot_token: "disc-mock-tok".into(),
        forum_channel_id: Some("1579762434212630559".into()),
        api_base_url: Some(api_base.clone()),
        gateway_url: Some(format!("ws://{ws_addr}/?v=10&encoding=json")),
        test_tmux_sessions: vec!["sf-im-qa".into()],
        ..NotifierConfig::default()
    });
    let (core, root) = temp_test_core(cfg);

    let rx = core.subscribe_im_notices();
    let dispatcher = ImDispatcher::new(core.clone(), core.config().notifiers[0].clone());
    tokio::spawn(discord::run_adapter(dispatcher, rx));

    tokio::time::timeout(Duration::from_secs(5), ready_rx)
        .await
        .expect("Discord Gateway READY timed out")
        .unwrap();

    // Push test notice -> creates Forum thread with Running tag
    let _ = core.inner.im_notice_tx.send(ImOutboundNotice {
        targets: vec!["discord-mock".into()],
        notice: Notice {
            key: "disc-prog-1".into(),
            kind: NoticeKind::Progress,
            title: "Building project".into(),
            body_md: "Compiling workspace".into(),
            pipeline_id: None,
            session_id: Some(SessionId::new("s-disc-1")),
            review_id: None,
            actions: Vec::new(),
            binding_form: Vec::new(),
            reply_session: Some(SessionReplyTarget::basic(
                SessionId::new("s-disc-1"),
                Some(PaneId::new("%55")),
                Some("sf-im-qa:0.0".into()),
                AgentKind::Claude,
            )),
            target_chat_override: None,
            interactive_prompt: None,
        },
        tmux_session: Some("sf-im-qa".into()),
        force_deliver: false,
    });

    // Wait for forum thread creation
    let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
    while state.lock().unwrap().forum_threads.is_empty() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out creating Forum post"
        );
        tokio::time::sleep(Duration::from_millis(40)).await;
    }

    // Trigger INTERACTION_CREATE on button (`sf:snap:s-disc-1`)
    let _ = inject_ws_tx.send(json!({
        "op": 0,
        "s": 2,
        "t": "INTERACTION_CREATE",
        "d": {
            "id": "int-100",
            "token": "tok-100",
            "type": 3,
            "channel_id": "88000111222",
            "message": { "id": "88000111222" },
            "member": { "user": { "id": "123456USER" } },
            "data": { "custom_id": "sf:snap:s-disc-1" }
        }
    }));

    let deadline2 = tokio::time::Instant::now() + Duration::from_secs(4);
    while state.lock().unwrap().interaction_acks.is_empty() {
        assert!(
            tokio::time::Instant::now() < deadline2,
            "timed out waiting for Discord interaction ACK"
        );
        tokio::time::sleep(Duration::from_millis(40)).await;
    }

    {
        let g = state.lock().unwrap();
        assert_eq!(g.identifies[0]["d"]["intents"], DISCORD_INTENTS);
        assert_eq!(g.forum_threads[0]["applied_tags"], json!(["tag-run"]));
        assert_eq!(g.interaction_acks[0], json!({ "type": 6 }));
    }

    shutdown_core(&core);
    let _ = tokio::fs::remove_dir_all(&root).await;
}

#[test]
fn proxy_parsing_and_no_proxy_matching_works() {
    assert_eq!(
        parse_ws_host_port("wss://gateway.discord.gg/?v=10&encoding=json"),
        Some(("gateway.discord.gg", 443))
    );
    assert_eq!(
        parse_ws_host_port("ws://127.0.0.1:9001/link"),
        Some(("127.0.0.1", 9001))
    );
    assert_eq!(
        parse_http_proxy_addr("http://127.0.0.1:7890"),
        Some(("127.0.0.1".into(), 7890))
    );
    assert_eq!(parse_http_proxy_addr("socks5://127.0.0.1:7891"), None);
    assert!(host_matches_no_proxy(
        "127.0.0.1",
        "localhost,127.0.0.1,::1,.local"
    ));
    assert!(host_matches_no_proxy("api.local", "localhost,.local"));
    assert!(!host_matches_no_proxy(
        "gateway.discord.gg",
        "localhost,127.0.0.1,.local"
    ));
}

#[test]
fn discord_interactive_config_requires_forum_or_channel_not_thread_only() {
    let thread_only = NotifierConfig {
        id: "disc-bad".into(),
        kind: NotifierKind::Discord,
        interactive: true,
        bot_token: "disc-tok".into(),
        thread_id: Some("12345".into()),
        ..NotifierConfig::default()
    };
    assert!(thread_only.validate().is_err());

    let plain_ch = NotifierConfig {
        id: "disc-ok".into(),
        kind: NotifierKind::Discord,
        interactive: true,
        bot_token: "disc-tok".into(),
        channel: Some("998877".into()),
        ..NotifierConfig::default()
    };
    assert!(plain_ch.validate().is_ok());
}

#[tokio::test]
async fn discord_plain_channel_bind_creates_thread_and_ignores_unrelated_channels() {
    #[derive(Default)]
    struct MockState {
        posts: Vec<(String, Value)>,
        threads: Vec<(String, Value)>,
    }
    let state = Arc::new(Mutex::new(MockState::default()));
    let ws_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ws_addr = ws_listener.local_addr().unwrap();
    let ws_url = format!("ws://{ws_addr}/?v=10&encoding=json");
    let ws_url_bg = ws_url.clone();
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<()>();
    let ready_tx = Arc::new(Mutex::new(Some(ready_tx)));
    let (inject_tx, mut inject_rx) = tokio::sync::mpsc::unbounded_channel::<Value>();

    tokio::spawn(async move {
        if let Ok((stream, _)) = ws_listener.accept().await {
            let mut ws = accept_async(stream).await.unwrap();
            let _ = ws
                .send(Message::Text(
                    json!({ "op": 10, "d": { "heartbeat_interval": 45000 } })
                        .to_string()
                        .into(),
                ))
                .await;
            loop {
                tokio::select! {
                    Some(pkt) = inject_rx.recv() => {
                        let _ = ws.send(Message::Text(pkt.to_string().into())).await;
                    }
                    frame = ws.next() => {
                        match frame {
                            Some(Ok(Message::Text(txt))) => {
                                if let Ok(v) = serde_json::from_str::<Value>(&txt) {
                                    if v.get("op").and_then(Value::as_u64) == Some(2) {
                                        let _ = ws.send(Message::Text(json!({
                                            "op": 0, "s": 1, "t": "READY",
                                            "d": { "session_id": "gw-p", "resume_gateway_url": ws_url_bg, "user": { "id": "999BOT" } }
                                        }).to_string().into())).await;
                                        if let Some(tx) = ready_tx.lock().unwrap().take() {
                                            let _ = tx.send(());
                                        }
                                    }
                                }
                            }
                            Some(Ok(Message::Close(_))) | None => break,
                            _ => {}
                        }
                    }
                }
            }
        }
    });

    let api_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api_addr = api_listener.local_addr().unwrap();
    let app = Router::new()
        .route(
            "/channels/{id}/messages",
            post(
                |axum::extract::Path(id): axum::extract::Path<String>,
                 State(st): State<Arc<Mutex<MockState>>>,
                 Json(body): Json<Value>| async move {
                    st.lock().unwrap().posts.push((id, body));
                    Json(json!({ "id": "msg-plain-1" }))
                },
            ),
        )
        .route(
            "/channels/{id}/messages/{mid}/threads",
            post(
                |axum::extract::Path((id, _)): axum::extract::Path<(String, String)>,
                 State(st): State<Arc<Mutex<MockState>>>,
                 Json(body): Json<Value>| async move {
                    st.lock().unwrap().threads.push((id, body));
                    Json(json!({ "id": "th-plain-99" }))
                },
            ),
        )
        .with_state(state.clone());
    tokio::spawn(async move {
        axum::serve(api_listener, app).await.unwrap();
    });

    let mut cfg = StarfaneConfig::default();
    let nc = NotifierConfig {
        id: "disc-plain".into(),
        kind: NotifierKind::Discord,
        interactive: true,
        bot_token: "disc-tok".into(),
        channel: Some("777000".into()),
        api_base_url: Some(format!("http://{api_addr}")),
        gateway_url: Some(ws_url),
        ..NotifierConfig::default()
    };
    cfg.notifiers = vec![nc.clone()];
    let (core, root) = temp_test_core(cfg);
    {
        let mut st = crate::core::lock(&core.inner.state);
        st.sessions.insert(
            SessionId::new("s-plain-1"),
            SessionRecord {
                session_id: SessionId::new("s-plain-1"),
                agent: AgentKind::Claude,
                custom_agent: None,
                pane: Some(PaneId::new("%70")),
                pane_resolution: starfane_proto::PaneResolution::Env,
                cwd: Some("/tmp/repo".into()),
                git_root: Some("/tmp/repo".into()),
                model: Some("opus".into()),
                effort: Some("high".into()),
                state: starfane_proto::SessionState::Idle,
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
                confidence: starfane_proto::Confidence::Exact,
                tmux_target: Some("work:0.0".into()),
                tmux_label: Some("work-claude".into()),
                discovered_only: false,
                transcript_path: None,
                metrics: None,
                host_id: None,
                host_display_name: None,
                mux_kind: None,
                resume_id: None,
                suspended_at_ms: None,
                recovery: None,
                service_tier: None,
                agy_orchestrator: None,
                rollover_from: None,
                rollover_to: None,
            },
        );
    }
    let rx = core.subscribe_im_notices();
    let disp = ImDispatcher::new(core.clone(), nc);
    tokio::spawn(discord::run_adapter(disp, rx));
    tokio::time::timeout(Duration::from_secs(4), ready_rx)
        .await
        .unwrap()
        .unwrap();

    // Message with `/status` in an UNRELATED channel must be ignored!
    let _ = inject_tx.send(json!({
        "op": 0, "s": 2, "t": "MESSAGE_CREATE",
        "d": {
            "id": "msg-other-1",
            "channel_id": "888999-other",
            "author": { "id": "U1", "bot": false },
            "content": "/status"
        }
    }));
    // `/bind %70` inside configured plain channel `777000` must open a thread & record it.
    let _ = inject_tx.send(json!({
        "op": 0, "s": 3, "t": "MESSAGE_CREATE",
        "d": {
            "id": "msg-bind-2",
            "channel_id": "777000",
            "author": { "id": "U1", "bot": false },
            "content": "/bind %70"
        }
    }));

    let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
    while state.lock().unwrap().threads.is_empty() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for plain channel thread"
        );
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    {
        let g = state.lock().unwrap();
        assert!(
            g.posts.iter().all(|(ch, _)| ch == "777000"),
            "must never reply in unrelated channel"
        );
        assert_eq!(g.threads[0].0, "777000");
    }
    assert!(core
        .find_notifier_thread_by_external_id("disc-plain", "th-plain-99")
        .is_some());

    shutdown_core(&core);
    let _ = tokio::fs::remove_dir_all(&root).await;
}

fn setup_fake_tmux(dir: &std::path::Path) -> (std::path::PathBuf, std::path::PathBuf) {
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    let _ = std::fs::create_dir_all(dir);
    let fake_tmux = dir.join("fake-tmux.sh");
    let log_file = dir.join("tmux.log");
    let scr_file = dir.join("screen.txt");
    let _ = std::fs::write(&scr_file, "? for shortcuts\n");
    std::fs::write(
        &fake_tmux,
        format!(
            r#"#!/bin/bash
set -e
LOG="{log}"
SCR="{scr}"
case "$*" in
  *"list-panes"*)
    printf '%%70\twork\t@0\t0\t0\t99999\tclaude\t/tmp/repo\t1\t1\t0\t0\t0\t0\t0\t0\t10\tclaude\t\t0\t45\n'
    ;;
  *"list-clients"*)
    exit 0
    ;;
  *"display-message"*"history_size"*)
    printf '0\t45\t0\t0\n'
    ;;
  *"display-message"*)
    printf '0\t0\t\n'
    ;;
  *"capture-pane"*)
    cat "$SCR"
    ;;
  *"load-buffer"*)
    PASTE=$(cat)
    echo "PASTE|$PASTE" >> "$LOG"
    ;;
  *"paste-buffer"*)
    echo "PASTE_BUFFER|$*" >> "$LOG"
    ;;
  *"send-keys"*)
    echo "KEYS|$*" >> "$LOG"
    ;;
esac
"#,
            log = log_file.display(),
            scr = scr_file.display(),
        ),
    )
    .unwrap();
    #[cfg(unix)]
    std::fs::set_permissions(&fake_tmux, std::fs::Permissions::from_mode(0o755)).unwrap();
    (fake_tmux, log_file)
}

#[tokio::test]
async fn slack_inbound_file_share_downloads_stages_and_forwards() {
    use axum::http::HeaderMap;

    let captured_auth: Arc<Mutex<Vec<Option<String>>>> = Arc::new(Mutex::new(Vec::new()));
    let png_bytes: Vec<u8> = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDRmockpng".to_vec();

    let api_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api_addr = api_listener.local_addr().unwrap();
    let api_base = format!("http://{api_addr}");
    let auth_ref = captured_auth.clone();
    let png_ref = png_bytes.clone();
    let app = Router::new()
        .route(
            "/files/secret.png",
            get(move |headers: HeaderMap| {
                let auth_val = headers
                    .get(axum::http::header::AUTHORIZATION)
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_string);
                auth_ref.lock().unwrap().push(auth_val);
                let body = png_ref.clone();
                async move { body }
            }),
        )
        .into_make_service();
    tokio::spawn(async move {
        let _ = axum::serve(api_listener, app).await;
    });

    let scratch = std::env::temp_dir().join(format!(
        "starfane-im-att-slack-{}",
        starfane_proto::id::new_id("T")
    ));
    let (fake_tmux, tmux_log) = setup_fake_tmux(&scratch);

    let mut cfg = StarfaneConfig::default();
    cfg.paths.tmux = fake_tmux.to_string_lossy().into_owned();
    cfg.zellij.enabled = false;
    let nc = NotifierConfig {
        id: "slack-att".into(),
        kind: NotifierKind::Slack,
        interactive: true,
        app_token: "xapp-test".into(),
        bot_token: "xoxb-secret-att".into(),
        channel: Some("C0ATT".into()),
        api_base_url: Some(api_base),
        ..NotifierConfig::default()
    };
    cfg.notifiers.push(nc.clone());
    let (core, root) = temp_test_core(cfg);

    let target = SessionReplyTarget::basic(
        SessionId::new("s-att-slack"),
        Some(PaneId::new("%70")),
        Some("work-claude".into()),
        AgentKind::Claude,
    );
    {
        let mut st = crate::core::lock(&core.inner.state);
        st.sessions.insert(
            target.session_id.clone(),
            SessionRecord {
                session_id: target.session_id.clone(),
                agent: AgentKind::Claude,
                custom_agent: None,
                pane: Some(PaneId::new("%70")),
                pane_resolution: starfane_proto::PaneResolution::Env,
                cwd: Some("/tmp/repo".into()),
                git_root: Some("/tmp/repo".into()),
                model: Some("opus".into()),
                effort: Some("high".into()),
                state: starfane_proto::SessionState::Idle,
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
                confidence: starfane_proto::Confidence::Exact,
                tmux_target: Some("work:0.0".into()),
                tmux_label: Some("work-claude".into()),
                discovered_only: false,
                transcript_path: None,
                metrics: None,
                host_id: None,
                host_display_name: None,
                mux_kind: None,
                resume_id: None,
                suspended_at_ms: None,
                recovery: None,
                service_tier: None,
                agy_orchestrator: None,
                rollover_from: None,
                rollover_to: None,
            },
        );
    }

    let dispatcher = ImDispatcher::new(core.clone(), nc.clone());
    dispatcher.record_thread(&target, "C0ATT", "1700.1", "1700.1", "sig");

    let ev = json!({
        "type": "message",
        "subtype": "file_share",
        "user": "U01USER",
        "channel": "C0ATT",
        "thread_ts": "1700.1",
        "text": "",
        "files": [{
            "name": "../../etc/passwd.png",
            "mimetype": "image/png",
            "filetype": "png",
            "size": png_bytes.len(),
            "url_private_download": format!("{}/files/secret.png", nc.api_base_url.as_deref().unwrap())
        }]
    });
    let attachments = slack::extract_slack_attachments(&ev, "xoxb-secret-att");
    assert_eq!(attachments.len(), 1);
    assert_eq!(attachments[0].kind, InboundImAttachmentKind::Image);

    let reply = dispatcher
        .handle_message(&InboundImMessage {
            user_id: "U01USER".into(),
            thread_id: Some("1700.1".into()),
            explicit_invocation: false,
            text: String::new(),
            attachments,
        })
        .await
        .expect("attachment-only message in bound thread should reply");
    assert!(reply.text.contains("1 attachment(s)"), "{}", reply.text);
    assert_eq!(
        captured_auth.lock().unwrap().as_slice(),
        &[Some("Bearer xoxb-secret-att".to_string())]
    );

    let saved: Vec<_> = std::fs::read_dir(core.inputs_dir())
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.path())
        .collect();
    assert_eq!(saved.len(), 1);
    let fname = saved[0].file_name().unwrap().to_str().unwrap();
    assert!(fname.starts_with("slack-IM"), "{fname}");
    assert!(fname.ends_with("-passwd.png"), "{fname}");
    assert!(!fname.contains(".."));
    assert_eq!(std::fs::read(&saved[0]).unwrap(), png_bytes);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&saved[0]).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    let tmux_calls = std::fs::read_to_string(&tmux_log).unwrap();
    assert!(
        tmux_calls.contains(&format!("PASTE|[图片: {}]", saved[0].display())),
        "{tmux_calls}"
    );

    shutdown_core(&core);
    let _ = tokio::fs::remove_dir_all(&root).await;
    let _ = tokio::fs::remove_dir_all(&scratch).await;
}

#[tokio::test]
async fn slack_inbound_html_login_page_reports_files_read_hint() {
    let api_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api_addr = api_listener.local_addr().unwrap();
    let api_base = format!("http://{api_addr}");
    let app = Router::new()
        .route(
            "/files/login.png",
            get(|| async { "<!DOCTYPE html><html><body>Slack Login</body></html>" }),
        )
        .into_make_service();
    tokio::spawn(async move {
        let _ = axum::serve(api_listener, app).await;
    });

    let cfg = StarfaneConfig::default();
    let nc = NotifierConfig {
        id: "slack-html".into(),
        kind: NotifierKind::Slack,
        interactive: true,
        app_token: "xapp-test".into(),
        bot_token: "xoxb-test".into(),
        channel: Some("C0HTML".into()),
        api_base_url: Some(api_base.clone()),
        ..NotifierConfig::default()
    };
    let (core, root) = temp_test_core(cfg);
    let target = SessionReplyTarget::basic(
        SessionId::new("s-att-html"),
        Some(PaneId::new("%70")),
        Some("work-claude".into()),
        AgentKind::Claude,
    );
    let dispatcher = ImDispatcher::new(core.clone(), nc);
    dispatcher.record_thread(&target, "C0HTML", "1700.2", "1700.2", "sig");

    let att = InboundImAttachment {
        kind: InboundImAttachmentKind::Image,
        url: format!("{api_base}/files/login.png"),
        filename: Some("shot.png".into()),
        content_type: Some("image/png".into()),
        size_bytes: Some(50),
        auth_bearer: Some("xoxb-test".into()),
        source: "slack",
    };
    let reply = dispatcher
        .handle_message(&InboundImMessage {
            user_id: "U1".into(),
            thread_id: Some("1700.2".into()),
            explicit_invocation: false,
            text: String::new(),
            attachments: vec![att],
        })
        .await
        .unwrap();
    assert!(reply.text.contains("files:read"), "{}", reply.text);
    assert!(
        !core.inputs_dir().exists() || std::fs::read_dir(core.inputs_dir()).unwrap().count() == 0
    );

    shutdown_core(&core);
    let _ = tokio::fs::remove_dir_all(&root).await;
}

#[tokio::test]
async fn discord_inbound_attachments_download_stage_and_forward() {
    use axum::http::HeaderMap;

    let captured_auth: Arc<Mutex<Vec<Option<String>>>> = Arc::new(Mutex::new(Vec::new()));
    let png_bytes = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDRdiscpng".to_vec();
    let log_bytes = b"ERROR line 42: timeout\n".to_vec();

    let api_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api_addr = api_listener.local_addr().unwrap();
    let api_base = format!("http://{api_addr}");
    let auth1 = captured_auth.clone();
    let auth2 = captured_auth.clone();
    let p_ref = png_bytes.clone();
    let l_ref = log_bytes.clone();
    let app = Router::new()
        .route(
            "/atts/img",
            get(move |headers: HeaderMap| {
                auth1.lock().unwrap().push(
                    headers
                        .get(axum::http::header::AUTHORIZATION)
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_string),
                );
                let b = p_ref.clone();
                async move { b }
            }),
        )
        .route(
            "/atts/crash.log",
            get(move |headers: HeaderMap| {
                auth2.lock().unwrap().push(
                    headers
                        .get(axum::http::header::AUTHORIZATION)
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_string),
                );
                let b = l_ref.clone();
                async move { b }
            }),
        )
        .into_make_service();
    tokio::spawn(async move {
        let _ = axum::serve(api_listener, app).await;
    });

    let scratch = std::env::temp_dir().join(format!(
        "starfane-im-att-disc-{}",
        starfane_proto::id::new_id("T")
    ));
    let (fake_tmux, tmux_log) = setup_fake_tmux(&scratch);

    let mut cfg = StarfaneConfig::default();
    cfg.paths.tmux = fake_tmux.to_string_lossy().into_owned();
    cfg.zellij.enabled = false;
    let nc = NotifierConfig {
        id: "disc-att".into(),
        kind: NotifierKind::Discord,
        interactive: true,
        bot_token: "disc-tok".into(),
        forum_channel_id: Some("999000".into()),
        api_base_url: Some(api_base.clone()),
        ..NotifierConfig::default()
    };
    cfg.notifiers.push(nc.clone());
    let (core, root) = temp_test_core(cfg);

    let target = SessionReplyTarget::basic(
        SessionId::new("s-att-disc"),
        Some(PaneId::new("%70")),
        Some("work-claude".into()),
        AgentKind::Claude,
    );
    {
        let mut st = crate::core::lock(&core.inner.state);
        st.sessions.insert(
            target.session_id.clone(),
            SessionRecord {
                session_id: target.session_id.clone(),
                agent: AgentKind::Claude,
                custom_agent: None,
                pane: Some(PaneId::new("%70")),
                pane_resolution: starfane_proto::PaneResolution::Env,
                cwd: Some("/tmp/repo".into()),
                git_root: Some("/tmp/repo".into()),
                model: Some("opus".into()),
                effort: Some("high".into()),
                state: starfane_proto::SessionState::Idle,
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
                confidence: starfane_proto::Confidence::Exact,
                tmux_target: Some("work:0.0".into()),
                tmux_label: Some("work-claude".into()),
                discovered_only: false,
                transcript_path: None,
                metrics: None,
                host_id: None,
                host_display_name: None,
                mux_kind: None,
                resume_id: None,
                suspended_at_ms: None,
                recovery: None,
                service_tier: None,
                agy_orchestrator: None,
                rollover_from: None,
                rollover_to: None,
            },
        );
    }

    let dispatcher = ImDispatcher::new(core.clone(), nc);
    dispatcher.record_thread(&target, "999000", "msg-1", "th-att-1", "sig");

    let msg_d = json!({
        "attachments": [
            {
                "url": format!("{api_base}/atts/img"),
                "filename": "screenshot",
                "width": 800,
                "height": 600,
                "size": png_bytes.len()
            },
            {
                "url": format!("{api_base}/atts/crash.log"),
                "filename": "crash.log",
                "content_type": "text/plain",
                "size": log_bytes.len()
            }
        ]
    });
    let atts = discord::extract_discord_attachments(&msg_d);
    assert_eq!(atts.len(), 2);
    assert_eq!(atts[0].kind, InboundImAttachmentKind::Image);
    assert_eq!(atts[1].kind, InboundImAttachmentKind::File);

    let reply = dispatcher
        .handle_message(&InboundImMessage {
            user_id: "U9".into(),
            thread_id: Some("th-att-1".into()),
            explicit_invocation: false,
            text: "please check both".into(),
            attachments: atts,
        })
        .await
        .unwrap();
    assert!(reply.text.contains("2 attachment(s)"), "{}", reply.text);
    // Discord CDN URLs must never receive a Bearer auth header
    assert_eq!(captured_auth.lock().unwrap().as_slice(), &[None, None]);

    let mut entries: Vec<_> = std::fs::read_dir(core.inputs_dir())
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.path())
        .collect();
    entries.sort();
    assert_eq!(entries.len(), 2);
    assert!(entries.iter().any(|p| p
        .file_name()
        .unwrap()
        .to_str()
        .unwrap()
        .ends_with("-screenshot.png")));
    assert!(entries.iter().any(|p| p
        .file_name()
        .unwrap()
        .to_str()
        .unwrap()
        .ends_with("-crash.log")));

    let tmux_calls = std::fs::read_to_string(&tmux_log).unwrap();
    assert!(tmux_calls.contains("PASTE|[图片: "), "{tmux_calls}");
    assert!(tmux_calls.contains("[文件: "), "{tmux_calls}");
    assert!(tmux_calls.contains("please check both"), "{tmux_calls}");

    shutdown_core(&core);
    let _ = tokio::fs::remove_dir_all(&root).await;
    let _ = tokio::fs::remove_dir_all(&scratch).await;
}

#[tokio::test]
async fn im_attachment_host_allowlist_and_size_cap() {
    let evil = InboundImAttachment {
        kind: InboundImAttachmentKind::Image,
        url: "https://evil.example.com/x.png".into(),
        filename: Some("x.png".into()),
        content_type: Some("image/png".into()),
        size_bytes: Some(128),
        auth_bearer: Some("xoxb-secret".into()),
        source: "slack",
    };
    let err = validate_im_attachment_url(&evil, None).unwrap_err();
    assert!(err.contains("untrusted"), "{err}");

    let insecure = InboundImAttachment {
        url: "http://files.slack.com/x.png".into(),
        ..evil.clone()
    };
    assert!(validate_im_attachment_url(&insecure, None)
        .unwrap_err()
        .contains("insecure"));

    let trusted_slack = InboundImAttachment {
        url: "https://files.slack.com/files-pri/T1-F1/x.png".into(),
        ..evil.clone()
    };
    assert!(validate_im_attachment_url(&trusted_slack, None).is_ok());

    let trusted_discord = InboundImAttachment {
        url: "https://cdn.discordapp.com/attachments/1/2/x.png".into(),
        auth_bearer: None,
        source: "discord",
        ..evil
    };
    assert!(validate_im_attachment_url(&trusted_discord, None).is_ok());

    let oversized = InboundImAttachment {
        size_bytes: Some((MAX_INBOUND_ATTACHMENT_BYTES as u64) + 1),
        ..trusted_discord
    };
    let tmp = std::env::temp_dir().join("starfane-im-cap-unused");
    let cap_err = download_im_attachment(&oversized, &tmp, None)
        .await
        .unwrap_err();
    assert!(cap_err.contains("exceeds max size"), "{cap_err}");
}
