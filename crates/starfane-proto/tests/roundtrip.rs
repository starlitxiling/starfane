//! JSON / TOML round-trip tests for the frozen protocol types.

use serde_json::json;
use starfane_proto::*;
use std::collections::BTreeMap;

fn sample_pipeline() -> PipelineSpec {
    let plan = StageBinding {
        session: SessionTarget::Pane(PaneId::new("%3")),
        ..StageBinding::from_shorthand("claude:opus@high").unwrap()
    };
    let implement = StageBinding {
        session: SessionTarget::Spawn,
        ..StageBinding::from_shorthand("codex").unwrap()
    };
    let review = StageBinding {
        session: SessionTarget::Spawn,
        depth: Some(ReviewDepth::D2),
        ..StageBinding::from_shorthand("agy /swarm").unwrap()
    };
    let report = StageBinding::from_shorthand("same_as:plan").unwrap();
    let mut stages = vec![
        StageSpec::template(StageKind::Plan, plan, 2),
        StageSpec::template(StageKind::Implement, implement, 2),
        StageSpec::template(StageKind::TestReview, review, 2),
        StageSpec::template(StageKind::Report, report, 2),
    ];
    stages[0].status = StageStatus::Done;
    stages[0].artifacts.push(ArtifactId::new("A-1"));
    stages[0].started_ms = Some(10);
    stages[0].ended_ms = Some(20);
    stages[1].status = StageStatus::Running;
    stages[1].session_id = Some(SessionId::new("sess-codex"));
    stages[1].pane = Some(PaneId::new("%9"));
    PipelineSpec {
        v: PROTO_VERSION,
        id: PipelineId::new("P-01JD"),
        playbook: PlaybookKind::Feature,
        goal: "给 starfane 加飞书静音命令".into(),
        status: PipelineStatus::Running,
        created_ms: 1,
        updated_ms: 2,
        project: ProjectRef {
            root: "/Users/x/proj".into(),
            base_branch: Some("main".into()),
            worktree: WorktreeMode::Auto,
        },
        source: PipelineSource {
            via: Via::Feishu,
            utterance: Some("计划用 Claude opus，实现用 Codex，Review 用 agy /swarm".into()),
            operator: Some("ou_xxx".into()),
        },
        options: PipelineOptions::default(),
        feishu_thread: Some(FeishuThreadRef {
            chat_id: "oc_1".into(),
            root_message_id: "om_1".into(),
        }),
        stages,
    }
}

#[test]
fn pipeline_json_roundtrip() {
    let p = sample_pipeline();
    let s = serde_json::to_string(&p).unwrap();
    let back: PipelineSpec = serde_json::from_str(&s).unwrap();
    assert_eq!(back, p);
    let v: serde_json::Value = serde_json::from_str(&s).unwrap();
    assert_eq!(v["stages"][2]["loop"]["back_to"], "implement");
    assert_eq!(v["stages"][2]["binding"]["native"], "swarm");
    assert_eq!(v["stages"][0]["binding"]["session"], "%3");
    assert_eq!(v["options"]["review_depth"], "D1");
}

#[test]
fn pipeline_toml_roundtrip() {
    let p = sample_pipeline();
    let text = toml::to_string(&p).expect("serialize toml");
    assert!(text.contains("[[stages]]"), "{text}");
    let back: PipelineSpec = toml::from_str(&text).expect("parse toml");
    assert_eq!(back, p);
}

#[test]
fn pipeline_toml_handwritten() {
    let text = r#"
v = 1
id = "P-01JD"
playbook = "debug"
goal = "登录偶发 500"
status = "awaiting_binding_confirm"
created_ms = 1
updated_ms = 1
project = { root = "/repo", worktree = "none" }
source = { via = "cli" }

[[stages]]
id = "triage"
binding = { agent = "codex" }
gate = "evidence_g2"
artifact = "triage"
status = "pending"

[[stages]]
id = "deep"
binding = { agent = "agy", native = "boost", session = "spawn" }
artifact = "rca"
status = "pending"
"#;
    let p: PipelineSpec = toml::from_str(text).expect("parse");
    assert_eq!(p.playbook, PlaybookKind::Debug);
    assert_eq!(p.options, PipelineOptions::default());
    assert_eq!(p.project.worktree, WorktreeMode::None);
    assert_eq!(p.stages[1].binding.session, SessionTarget::Spawn);
    assert_eq!(p.stages[1].binding.native, Some(NativeMode::Boost));
    assert_eq!(p.current_stage().map(|s| s.id), Some(StageKind::Triage));
}

