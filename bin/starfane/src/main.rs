//! `starfane` — single binary: hook emitter, daemon, MCP server and human CLI.
//!
//! `starfane emit` is matched before anything else so the hook hot path never
//! builds a tokio runtime or parses clap (contracts §2, §8).

mod cli;
mod dsh_session;
mod logger;
mod service;

use starfane_proto::{is_valid_custom_agent_id, AgentKind};
use std::io::Write;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("emit") {
        std::process::exit(emit_main(&args[2..]));
    }
    std::process::exit(cli::run());
}

/// `starfane emit --agent <a> [--event <E>]` — never fails the host agent.
fn emit_main(args: &[String]) -> i32 {
    let mut raw_agent: Option<String> = None;
    let mut event: Option<String> = None;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--agent" => raw_agent = it.next().cloned(),
            "--event" => event = it.next().cloned(),
            other => {
                if let Some(v) = other.strip_prefix("--agent=") {
                    raw_agent = Some(v.to_string());
                } else if let Some(v) = other.strip_prefix("--event=") {
                    event = Some(v.to_string());
                }
            }
        }
    }
    if let Some(raw) = raw_agent.as_deref() {
        if let Some(agent) = AgentKind::parse_coding_agent(raw) {
            let stdin = std::io::stdin();
            let stdout = std::io::stdout();
            return starfane_emit::run_emit(agent, event.as_deref(), stdin.lock(), stdout.lock());
        }
        let norm_custom = raw.trim().to_ascii_lowercase();
        if is_valid_custom_agent_id(&norm_custom) {
            let stdin = std::io::stdin();
            let stdout = std::io::stdout();
            return starfane_emit::run_emit_custom(
                &norm_custom,
                event.as_deref(),
                stdin.lock(),
                stdout.lock(),
            );
        }
    }
    // Unknown or invalid agent: print `{}` (harmless for claude/codex, required by agy) and report on stderr.
    let mut out = std::io::stdout();
    let _best_effort = out.write_all(b"{}\n");
    eprintln!(
        "starfane emit: missing or invalid --agent (expected claude|codex|agy|dsh|<custom_id>)"
    );
    0
}
