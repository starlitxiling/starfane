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
pub const MCP_TOOL_NAMES: [&str; 14] = [
    "list_sessions",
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

/// The 10 MCP tools (`tools/list` payload entries), in [`MCP_TOOL_NAMES`] order.
pub fn mcp_tool_schemas() -> Value {
    let tools = vec![
        tool(
            "list_sessions",
            "List live agent sessions known to starfane (session_id, agent, model, state, pane, tmux_target, cwd, host_id, pipeline stage). Call this FIRST whenever the user asks to hand off, forward context to, consult, or review with another agent/model (e.g. carbon, neon, claude, opus, codex, agy) so you can target its session_id directly instead of asking the user to copy-paste.",
            json!({
                "project": string_desc("Git root path or project name filter."),
                "include_subagents": boolean()
            }),
            &[],
        ),
        tool(
            "create_handoff",
            "Deliver work, incident context, or a review request directly to another agent session via starfane — NEVER tell the user to copy-paste to another agent when you can call this tool. First find a live (non-suspended) target via list_sessions (or launch one with spawn_session), then pass its session_id in 'to'. Starfane stores body_md and wakes the target pane with a pointer. Pipeline implement->review stages require self_test; ad-hoc cross-agent reviews do not.",
            json!({
                "to": {
                    "type": "object",
                    "properties": {
                        "session_id": string(),
                        "pane": string_desc("tmux pane id, e.g. %12"),
                        "agent": str_enum(&["claude", "codex", "agy"]),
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
            "Acknowledge a handoff (acked = started, done = finished).",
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
            "Spawn a live interactive coding-agent session (claude, codex, or agy) in a tmux window when no suitable live session exists in list_sessions, returning session_id, pane_id, tmux_target, tmux_label, agent, model, effort, and cwd so you can immediately collaborate via create_handoff.",
            json!({
                "agent": {
                    "type": "string",
                    "enum": ["claude", "codex", "agy"],
                    "description": "Coding agent CLI to launch interactively."
                },
                "host_id": string_desc("Optional target host id ('local' or a configured [[nodes]] id); defaults to 'local'."),
                "model": string_desc("Optional model id (e.g. 'gpt-6.2-astra', 'gemini-4-carbon', 'opus')."),
                "effort": {
                    "type": "string",
                    "enum": ["low", "medium", "high", "xhigh", "max"],
                    "description": "Optional reasoning effort level."
                },
                "project_root": string_desc("Optional working directory or project name; defaults to caller's cwd or ~/.agent_session."),
                "tmux_session": string_desc("Optional tmux session group name (defaults to 'agent-session')."),
                "name": string_desc("Optional tmux window name (auto-numbered '<agent>-<N>' when omitted)."),
                "prompt": string_desc("Optional single-line initial prompt passed on interactive launch."),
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