#[test]
fn daemon_commands_roundtrip() {
    let mut overrides = BTreeMap::new();
    overrides.insert(
        StageKind::Implement,
        StageBinding::from_shorthand("claude:sonnet").unwrap(),
    );
    let cmds = vec![
        DaemonCommand::Ping,
        DaemonCommand::ResolveIdentity {
            agent: AgentKind::Codex,
            cwd: Some("/repo".into()),
            pane: None,
            bind_token: Some(BindToken::new("B-1")),
            session_hint: None,
            pid_chain: vec![4200, 4100],
        },
        DaemonCommand::ConfirmPipeline {
            pipeline_id: PipelineId::new("P-1"),
            overrides: Some(overrides),
        },
        DaemonCommand::PipelineAction {
            pipeline_id: PipelineId::new("P-1"),
            action: PipelineAction::RetryStage {
                stage: StageKind::TestReview,
            },
        },
        DaemonCommand::Dispatch {
            target: DispatchTarget::Pane {
                id: PaneId::new("%4"),
            },
            text: "starfane: 请调用 read_inbox".into(),
            attachments: Vec::new(),
            allow: vec![DeliveryLevel::L0Inbox, DeliveryLevel::L2Inject],
            interactive: false,
        },
        DaemonCommand::HumanVerdict {
            review_id: ReviewId::new("R-1"),
            finding_id: FindingId::new("F-1"),
            verdict: FalsifierVerdict::Downgraded { to: Severity::Nit },
            note: None,
            by: "ou_x".into(),
        },
        DaemonCommand::SubmitArtifact {
            session_id: SessionId::new("s"),
            artifact: ArtifactPayload::Report(FinalReport {
                header: ArtifactHeader::new(ArtifactKind::Report),
                summary_md: "ok".into(),
                changes: vec![],
                decisions: vec![],
                follow_ups: vec![],
                doc_path: None,
            }),
        },
        DaemonCommand::CreatePipeline {
            req: CreatePipelineReq {
                playbook: PlaybookKind::Feature,
                project_root: "/repo".into(),
                goal: "g".into(),
                bindings: BTreeMap::new(),
                options: None,
                source: PipelineSource {
                    via: Via::Mcp,
                    utterance: None,
                    operator: None,
                },
            },
        },
        DaemonCommand::Shutdown,
    ];
    for c in cmds {
        let frame = ClientFrame::Req { id: 3, cmd: c };
        let line = encode_line(&frame).unwrap();
        let back: ClientFrame = serde_json::from_str(line.trim_end()).unwrap();
        // DaemonCommand has no PartialEq (contains f32 deep inside); compare JSON.
        assert_eq!(
            serde_json::to_value(&back).unwrap(),
            serde_json::to_value(&frame).unwrap()
        );
    }
}

