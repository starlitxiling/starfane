//! MCP tool definitions (contracts §7.3): names, descriptions and JSON Schemas.
//!
//! `starfane mcp` serves exactly these via `tools/list`; the snapshot test in
//! `tests/mcp_schemas.rs` guards against accidental drift.

use serde_json::{json, Value};

/// MCP protocol versions the hand-rolled server echoes back.
pub const MCP_PROTOCOL_VERSIONS: [&str; 3] = ["2024-11-05", "2025-03-26", "2025-06-18"];
/// Version returned when the client requests an unsupported one.
pub const MCP_LATEST_PROTOCOL_VERSION: &str = "2025-06-18";

/// Tool names in `tools/list` order.
pub const MCP_TOOL_NAMES: [&str; 18] = [
    "list_sessions",
    "list_hosts",
    "session_files",
    "read_session_file",
    "session_git_diff",
    "create_handoff",
    "read_inbox",
    "ack_handoff",
    "submit_review",
    "submit_falsifier_verdict",
    "submit_triage",
    "report_milestone",
    "start_pipeline",
    "spawn_session",
    "memory_search",
    "memory_save",
    "memory_update",
    "memory_forget",
];

/// Pick the protocol version to answer `initialize` with.
pub fn negotiate_protocol_version(requested: Option<&str>) -> &'static str {
    requested
        .and_then(|r| MCP_PROTOCOL_VERSIONS.iter().copied().find(|v| *v == r))
        .unwrap_or(MCP_LATEST_PROTOCOL_VERSION)
}

fn string() -> Value {
    json!({"type": "string"})
}
fn string_desc(d: &str) -> Value {
    json!({"type": "string", "description": d})
}
fn boolean() -> Value {
    json!({"type": "boolean"})
}
fn boolean_desc(d: &str) -> Value {
    json!({"type": "boolean", "description": d})
}
fn line() -> Value {
    json!({"type": "integer", "minimum": 1})
}
fn str_enum(values: &[&str]) -> Value {
    json!({"type": "string", "enum": values})
}
fn string_array() -> Value {
    json!({"type": "array", "items": {"type": "string"}})
}
fn array_of(items: Value) -> Value {
    json!({"type": "array", "items": items})
}
fn confidence() -> Value {
    json!({"type": "number", "minimum": 0.0, "maximum": 1.0})
}
fn from_session() -> Value {
    string_desc("Optional explicit caller session id; overrides the cached identity.")
}

fn stage_enum() -> Value {
    str_enum(&[
        "plan",
        "implement",
        "test_review",
        "report",
        "triage",
        "deep",
    ])
}

fn severity_enum() -> Value {
    str_enum(&["blocker", "major", "minor", "nit"])
}

fn code_ref() -> Value {
    json!({
        "type": "object",
        "properties": {"file": string(), "line": line(), "note": string()},
        "required": ["file", "line"]
    })
}

fn evidence_quote() -> Value {
    json!({
        "type": "object",
        "properties": {
            "file": string(),
            "line_start": line(),
            "line_end": line(),
            "quote": string_desc("Verbatim lines copied from the file at the reviewed commit.")
        },
        "required": ["file", "line_start", "line_end", "quote"]
    })
}

fn evidence_ref() -> Value {
    json!({
        "oneOf": [
            {
                "type": "object",
                "properties": {
                    "type": {"const": "code"},
                    "file": string(),
                    "line_start": line(),
                    "line_end": line(),
                    "quote": string()
                },
                "required": ["type", "file", "line_start", "line_end", "quote"]
            },
            {
                "type": "object",
                "properties": {
                    "type": {"const": "log"},
                    "path": string_desc("Log file path, relative to repo root or absolute."),
                    "line": line(),
                    "quote": string_desc("Verbatim log text.")
                },
                "required": ["type", "path", "quote"]
            }
        ]
    })
}

fn test_run() -> Value {
    json!({
        "type": "object",
        "properties": {
            "cmd": string(),
            "outcome": str_enum(&["pass", "fail", "not_run"]),
            "output_tail": string_desc("Last ≤2000 chars of output.")
        },
        "required": ["cmd", "outcome"]
    })
}