#[test]
fn state_snapshot_and_sse_roundtrip() {
    let session = SessionRecord {
        session_id: SessionId::new("root/a1"),
        agent: AgentKind::Claude,
        custom_agent: None,
        pane: Some(PaneId::new("%2")),
        pane_resolution: PaneResolution::Env,
        cwd: Some("/repo".into()),
        git_root: Some("/repo".into()),
        model: Some("opus".into()),
        effort: Some("high".into()),
        state: SessionState::Working,
        state_since_ms: 1,
        last_event_id: Some(EventId::new("E-1")),
        last_event_ms: 1,
        last_message: None,
        last_error: None,
        parent_session_id: Some(SessionId::new("root")),
        is_subagent: true,
        subagent_count: 0,
        active_subagents: 0,
        stage: Some(StageRef {
            pipeline_id: PipelineId::new("P-1"),
            stage: StageKind::Implement,
        }),
        unread_inbox: 0,
        confidence: Confidence::Exact,
        tmux_target: Some("prome:1.0".into()),
        tmux_label: Some("prome-train".into()),
        discovered_only: false,
        transcript_path: Some("/tmp/t.jsonl".into()),
        metrics: Some(SessionMetrics {
            context_used_tokens: Some(120_000),
            context_window_tokens: Some(200_000),
            context_used_pct: Some(60.0),
            tps: Some(64.5),
            ttft_ms: Some(1_200),
            avg_ttft_ms: Some(1_200),
            last_output_tokens: Some(645),
            last_duration_ms: Some(10_000),
            total_input_tokens: Some(300_000),
            total_output_tokens: Some(4_200),
            total_cache_read_tokens: Some(250_000),
            recent_turns: vec![TurnMetricSample {
                ts_ms: 1234,
                ttft_ms: Some(1_200),
                tps: Some(64.5),
                output_tokens: Some(645),
                duration_ms: Some(10_000),
            }],
            recent_turn_count: 1,
            valid_ttft_turn_count: 1,
            source: "transcript".into(),
            updated_ms: 1234,
        }),
        host_id: Some(HostId::new("local")),
        host_display_name: Some("Local".into()),
        mux_kind: Some("tmux".into()),
        resume_id: Some("root-resume-1".into()),
        suspended_at_ms: Some(1_700_000_000_123),
        recovery: Some(SessionRecoveryInfo {
            kind: "transient_auth_401".into(),
            status: "scheduled".into(),
            attempt: 0,
            max_retries: 2,
            next_retry_ms: Some(1_700_000_008_000),
            detail: Some("将在 8s 后自动发送 continue（第 1/2 次）".into()),
        }),
        service_tier: Some("priority".into()),
        agy_orchestrator: Some(AgyOrchestratorConfig {
            planner_model: "gemini-4-neon".into(),
            planner_effort: Some("xhigh".into()),
            planner_label: Some("Gemini 4 Neon (XHigh)".into()),
            executor_model: "gemini-4-hydrogen".into(),
            executor_effort: Some("high".into()),
            executor_label: Some("Gemini 4 Hydrogen (High)".into()),
        }),
        rollover_from: None,
        rollover_to: None,
    };
    let snap = StateSnapshot {
        v: 1,
        version: VERSION.into(),
        started_ms: 0,
        sessions: vec![session.clone()],
        pipelines: vec![sample_pipeline()],
        attention: vec![AttentionItem {
            kind: attention::PLAN_APPROVAL.into(),
            title: "approve plan".into(),
            pipeline_id: Some(PipelineId::new("P-1")),
            session_id: None,
            review_id: None,
            since_ms: 5,
        }],
        event_seq: 9,
        handoff_statuses: BTreeMap::new(),
        disk_alerts: Vec::new(),
        agy_db_sizes: BTreeMap::new(),
    };
    let back: StateSnapshot = serde_json::from_str(&serde_json::to_string(&snap).unwrap()).unwrap();
    assert_eq!(back, snap);

    let ev = DaemonEvent::Session { seq: 10, session };
    let frame = ev.to_sse_frame().unwrap();
    assert!(frame.starts_with("id: 10\nevent: session\ndata: {"));
    assert!(frame.ends_with("\n\n"));

    let out_ev = DaemonEvent::Output {
        seq: 11,
        session_id: SessionId::new("mac-xiling:tmux-%39"),
        start_seq: Some(25),
        total_messages: Some(26),
        appended_messages: vec![json!({"role": "assistant", "text": "hello"})],
        live_tail: Some("tail".into()),
        metrics: None,
        dirty: false,
    };
    let out_frame = out_ev.to_sse_frame().unwrap();
    assert!(out_frame.starts_with("id: 11\nevent: output\ndata: {"));
    let parsed_out: DaemonEvent = serde_json::from_str(
        out_frame
            .lines()
            .nth(2)
            .unwrap()
            .trim_start_matches("data: "),
    )
    .unwrap();
    assert_eq!(parsed_out, out_ev);
}

#[test]
fn review_record_roundtrip() {
    let finding: ReviewFinding = serde_json::from_value(json!({
        "id": "F-1", "category": "security", "severity": "blocker", "confidence": 0.9,
        "claim": "path traversal", "location": {"file": "src/f.rs", "line_start": 3, "line_end": 4},
        "evidence": [{"file": "src/f.rs", "line_start": 3, "line_end": 3, "quote": "File::open(user_path)"}],
        "verification_method": "repro_test",
        "repro": {"kind": "input", "content": "../../etc/passwd"}
    }))
    .unwrap();
    let rec = ReviewRecord {
        v: 1,
        id: ReviewId::new("R-1"),
        report: ReviewReport {
            header: ArtifactHeader::new(ArtifactKind::Review),
            depth: ReviewDepth::D3,
            base: "a".into(),
            head: "b".into(),
            scope_files: vec![],
            checked_areas: vec![],
            findings: vec![finding.clone()],
            summary: None,
        },
        report_g1: vec![],
        findings: vec![AdjudicatedFinding {
            finding,
            g1: vec![],
            g2: Some(G2Outcome::from_issues(vec![])),
            falsifier: None,
            disposition: Disposition::PendingFalsifier,
            feedback: None,
        }],
        returned_once: false,
        complete: false,
    };
    let back: ReviewRecord = serde_json::from_str(&serde_json::to_string(&rec).unwrap()).unwrap();
    assert_eq!(back, rec);
}

#[test]
fn emit_request_with_raw_payload() {
    let e = EmitRequest {
        v: 1,
        agent: AgentKind::Claude,
        custom_agent: None,
        hook_event: Some("Stop".into()),
        payload: json!({"_raw": "not json"}),
        env: EnvCtx {
            tmux_pane: Some("%1".into()),
            ..EnvCtx::default()
        },
        recv_ts_ms: 1,
    };
    let back: EmitRequest = serde_json::from_str(&serde_json::to_string(&e).unwrap()).unwrap();
    assert_eq!(back, e);
}

#[test]
fn id_generation_prefixes() {
    let p = id::new_id(id::prefix::PIPELINE);
    let parsed = PipelineId::new(p.clone());
    assert!(parsed.as_str().starts_with("P-"));
    assert!(id::timestamp_ms(&p).is_some());
}

#[test]
fn session_metrics_legacy_json_and_recent_turns_roundtrip() {
    // Legacy JSON missing `avg_ttft_ms` and `recent_turns` must deserialize cleanly,
    // and serialize without emitting empty `avg_ttft_ms` / `recent_turns` fields.
    let legacy_json = json!({
        "context_used_tokens": 50_000,
        "context_window_tokens": 200_000,
        "context_used_pct": 25.0,
        "tps": 72.3,
        "ttft_ms": 950,
        "source": "transcript",
        "updated_ms": 1_700_000_000_000u64
    });
    let legacy: SessionMetrics = serde_json::from_value(legacy_json).unwrap();
    assert_eq!(legacy.avg_ttft_ms, None);
    assert!(legacy.recent_turns.is_empty());
    let ser_legacy = serde_json::to_value(&legacy).unwrap();
    assert!(ser_legacy.get("avg_ttft_ms").is_none());
    assert!(ser_legacy.get("recent_turns").is_none());

    // Populated `avg_ttft_ms` and `recent_turns` roundtrip losslessly.
    let populated = SessionMetrics {
        avg_ttft_ms: Some(1_150),
        recent_turns: vec![
            TurnMetricSample {
                ts_ms: 1_700_000_001_000,
                ttft_ms: Some(950),
                tps: Some(80.5),
                output_tokens: Some(322),
                duration_ms: Some(4_000),
            },
            TurnMetricSample {
                ts_ms: 1_700_000_005_000,
                ttft_ms: Some(1_350),
                tps: None,
                output_tokens: Some(45),
                duration_ms: None,
            },
        ],
        source: "agy_db".into(),
        ..legacy
    };
    let ser = serde_json::to_value(&populated).unwrap();
    assert_eq!(ser["avg_ttft_ms"], 1_150);
    assert_eq!(ser["recent_turns"].as_array().unwrap().len(), 2);
    assert!(ser["recent_turns"][1].get("tps").is_none());
    assert!(ser["recent_turns"][1].get("duration_ms").is_none());
    let back: SessionMetrics = serde_json::from_value(ser).unwrap();
    assert_eq!(back, populated);

    // Summary projection omits `recent_turns` while keeping `recent_turn_count` & `valid_ttft_turn_count`.
    let proj = populated.summary_projection();
    assert!(proj.recent_turns.is_empty());
    assert_eq!(proj.recent_turn_count, 2);
    assert_eq!(proj.valid_ttft_turn_count, 2);
    let ser_proj = serde_json::to_value(&proj).unwrap();
    assert!(ser_proj.get("recent_turns").is_none());
    assert_eq!(ser_proj["recent_turn_count"], 2);
    assert_eq!(ser_proj["valid_ttft_turn_count"], 2);
}