fn stage_ref() -> Value {
    json!({
        "type": "object",
        "properties": {"pipeline_id": string(), "stage": stage_enum()},
        "required": ["pipeline_id", "stage"]
    })
}

fn review_finding() -> Value {
    json!({
        "type": "object",
        "properties": {
            "id": string_desc("Leave empty; assigned by starfane."),
            "category": str_enum(&["correctness", "concurrency", "security", "perf", "api", "style"]),
            "severity": severity_enum(),
            "confidence": confidence(),
            "claim": string_desc("One falsifiable sentence."),
            "location": {
                "type": "object",
                "properties": {
                    "file": string(), "line_start": line(), "line_end": line(), "symbol": string()
                },
                "required": ["file", "line_start", "line_end"]
            },
            "evidence": json!({"type": "array", "items": evidence_quote(), "minItems": 1}),
            "trigger_path": array_of(code_ref()),
            "preconditions": string(),
            "checked_guards": array_of(code_ref()),
            "observable_impact": string(),
            "verification_method": str_enum(&["code_trace", "static_check", "repro_test"]),
            "repro": {
                "type": "object",
                "properties": {"kind": str_enum(&["test", "input", "none"]), "content": string()},
                "required": ["kind"]
            },
            "suggested_fix": string()
        },
        "required": [
            "category", "severity", "confidence", "claim", "location", "evidence",
            "verification_method"
        ]
    })
}

fn review_report() -> Value {
    json!({
        "type": "object",
        "description": "review.v1 (header may be omitted). Zero findings with checked_areas is a valid, encouraged result.",
        "properties": {
            "depth": str_enum(&["D0", "D1", "D2", "D3"]),
            "base": string_desc("Base commit of the reviewed range."),
            "head": string_desc("Reviewed commit; evidence is verified against this tree."),
            "scope_files": string_array(),
            "checked_areas": string_array(),
            "findings": array_of(review_finding()),
            "summary": string()
        },
        "required": ["depth", "base", "head"]
    })
}

fn plan_doc() -> Value {
    json!({
        "type": "object",
        "description": "plan.v1 (header may be omitted).",
        "properties": {
            "goal": string(),
            "design_md": string(),
            "tasks": {
                "type": "array",
                "minItems": 1,
                "items": {
                    "type": "object",
                    "properties": {"id": string(), "title": string(), "files": string_array()},
                    "required": ["id", "title"]
                }
            },
            "acceptance": json!({"type": "array", "items": string(), "minItems": 1}),
            "test_plan": json!({"type": "array", "items": string(), "minItems": 1}),
            "risks": string_array(),
            "native_strategy": str_enum(&["swarm", "boost", "teamwork", "subagents"])
        },
        "required": ["goal", "design_md", "tasks", "acceptance", "test_plan"]
    })
}

fn triage_report() -> Value {
    json!({
        "type": "object",
        "description": "triage.v1 (header may be omitted). Every conclusion is a hypothesis, never a confirmed root cause.",
        "properties": {
            "symptom": string(),
            "hypotheses": {
                "type": "array",
                "minItems": 1,
                "maxItems": 2,
                "items": {
                    "type": "object",
                    "properties": {
                        "kind": {"const": "hypothesis"},
                        "claim": string(),
                        "confidence": confidence(),
                        "evidence_refs": json!({"type": "array", "items": evidence_ref(), "minItems": 1}),
                        "how_to_confirm": string()
                    },
                    "required": ["claim", "confidence", "evidence_refs", "how_to_confirm"]
                }
            },
            "mitigation": string(),
            "probes": string_array(),
            "elapsed_secs": json!({"type": "integer", "minimum": 0})
        },
        "required": ["symptom", "hypotheses"]
    })
}