#[test]
fn suspended_session_and_usage_summary_roundtrip() {
    let legacy_session: SessionRecord = serde_json::from_value(json!({
        "session_id": "s-legacy",
        "agent": "claude",
        "state": "idle",
        "state_since_ms": 1,
        "last_event_ms": 2,
        "is_subagent": false,
        "subagent_count": 0,
        "active_subagents": 0,
        "unread_inbox": 0,
        "confidence": "exact"
    }))
    .unwrap();
    assert_eq!(legacy_session.resume_id, None);
    assert_eq!(legacy_session.suspended_at_ms, None);
    assert_eq!(legacy_session.recovery, None);
    assert_eq!(legacy_session.service_tier, None);
    assert_eq!(legacy_session.agy_orchestrator, None);
    let legacy_ser = serde_json::to_value(&legacy_session).unwrap();
    assert!(legacy_ser.get("recovery").is_none());
    assert!(legacy_ser.get("service_tier").is_none());
    assert!(legacy_ser.get("agy_orchestrator").is_none());

    let suspended: SessionRecord = SessionRecord {
        state: SessionState::Suspended,
        resume_id: Some("uuid-123".into()),
        suspended_at_ms: Some(1_700_000_000_000),
        ..legacy_session
    };
    let s_val = serde_json::to_value(&suspended).unwrap();
    assert_eq!(s_val["state"], "suspended");
    assert_eq!(s_val["resume_id"], "uuid-123");
    assert_eq!(s_val["suspended_at_ms"], 1_700_000_000_000u64);
    assert_eq!(
        serde_json::from_value::<SessionRecord>(s_val).unwrap(),
        suspended
    );

    let mut by_agent = BTreeMap::new();
    by_agent.insert(
        "claude".to_string(),
        TokenUsageTotals::from_counts(1_000, 200, 800),
    );
    let summary = UsageSummaryResponse {
        days: 14,
        tz_offset: "+08:00".into(),
        today_date: "2026-11-27".into(),
        today: TokenUsageTotals::from_counts(1_000, 200, 800),
        last_7_days: TokenUsageTotals::from_counts(5_000, 1_000, 4_000),
        last_30_days: TokenUsageTotals::from_counts(10_000, 2_000, 8_000),
        range_totals: TokenUsageTotals::from_counts(10_000, 2_000, 8_000),
        by_agent_range: by_agent.clone(),
        daily: vec![DailyUsageBucket {
            date: "2026-11-27".into(),
            totals: TokenUsageTotals::from_counts(1_000, 200, 800),
            by_agent,
            session_count: 1,
        }],
        top_sessions: vec![SessionUsageRankItem {
            session_id: SessionId::new("s-1"),
            agent: AgentKind::Claude,
            label: Some("proj-a".into()),
            model: Some("opus".into()),
            active: true,
            totals: TokenUsageTotals::from_counts(1_000, 200, 800),
            last_active_ms: 1_700_000_000_000,
        }],
        updated_ms: 1_700_000_000_000,
    };
    let back: UsageSummaryResponse =
        serde_json::from_str(&serde_json::to_string(&summary).unwrap()).unwrap();
    assert_eq!(back, summary);
}

#[test]
fn migration_commands_and_sse_roundtrip() {
    let preflight = DaemonCommand::MigratePreflight {
        session_id: SessionId::new("s-1"),
        target_host: HostId::new("gpu"),
        target_dir: Some("/srv/work/proj".into()),
        mode: Some("native".into()),
        code_sync: Some("rsync".into()),
    };
    assert_eq!(preflight.name(), "migrate_preflight");
    let preflight_json = serde_json::to_string(&preflight).unwrap();
    let preflight_back: DaemonCommand = serde_json::from_str(&preflight_json).unwrap();
    assert_eq!(preflight_back.name(), "migrate_preflight");

    // Verify `suspend_source` defaults to `true` when omitted on JSON deserialize.
    let migrate_raw = json!({
        "cmd": "migrate_session",
        "session_id": "s-1",
        "target_host": "gpu"
    });
    let migrate_cmd: DaemonCommand = serde_json::from_value(migrate_raw).unwrap();
    assert_eq!(migrate_cmd.name(), "migrate_session");
    match &migrate_cmd {
        DaemonCommand::MigrateSession { suspend_source, .. } => assert!(*suspend_source),
        other => panic!("unexpected command variant: {other:?}"),
    }

    let get_job = DaemonCommand::GetMigrationJob {
        job_id: "mig-01".into(),
    };
    assert_eq!(get_job.name(), "get_migration_job");
    let get_job_back: DaemonCommand =
        serde_json::from_str(&serde_json::to_string(&get_job).unwrap()).unwrap();
    assert_eq!(get_job_back.name(), "get_migration_job");

    let sse = DaemonEvent::Migration {
        seq: 77,
        job: json!({
            "job_id": "mig-01",
            "status": "running",
            "current_stage": "sync_code"
        }),
    };
    assert_eq!(sse.seq(), 77);
    assert_eq!(sse.event_name(), "migration");
    let frame = sse.to_sse_frame().unwrap();
    assert!(
        frame.starts_with("id: 77\nevent: migration\ndata: "),
        "{frame}"
    );
    let sse_back: DaemonEvent =
        serde_json::from_str(frame.lines().nth(2).unwrap().trim_start_matches("data: ")).unwrap();
    assert_eq!(sse_back, sse);
}

#[test]
fn tmux_backup_restore_commands_roundtrip_and_legacy_compat() {
    let backup = DaemonCommand::TmuxBackup {
        force: true,
        host_id: Some("gpu".into()),
        all_hosts: false,
    };
    assert_eq!(backup.name(), "tmux_backup");
    let backup_json = serde_json::to_string(&backup).unwrap();
    let backup_back: DaemonCommand = serde_json::from_str(&backup_json).unwrap();
    assert_eq!(
        serde_json::to_value(&backup_back).unwrap(),
        serde_json::to_value(&backup).unwrap()
    );

    let restore = DaemonCommand::TmuxRestore {
        file: Some("snapshot-1.json".into()),
        restore_agents: Some(true),
        restore_mode: Some("suspended".into()),
        dry_run: true,
        host_id: Some("local".into()),
    };
    assert_eq!(restore.name(), "tmux_restore");
    let restore_json = serde_json::to_string(&restore).unwrap();
    let restore_back: DaemonCommand = serde_json::from_str(&restore_json).unwrap();
    assert_eq!(
        serde_json::to_value(&restore_back).unwrap(),
        serde_json::to_value(&restore).unwrap()
    );

    let list = DaemonCommand::ListTmuxBackups {
        host_id: Some("gpu".into()),
        all_hosts: true,
    };
    assert_eq!(list.name(), "list_tmux_backups");
    let list_json = serde_json::to_string(&list).unwrap();
    let list_back: DaemonCommand = serde_json::from_str(&list_json).unwrap();
    assert_eq!(
        serde_json::to_value(&list_back).unwrap(),
        serde_json::to_value(&list).unwrap()
    );

    // Legacy payloads without newly added optional fields must deserialize cleanly.
    let legacy_backup: DaemonCommand =
        serde_json::from_value(json!({ "cmd": "tmux_backup", "force": true })).unwrap();
    match legacy_backup {
        DaemonCommand::TmuxBackup {
            force,
            host_id,
            all_hosts,
        } => {
            assert!(force);
            assert_eq!(host_id, None);
            assert!(!all_hosts);
        }
        other => panic!("unexpected variant: {other:?}"),
    }

    let legacy_restore: DaemonCommand = serde_json::from_value(json!({
        "cmd": "tmux_restore",
        "file": "latest.json",
        "dry_run": false
    }))
    .unwrap();
    match legacy_restore {
        DaemonCommand::TmuxRestore {
            file,
            restore_agents,
            restore_mode,
            dry_run,
            host_id,
        } => {
            assert_eq!(file.as_deref(), Some("latest.json"));
            assert_eq!(restore_agents, None);
            assert_eq!(restore_mode, None);
            assert!(!dry_run);
            assert_eq!(host_id, None);
        }
        other => panic!("unexpected variant: {other:?}"),
    }

    let legacy_list: DaemonCommand =
        serde_json::from_value(json!({ "cmd": "list_tmux_backups" })).unwrap();
    match legacy_list {
        DaemonCommand::ListTmuxBackups { host_id, all_hosts } => {
            assert_eq!(host_id, None);
            assert!(!all_hosts);
        }
        other => panic!("unexpected variant: {other:?}"),
    }
}