fn rca_report() -> Value {
    json!({
        "type": "object",
        "description": "rca.v1 (header may be omitted).",
        "properties": {
            "triage_id": string(),
            "root_cause": {
                "type": "object",
                "properties": {
                    "claim": string(),
                    "trigger_path": array_of(code_ref()),
                    "evidence": array_of(evidence_ref())
                },
                "required": ["claim", "trigger_path", "evidence"]
            },
            "repro_before": test_run(),
            "repro_note": string(),
            "fix": {
                "type": "object",
                "properties": {"branch": string(), "commit": string(), "files": string_array()},
                "required": ["branch", "files"]
            },
            "verification_after": test_run(),
            "regression": array_of(test_run()),
            "ruled_out": array_of(json!({
                "type": "object",
                "properties": {"hypothesis": string(), "evidence": array_of(evidence_ref())},
                "required": ["hypothesis", "evidence"]
            }))
        },
        "required": ["root_cause", "repro_before"]
    })
}

fn final_report() -> Value {
    json!({
        "type": "object",
        "description": "report.v1 (header may be omitted).",
        "properties": {
            "summary_md": string(),
            "changes": string_array(),
            "decisions": string_array(),
            "follow_ups": string_array(),
            "doc_path": string()
        },
        "required": ["summary_md"]
    })
}

fn tool(name: &str, description: &str, properties: Value, required: &[&str]) -> Value {
    json!({
        "name": name,
        "description": description,
        "inputSchema": {
            "type": "object",
            "properties": properties,
            "required": required
        }
    })
}