#[test]
fn memory_protocol_records_roundtrip() {
    let rec = MemoryRecord {
        id: "mem-01".into(),
        scope: MemoryScope::Project,
        project: Some("workflow".into()),
        title: "Remote build rule".into(),
        content: "Use ./scripts/remote-build.sh verify".into(),
        tags: vec!["build".into(), "mac-xiling".into()],
        source: MemorySource::Mcp,
        source_agent: Some(AgentKind::Agy),
        source_host: Some("mac-xiling".into()),
        source_path: None,
        source_hash: Some("deadbeef".into()),
        source_mtime_ms: 0,
        sync_locked: false,
        pinned: true,
        archived: false,
        created_ms: 1_700_000_000_000,
        updated_ms: 1_700_000_000_100,
        last_accessed_ms: 1_700_000_000_200,
    };
    let val = serde_json::to_value(&rec).unwrap();
    assert_eq!(val["scope"], "project");
    assert_eq!(val["source"], "mcp");
    assert_eq!(val["source_agent"], "agy");
    assert_eq!(serde_json::from_value::<MemoryRecord>(val).unwrap(), rec);

    let req: MemoryImportApplyRequest = serde_json::from_value(json!({})).unwrap();
    assert!(req.candidate_ids.is_empty());
    assert!(!req.overwrite_updated);
}