/// The 18 MCP tools (`tools/list` payload entries), in [`MCP_TOOL_NAMES`] order.
pub fn mcp_tool_schemas() -> Value {
    let tools = vec![
        tool(
            "list_sessions",
            "List live agent sessions known to starfane (session_id, agent, model, state, pane, tmux_target, cwd, git_root, host_id, pipeline stage). Call this FIRST whenever the user asks to hand off, forward context to, consult, or review with another agent/model (e.g. claude, codex, agy, opus, sonnet, gpt-5) so you can target its session_id directly instead of asking the user to copy-paste. Use list_hosts to discover configured hosts (including offline or sessionless nodes), agent routing policies, and active file sync mappings.",
            json!({
                "project": string_desc("Git root path, repo name, or project basename filter (matches across host OS path layouts)."),
                "host_id": string_desc("Optional host id filter (e.g. 'local' or a node id from list_hosts)."),
                "include_subagents": boolean()
            }),
            &[],
        ),
        tool(
            "list_hosts",
            "List configured hosts/nodes known to starfane ('local' and configured ssh/peer/bridge nodes) with status, session counts, known project roots, optional [agents] host routing policies, and active Mutagen file sync mappings. Call this before spawn_session on another host or when checking cross-host workspace paths.",
            json!({
                "include_policies": json!({
                    "type": "boolean",
                    "default": true,
                    "description": "Include configured [agents.<kind>] default_host and allowed_hosts routing policies."
                }),
                "include_syncs": json!({
                    "type": "boolean",
                    "default": true,
                    "description": "Include active Mutagen local-to-remote directory sync mappings."
                })
            }),
            &[],
        ),
        tool(
            "session_files",
            "List or search files inside a target session's workspace (git_root or cwd) across local, ssh, peer, or bridge hosts. Omit 'grep' for ranked filename/path matching; provide 'grep' for bounded literal (default) or regex code search inside the workspace. Use this instead of asking users to SSH or paste remote files.",
            json!({
                "session_id": string_desc("Target session id (from list_sessions)."),
                "query": string_desc("Optional filename/path filter when listing files (ignored when grep is set)."),
                "grep": string_desc("Optional code search pattern inside the workspace (literal fixed-string by default; set regex=true for regular expressions)."),
                "regex": boolean_desc("Interpret 'grep' as a regular expression instead of a literal fixed string (default false)."),
                "path_prefix": string_desc("Optional relative subdirectory or file prefix within the workspace to scope listing or grep."),
                "limit": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 200,
                    "description": "Maximum number of file items or grep matches to return (1-200)."
                }
            }),
            &["session_id"],
        ),
        tool(
            "read_session_file",
            "Read a bounded text file or line range from a target session's workspace (local, ssh, peer, or bridge). Paths are strictly confined to the target session's git_root or cwd; binary files and sensitive credential paths are rejected.",
            json!({
                "session_id": string_desc("Target session id (from list_sessions)."),
                "path": string_desc("File path relative to the session workspace root (or an absolute path inside it); optional '#L10-L20' suffix is accepted."),
                "line_start": {
                    "type": "integer",
                    "minimum": 1,
                    "description": "1-based starting line number (inclusive)."
                },
                "line_end": {
                    "type": "integer",
                    "minimum": 1,
                    "description": "1-based ending line number (inclusive)."
                },
                "max_bytes": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 131072,
                    "description": "Maximum UTF-8 bytes to return for the selected line slice (capped at 131072)."
                }
            }),
            &["session_id", "path"],
        ),
        tool(
            "session_git_diff",
            "Inspect read-only git status and unified diff for a target session's workspace (local, ssh, peer, or bridge). Set stat_only=true for a compact changed-file summary before drilling into specific files or hunks.",
            json!({
                "session_id": string_desc("Target session id (from list_sessions)."),
                "file": string_desc("Optional relative file path within the repository to inspect."),
                "context": {
                    "type": "integer",
                    "minimum": 0,
                    "maximum": 20,
                    "description": "Unified diff context lines (0-20, default 3)."
                },
                "stat_only": boolean_desc("When true, omit diff hunks and return only file-level status and insertion/deletion stats.")
            }),
            &["session_id"],
        ),
        tool(
            "create_handoff",
            "Deliver work, incident context, or a review request directly to another agent session via starfane (including across hosts) — NEVER tell the user to copy-paste to another agent when you can call this tool. For code/doc reviews or checks (intent='review'), ALWAYS spawn a brand-new zero-context session in 'starfane-sessions' via spawn_session(reuse_idle=false) first and pass that new session_id in 'to' — NEVER hijack an existing human-owned session (if the spawned session hits login/trust approval, report it to the user instead of rerouting to another session). Cross-host sessions do not share your local filesystem: cite repo-relative paths/lines, set include_diff=true when helpful, or let the recipient inspect files via session_files / read_session_file / session_git_diff. Pipeline implement->review stages require self_test; ad-hoc cross-agent reviews do not.",
            json!({
                "to": {
                    "type": "object",
                    "properties": {
                        "session_id": string(),
                        "pane": string_desc("tmux pane id, e.g. %12"),
                        "agent": str_enum(&["claude", "codex", "agy", "dsh"]),
                        "stage": stage_ref()
                    }
                },
                "intent": str_enum(&["review", "implement", "continue", "ask", "fyi"]),
                "mode": str_enum(&["read_only", "write"]),
                "summary": json!({"type": "string", "maxLength": 500}),
                "body_md": string(),
                "todo": string_array(),
                "refs": string_array(),
                "self_test": test_run(),
                "include_diff": boolean_desc("When true, attach a bounded git diff summary and patch from the caller's workspace (secrets excluded)."),
                "allow_cross_project": boolean_desc("Default false. Keep false for code reviews and same-project work (never commandeer a human session in an unrelated project; call spawn_session instead). Set true ONLY when the user explicitly asked to contact a session in another repository."),
                "allow_human_session": boolean_desc("Default false. Reviews/checks (intent='review') must target a newly spawned 'starfane-sessions' worker, NEVER the user's own sessions outside 'starfane-sessions'. Set true ONLY when the user explicitly named that exact existing window/pane/session."),
                "from_session": from_session()
            }),
            &["to", "intent", "mode", "summary", "body_md"],
        ),
        tool(
            "read_inbox",
            "Fetch handoffs, tasks, messages, and review requests addressed to this session. Call immediately whenever notified by a 'starfane:' handoff pointer.",
            json!({
                "mark_delivered": json!({"type": "boolean", "default": true}),
                "from_session": from_session()
            }),
            &[],
        ),
        tool(
            "ack_handoff",
            "Acknowledge a handoff (acked = started, done = finished). Note: to send a reply/report back and wake the sender, call create_handoff(to={session_id: sender}) first; if you pass a substantive report in note with status='done' without a prior reply handoff, Starfane automatically forwards it as a callback handoff to the sender.",
            json!({
                "handoff_id": string(),
                "status": str_enum(&["acked", "done"]),
                "note": string(),
                "from_session": from_session()
            }),
            &["handoff_id", "status"],
        ),
        tool(
            "submit_review",
            "Submit a review.v1 report. Every finding needs verbatim evidence; quotes are mechanically verified against the head commit and fabricated ones are rejected.",
            json!({"review": review_report(), "from_session": from_session()}),
            &["review"],
        ),
        tool(
            "submit_falsifier_verdict",
            "As falsifier, record your attempt to disprove a finding. 'disproved' requires verbatim counter_evidence; without it the verdict becomes needs_human.",
            json!({
                "review_id": string(),
                "finding_id": string(),
                "verdict": str_enum(&["confirmed", "needs_human", "downgraded", "disproved"]),
                "to": severity_enum(),
                "rationale": string(),
                "counter_evidence": array_of(evidence_quote()),
                "from_session": from_session()
            }),
            &["review_id", "finding_id", "verdict", "rationale"],
        ),
        tool(
            "submit_triage",
            "Submit Phase A fast-triage results (triage.v1): at most 2 evidence-backed hypotheses plus mitigation.",
            json!({"triage": triage_report(), "from_session": from_session()}),
            &["triage"],
        ),
        tool(
            "report_milestone",
            "Report a stage milestone: plan (plan.v1), rca (rca.v1), final_report (report.v1), or a progress note.",
            json!({
                "kind": str_enum(&["plan", "rca", "final_report", "progress"]),
                "plan": plan_doc(),
                "rca": rca_report(),
                "report": final_report(),
                "text": string_desc("Required for kind=progress."),
                "notify_human": boolean(),
                "from_session": from_session()
            }),
            &["kind"],
        ),
        tool(
            "start_pipeline",
            "Start a Feature or Debug pipeline from the user's words. Pass the user's phrasing in utterance (e.g. 'plan with claude, implement with codex, review with agy /swarm'); bindings use shorthand '<agent>[:<model>][@<effort>][ /<native>]'. The human must confirm before anything runs.",
            json!({
                "playbook": str_enum(&["feature", "debug"]),
                "goal": string(),
                "utterance": string(),
                "bindings": {
                    "type": "object",
                    "description": "Stage name -> binding shorthand.",
                    "additionalProperties": string()
                },
                "project_root": string(),
                "from_session": from_session()
            }),
            &["goal"],
        ),
        tool(
            "spawn_session",
            "Spawn a live interactive coding-agent session (claude, codex, agy, or dsh) in the dedicated 'starfane-sessions' tmux session group. For code/doc reviews, audits, or blind checks, ALWAYS leave reuse_idle=false (the default) so a brand-new zero-context session is created in 'starfane-sessions' (never reuse or hijack the user's own sessions). Use list_hosts to inspect available hosts, [agents] routing policies, and synced project paths; note that remote hosts have separate filesystems from your local cwd. Newly spawned windows default to auto-managed lifecycle (idle auto-suspend / per-host LRU cap).",
            json!({
                "agent": {
                    "type": "string",
                    "enum": ["claude", "codex", "agy", "dsh"],
                    "description": "Coding agent CLI to launch interactively."
                },
                "host_id": string_desc("Optional target host id ('local' or a node id from list_hosts); when omitted, routes via [agents.<kind>].default_host or 'local'."),
                "model": string_desc("Optional model id (e.g. 'opus', 'sonnet', 'gpt-5', 'gemini-2.5-pro')."),
                "effort": {
                    "type": "string",
                    "enum": ["low", "medium", "high", "xhigh", "max", "ultra"],
                    "description": "Optional reasoning effort level."
                },
                "service_tier": {
                    "type": "string",
                    "enum": ["default", "fast", "priority", "ultrafast"],
                    "description": "Optional Codex service tier override ('fast'/'priority' = 2x speed, 'ultrafast' = lowest latency on supported models)."
                },
                "project_root": string_desc("Optional working directory on the target host or project name (local paths are mapped through active syncs when available); defaults to caller's cwd on local or ~/.agent_session on remote hosts."),
                "tmux_session": string_desc("Optional tmux session group name (defaults to 'starfane-sessions')."),
                "name": string_desc("Optional tmux window name (auto-numbered '<agent>-<N>' when omitted)."),
                "prompt": string_desc("Optional single-line initial prompt passed on interactive launch."),
                "reuse_idle": boolean_desc("When true and `prompt` is omitted, reuse a matching awake idle session instead of opening a new window."),
                "from_session": from_session()
            }),
            &["agent"],
        ),
        tool(
            "memory_search",
            "Search shared cross-agent memories (Claude Code, Codex, AGY) stored in starfane.db using FTS5 full-text search (supports Chinese & English) plus scope/project/tag filters. Omit `query` to list top pinned/recent memories.",
            json!({
                "query": string_desc("Optional full-text query (Chinese or English keywords/phrases)."),
                "scope": {
                    "type": "string",
                    "enum": ["global", "project", "note"],
                    "description": "Optional scope filter: 'global', 'project', or 'note'."
                },
                "project": string_desc("Optional project filter (returns matching project entries plus pinned/global context when relevant)."),
                "tag": string_desc("Optional exact tag filter."),
                "include_archived": boolean(),
                "limit": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 50,
                    "description": "Maximum number of hits to return (1-50, default 20)."
                },
                "from_session": from_session()
            }),
            &[],
        ),
        tool(
            "memory_save",
            "Save or upsert a shared cross-agent memory into starfane.db so Claude Code, Codex, and AGY can all retrieve it. Deduplicates identical content or matching (scope, project, title).",
            json!({
                "title": string_desc("Concise memory title."),
                "content": string_desc("Markdown body of the memory (rules, architecture facts, pitfalls, decisions)."),
                "scope": {
                    "type": "string",
                    "enum": ["global", "project", "note"],
                    "description": "Memory layer: 'global', 'project', or 'note' (defaults to 'project' when project is known, else 'note')."
                },
                "project": string_desc("Optional project name/repo; inferred from caller session cwd when omitted for project/note scopes."),
                "tags": string_array(),
                "pinned": boolean(),
                "from_session": from_session()
            }),
            &["title", "content"],
        ),
        tool(
            "memory_update",
            "Update fields, tags, scope, pinned flag, or archived status of an existing unified memory in starfane.db by id.",
            json!({
                "id": string_desc("Target memory record id (e.g. 'mem-...')."),
                "title": string_desc("Updated title."),
                "content": string_desc("Updated Markdown content."),
                "scope": {
                    "type": "string",
                    "enum": ["global", "project", "note"],
                    "description": "Updated memory scope."
                },
                "project": string_desc("Updated project name (pass empty string to clear)."),
                "tags": string_array(),
                "pinned": boolean(),
                "archived": boolean(),
                "from_session": from_session()
            }),
            &["id"],
        ),
        tool(
            "memory_forget",
            "Archive (soft-delete by default) or permanently remove a shared memory entry in starfane.db by id.",
            json!({
                "id": string_desc("Target memory record id."),
                "hard_delete": boolean(),
                "from_session": from_session()
            }),
            &["id"],
        ),
    ];
    Value::Array(tools)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn negotiation() {
        assert_eq!(negotiate_protocol_version(Some("2025-03-26")), "2025-03-26");
        assert_eq!(negotiate_protocol_version(Some("1999-01-01")), "2025-06-18");
        assert_eq!(negotiate_protocol_version(None), "2025-06-18");
    }

    #[test]
    fn names_match_constant() {
        let tools = mcp_tool_schemas();
        let names: Vec<&str> = tools
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, MCP_TOOL_NAMES);
    }
}