#[test]
fn cross_host_handoff_and_inspection_payloads_roundtrip() {
    let list_hosts = ListHostsResponse {
        hosts: vec![HostListItem {
            host: HostRecord {
                id: HostId::new("peer-a"),
                display_name: "Peer A".into(),
                kind: HostKind::Peer,
                status: HostStatus::Online,
                active_endpoint: Some("http://10.0.0.2:4132".into()),
                last_seen_ms: Some(1_700_000_000_000),
                error: None,
                session_count: 2,
                rtt_ms: Some(12),
                sync_ms: Some(30),
                next_retry_ms: None,
                retry_paused: false,
                has_ssh_target: false,
                auto_suspend_idle_mins: Some(20),
                available_agents: vec![],
            },
            known_projects: vec!["/srv/repo".into()],
            skills_summary: Some(HostSkillsSummary {
                count: 2,
                names: vec!["codex-subagent".into(), "nature-writing".into()],
                scanned_ms: Some(1_700_000_000_500),
            }),
        }],
        agent_policies: BTreeMap::from([(
            "codex".into(),
            AgentHostPolicyInfo {
                default_host: Some("peer-a".into()),
                allowed_hosts: vec!["local".into(), "peer-a".into()],
            },
        )]),
        syncs: vec![HostSyncSummary {
            id: "sync-1".into(),
            session_id: SessionId::new("s-1"),
            host_id: HostId::new("peer-a"),
            local_path: "/Users/dev/repo".into(),
            remote_path: "/srv/repo".into(),
            paused_by_suspend: false,
            status: Some("watching".into()),
        }],
    };
    let list_hosts_json = serde_json::to_value(&list_hosts).unwrap();
    assert_eq!(list_hosts_json["hosts"][0]["id"], "peer-a");
    assert_eq!(
        serde_json::from_value::<ListHostsResponse>(list_hosts_json).unwrap(),
        list_hosts
    );

    let files = SessionFilesResponse {
        session_id: SessionId::new("peer-a:s-1"),
        host_id: "peer-a".into(),
        is_remote: true,
        root: Some("/srv/repo".into()),
        query: String::new(),
        grep: Some("fn main".into()),
        total_indexed: 1,
        truncated: false,
        source: "remote_grep".into(),
        items: vec![],
        matches: vec![SessionGrepMatch {
            path: "src/main.rs".into(),
            line: 1,
            text: "fn main() {}".into(),
        }],
    };
    assert_eq!(
        serde_json::from_value::<SessionFilesResponse>(serde_json::to_value(&files).unwrap())
            .unwrap(),
        files
    );

    let read_resp = SessionFileReadResponse {
        session_id: SessionId::new("peer-a:s-1"),
        host_id: "peer-a".into(),
        path: "src/main.rs".into(),
        canonical_path: "/srv/repo/src/main.rs".into(),
        line_start: 1,
        line_end: 1,
        total_lines: Some(10),
        total_bytes: Some(128),
        truncated: false,
        content: "fn main() {}".into(),
    };
    assert_eq!(
        serde_json::from_value::<SessionFileReadResponse>(
            serde_json::to_value(&read_resp).unwrap()
        )
        .unwrap(),
        read_resp
    );

    let diff_resp = SessionGitDiffResponse {
        session_id: "peer-a:s-1".into(),
        host_id: "peer-a".into(),
        is_git_repo: true,
        repo_root: Some("/srv/repo".into()),
        branch: Some("main".into()),
        summary: SessionGitDiffSummary {
            files_changed: 1,
            insertions: 2,
            deletions: 1,
        },
        files: vec![SessionGitDiffFile {
            path: "src/main.rs".into(),
            old_path: None,
            status: "modified".into(),
            insertions: 2,
            deletions: 1,
            binary: false,
            truncated: false,
            hunks: vec![],
        }],
        truncated: false,
    };
    assert_eq!(
        serde_json::from_value::<SessionGitDiffResponse>(serde_json::to_value(&diff_resp).unwrap())
            .unwrap(),
        diff_resp
    );

    let packet = HandoffPacket {
        v: PROTO_VERSION,
        id: HandoffId::new("H-1"),
        pipeline_id: None,
        from: AuthorRef {
            agent: AgentKind::Claude,
            session_id: SessionId::new("s-from"),
            model: None,
        },
        to: HandoffTarget {
            session_id: Some(SessionId::new("s-to")),
            ..Default::default()
        },
        intent: HandoffIntent::Review,
        mode: AccessMode::ReadOnly,
        repo: None,
        summary: "check patch".into(),
        body_md: "body".into(),
        self_test: None,
        todo: vec![],
        refs: vec![],
        diff: Some(HandoffDiffAttachment {
            stat: Some("1 file changed".into()),
            patch: Some("+fn ok() {}".into()),
            truncated: false,
        }),
        status: HandoffStatus::Delivered,
        created_ms: 100,
        updated_ms: Some(200),
    };
    let deliver_req = PeerHandoffDeliverRequest {
        target_session_id: SessionId::new("s-to"),
        packet: packet.clone(),
        inbox_item: InboxItem {
            id: "H-1".into(),
            kind: InboxKind::Handoff,
            from: Some(packet.from.clone()),
            created_ms: 100,
            title: "check patch".into(),
            body_md: "body".into(),
            stage: None,
            artifact: None,
            handoff_id: Some(HandoffId::new("H-1")),
            review_id: None,
        },
        wake_line: Some("starfane: read_inbox".into()),
    };
    assert_eq!(
        serde_json::from_value::<PeerHandoffDeliverRequest>(
            serde_json::to_value(&deliver_req).unwrap()
        )
        .unwrap(),
        deliver_req
    );

    let status_entry = HandoffStatusEntry {
        status: HandoffStatus::Acked,
        updated_ms: 250,
    };
    assert_eq!(
        serde_json::from_value::<HandoffStatusEntry>(serde_json::to_value(status_entry).unwrap())
            .unwrap(),
        status_entry
    );
}
