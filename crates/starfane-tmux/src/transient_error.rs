//! Pure transient API / stream / rate-limit error detection & classification
//! across AGY, Claude Code, and Codex (screen tail & hook/structured error text).

use crate::gate::{
    detect_blocking_startup_prompt, is_agy_empty_mode_placeholder, strip_ansi_escapes,
};
use serde::{Deserialize, Serialize};
use starfane_proto::AgentKind;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransientErrorKind {
    TransientAuth401,
    TransientNotFound404,
    RateLimit429,
    Upstream5xx,
    StreamDisconnect,
    TransientExecutorError,
    CliRuntimeError,
}

impl TransientErrorKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            TransientErrorKind::TransientAuth401 => "transient_auth_401",
            TransientErrorKind::TransientNotFound404 => "transient_not_found_404",
            TransientErrorKind::RateLimit429 => "rate_limit_429",
            TransientErrorKind::Upstream5xx => "upstream_5xx",
            TransientErrorKind::StreamDisconnect => "stream_disconnect",
            TransientErrorKind::TransientExecutorError => "transient_executor_error",
            TransientErrorKind::CliRuntimeError => "cli_runtime_error",
        }
    }

    pub fn zh_label(&self) -> &'static str {
        match self {
            TransientErrorKind::TransientAuth401 => "瞬时认证错误 (401)",
            TransientErrorKind::TransientNotFound404 => "瞬时资源未找到 (404)",
            TransientErrorKind::RateLimit429 => "请求限流 (429)",
            TransientErrorKind::Upstream5xx => "上游服务异常 (5xx)",
            TransientErrorKind::StreamDisconnect => "连接中断",
            TransientErrorKind::TransientExecutorError => "瞬时执行器异常",
            TransientErrorKind::CliRuntimeError => "CLI 运行异常",
        }
    }

    pub fn en_label(&self) -> &'static str {
        match self {
            TransientErrorKind::TransientAuth401 => "Transient auth error (401)",
            TransientErrorKind::TransientNotFound404 => "Transient not-found error (404)",
            TransientErrorKind::RateLimit429 => "Rate limit (429)",
            TransientErrorKind::Upstream5xx => "Upstream service error (5xx)",
            TransientErrorKind::StreamDisconnect => "Stream disconnected",
            TransientErrorKind::TransientExecutorError => "Transient executor error",
            TransientErrorKind::CliRuntimeError => "CLI runtime error",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetectedTransientError {
    pub kind: TransientErrorKind,
    pub fingerprint: String,
    pub summary: String,
    pub auto_retryable: bool,
    /// True when `fingerprint` was derived from a per-request server ID (`Error ID` / `request_id`),
    /// meaning a future distinct failure will carry a different ID.
    pub has_unique_id: bool,
}

/// True for AGY's transient internal routing error when its own `auto` / placeholder
/// resolver briefly fails to map `MODEL_PLACEHOLDER_M*` before recovering on the next turn.
pub fn is_transient_agy_model_placeholder_error(lower: &str) -> bool {
    lower.contains("model_placeholder_")
        && (lower.contains("failed to construct executor")
            || lower.contains("unknown model key")
            || lower.contains("model not found"))
}

/// Hard authentication, billing, permission, or context-limit errors where retrying `continue`
/// would be futile and dangerous; surface them clearly with `auto_retryable = false`.
pub fn is_permanent_non_retryable(lower: &str) -> bool {
    const ALWAYS_PERMANENT: &[&str] = &[
        "invalid_api_key",
        "incorrect api key",
        "api key not valid",
        "api_key_invalid",
        "please run /login",
        "run /login",
        "login required",
        "not logged in",
        "re-authenticate",
        "reauthenticate",
        "refresh token expired",
        "token revoked",
        "account suspended",
        "account disabled",
        "insufficient_quota",
        "billing",
        "credit balance is too low",
        "exceeded your current quota",
        "payment required",
        "permission_denied",
        "code 403",
        "status 403",
        "http 403",
        "context_length_exceeded",
        "maximum context length",
        "prompt is too long",
        "max_invocations",
        "max_token_budget_exceeded",
        "does not exist or you do not have access",
    ];
    if ALWAYS_PERMANENT.iter().any(|p| lower.contains(p)) {
        return true;
    }
    if is_transient_agy_model_placeholder_error(lower) {
        return false;
    }
    const MODEL_CONFIG_PATTERNS: &[&str] = &[
        "model_not_found",
        "invalid model",
        "unknown model",
        "no such model",
    ];
    MODEL_CONFIG_PATTERNS.iter().any(|p| lower.contains(p))
}

/// Classify a structured error message (from hooks like `StopFailure`, AGY `ERROR_MESSAGE`,
/// SSH error tail, or extracted TUI error block) into a recoverable or non-retryable error.
pub fn classify_error_text(agent: AgentKind, text: &str) -> Option<DetectedTransientError> {
    if agent == AgentKind::Shell {
        return None;
    }
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    let normalized = collapse_whitespace(trimmed);
    let lower = normalized.to_ascii_lowercase();

    let is_auth_401 = [
        "unauthenticated (code 401)",
        "request had invalid authentication credentials",
        "api error: 401",
        "api error 401",
        "http 401",
        "status 401",
        "status: 401",
        "code 401",
        "code: 401",
        "unexpected status 401",
        "401 unauthorized",
        "authentication_error",
        "authentication_failed",
        "auth_error",
    ]
    .iter()
    .any(|p| lower.contains(p));

    let is_permanent_auth = [
        "invalid_api_key",
        "incorrect api key",
        "api key not valid",
        "api_key_invalid",
        "please run /login",
        "run /login",
        "login required",
        "not logged in",
        "re-authenticate",
        "reauthenticate",
        "refresh token expired",
        "token revoked",
        "account suspended",
        "account disabled",
        "permission_denied",
        "code 403",
        "status 403",
        "http 403",
    ]
    .iter()
    .any(|p| lower.contains(p));

    let is_rate_limit_429 = [
        "resource_exhausted",
        "code 429",
        "status 429",
        "api error: 429",
        "api error 429",
        "429 too many requests",
        "rate_limit_error",
        "rate limit exceeded",
        "rate_limit",
        "too many requests",
    ]
    .iter()
    .any(|p| lower.contains(p));

    let is_permanent_quota = [
        "insufficient_quota",
        "credit balance is too low",
        "exceeded your current quota",
        "payment required",
        "billing",
    ]
    .iter()
    .any(|p| lower.contains(p));

    let is_upstream_5xx = [
        "code 500",
        "code 502",
        "code 503",
        "code 504",
        "code 529",
        "status 500",
        "status 502",
        "status 503",
        "status 504",
        "status 529",
        "api error: 500",
        "api error: 502",
        "api error: 503",
        "api error: 504",
        "api error: 529",
        "unavailable (code 503)",
        "overloaded_error",
        "api is overloaded",
        "no capacity available",
        "internal server error",
        "bad gateway",
        "service unavailable",
        "gateway timeout",
    ]
    .iter()
    .any(|p| lower.contains(p));

    let is_stream_disconnect = [
        "stream disconnected",
        "tls handshake timeout",
        "connection reset by peer",
        "econnreset",
        "etimedout",
        "socket hang up",
        "unexpected eof",
        "exceeded retry limit",
        "error sending request",
        "deadline_exceeded",
    ]
    .iter()
    .any(|p| lower.contains(p))
        || (lower.contains("streamgeneratecontent")
            && (lower.contains("eof") || lower.contains("timeout") || lower.contains("reset")));

    let is_not_found_404 = [
        "not_found (code 404)",
        "requested entity was not found",
        "api error: 404",
        "api error 404",
        "http 404",
        "status 404",
        "status: 404",
        "code 404",
        "code: 404",
        "unexpected status 404",
        "404 not found",
    ]
    .iter()
    .any(|p| lower.contains(p));

    let kind = if is_auth_401 || is_permanent_auth {
        TransientErrorKind::TransientAuth401
    } else if is_rate_limit_429 || is_permanent_quota {
        TransientErrorKind::RateLimit429
    } else if is_upstream_5xx {
        TransientErrorKind::Upstream5xx
    } else if is_stream_disconnect {
        TransientErrorKind::StreamDisconnect
    } else if is_not_found_404 {
        TransientErrorKind::TransientNotFound404
    } else if is_transient_agy_model_placeholder_error(&lower) {
        TransientErrorKind::TransientExecutorError
    } else if is_permanent_non_retryable(&lower)
        || lower.contains("failed to construct executor")
        || (starts_with_cli_error_prefix(&normalized)
            && extract_error_id_token(&normalized).is_some())
    {
        TransientErrorKind::CliRuntimeError
    } else {
        return None;
    };

    let auto_retryable =
        kind != TransientErrorKind::CliRuntimeError && !is_permanent_non_retryable(&lower);
    let (fingerprint, has_unique_id) = build_error_fingerprint(agent, kind, &normalized);
    let snippet = strip_leading_error_glyph(&normalized);
    let body = truncate_chars(snippet, 190);
    let summary = if auto_retryable {
        truncate_chars(&format!("⚠ {}：{}", kind.zh_label(), body), 240)
    } else if matches!(
        kind,
        TransientErrorKind::TransientAuth401 | TransientErrorKind::RateLimit429
    ) {
        truncate_chars(&format!("🛑 认证/配额错误：{}", body), 240)
    } else {
        truncate_chars(&format!("🛑 CLI 错误：{}", body), 240)
    };

    Some(DetectedTransientError {
        kind,
        fingerprint,
        summary,
        auto_retryable,
        has_unique_id,
    })
}

/// Inspect the captured terminal tail of a pane and return a [`DetectedTransientError`] ONLY when
/// an authentic CLI error banner sits immediately above the idle prompt / footer chrome and the
/// agent is NOT actively working, retrying internally, waiting on a trust/permission prompt, or
/// holding a user draft in the input box.
pub fn detect_tail_transient_error(agent: AgentKind, tail: &str) -> Option<DetectedTransientError> {
    if agent == AgentKind::Shell || tail.trim().is_empty() {
        return None;
    }
    let clean = strip_ansi_escapes(tail);
    if detect_blocking_startup_prompt(agent, &clean).is_some() {
        return None;
    }

    let non_empty: Vec<&str> = clean
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if non_empty.is_empty() {
        return None;
    }

    // Active turn / built-in backoff retry indicators anywhere in bottom 6 non-empty lines -> busy!
    let bottom = &non_empty[non_empty.len().saturating_sub(6)..];
    if bottom.iter().any(|l| is_active_busy_or_retrying_line(l)) {
        return None;
    }

    // Walk upward from bottom past footer chrome, horizontal rules, inline feedback survey,
    // and empty idle prompt. Check inspect_prompt_line BEFORE footer chrome while !saw_empty_prompt
    // so prompts containing placeholder hints (e.g. `(shift+tab to cycle)`) or user drafts never
    // get skipped as footer chrome.
    let mut idx = non_empty.len();
    let mut saw_empty_prompt = false;
    while idx > 0 {
        let line = non_empty[idx - 1];
        if !saw_empty_prompt {
            match inspect_prompt_line(agent, line) {
                Some(true) => {
                    saw_empty_prompt = true;
                    idx -= 1;
                    continue;
                }
                Some(false) => {
                    // Prompt already holds a draft / typed command (e.g. `> continue` or user input).
                    return None;
                }
                None => {}
            }
        }
        if is_horizontal_rule_or_box_edge(line)
            || is_wrapped_tui_footer_line(&non_empty, idx - 1)
            || is_cli_feedback_survey_line(line)
        {
            idx -= 1;
            continue;
        }
        break;
    }

    if idx == 0 {
        return None;
    }

    // Collect up to 8 contiguous error lines immediately above the prompt/footer boundary.
    let mut block_rev: Vec<&str> = Vec::with_capacity(8);
    while idx > 0 && block_rev.len() < 8 {
        let line = non_empty[idx - 1];
        if is_horizontal_rule_or_box_edge(line)
            || is_known_tui_footer_chrome(line)
            || is_agy_timestamped_task_line(trim_box_edges(line))
            || inspect_prompt_line(agent, line).is_some()
            || starts_assistant_or_tool_block(line)
        {
            break;
        }
        let is_prefix = starts_with_cli_error_prefix(line);
        block_rev.push(line);
        idx -= 1;
        // Stop once we reach the opening CLI error banner line so preceding assistant prose
        // cannot bleed into the error summary or fingerprint/retryability classification.
        if is_prefix && !(idx > 0 && starts_with_cli_error_prefix(non_empty[idx - 1])) {
            break;
        }
    }

    if block_rev.is_empty() {
        return None;
    }
    block_rev.reverse();

    // Anti-false-positive guard: at least one line in the contiguous bottom block MUST start with
    // an authentic CLI error banner prefix (prose discussing error strings won't pass this).
    let has_cli_error_prefix = block_rev
        .iter()
        .any(|line| starts_with_cli_error_prefix(line));
    if !has_cli_error_prefix {
        return None;
    }

    let joined = block_rev.join(" ");
    classify_error_text(agent, &joined)
}

/// Detect whether the bottom of terminal output shows AGY's or Claude Code's optional inline
/// feedback survey (`How's the CLI experience so far?` / `How is Claude doing this session?`)
/// where pressing `'0'` dismisses the widget cleanly and restores the input prompt.
pub fn detect_cli_feedback_survey(text: &str) -> bool {
    let clean = strip_ansi_escapes(text);
    let non_empty: Vec<&str> = clean
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if non_empty.is_empty() {
        return false;
    }
    let tail_joined = non_empty[non_empty.len().saturating_sub(12)..]
        .join("\n")
        .to_ascii_lowercase();
    (tail_joined.contains("how's the cli experience so far") && tail_joined.contains("[0] skip"))
        || (tail_joined.contains("how is claude doing this session")
            && tail_joined.contains("0: dismiss"))
}

/// Check that a captured pane tail shows an idle empty prompt with NO blocking startup/permission
/// modal, NO active busy/retrying spinner, and NO user draft inside the input prompt (used both for
/// remote SSH recovery gating and pre-injection sanity verification).
pub fn check_tail_idle_for_recovery_continue(
    agent: AgentKind,
    tail: &str,
) -> Result<(), &'static str> {
    if agent == AgentKind::Shell {
        return Err("shell panes do not support auto-continue");
    }
    let clean = strip_ansi_escapes(tail);
    if let Some(reason) = detect_blocking_startup_prompt(agent, &clean) {
        return Err(reason);
    }
    let non_empty: Vec<&str> = clean
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if non_empty.is_empty() {
        return Err("pane capture is empty");
    }
    let bottom = &non_empty[non_empty.len().saturating_sub(6)..];
    if bottom.iter().any(|l| is_active_busy_or_retrying_line(l)) {
        return Err("agent is actively working or retrying");
    }
    for i in (0..non_empty.len()).rev() {
        let line = non_empty[i];
        match inspect_prompt_line(agent, line) {
            Some(true) => return Ok(()),
            Some(false) => return Err("input box holds a draft"),
            None => {}
        }
        if is_horizontal_rule_or_box_edge(line) || is_wrapped_tui_footer_line(&non_empty, i) {
            continue;
        }
        return Err("cursor area is not a recognised idle prompt");
    }
    Err("cursor area is not a recognised idle prompt")
}

/// True when `reason` was produced by Starfane's heuristic transient error detector.
pub fn is_heuristic_transient_error_reason(reason: Option<&str>) -> bool {
    let Some(t) = reason.map(str::trim) else {
        return false;
    };
    (t.starts_with("⚠ ") || t.starts_with("🛑 "))
        && (t.contains("瞬时认证错误")
            || t.contains("瞬时资源未找到")
            || t.contains("请求限流")
            || t.contains("上游服务异常")
            || t.contains("连接中断")
            || t.contains("瞬时执行器异常")
            || t.contains("CLI 运行异常")
            || t.contains("认证/配额错误")
            || t.contains("CLI 错误"))
}

fn is_braille_spinner_char(c: char) -> bool {
    ('\u{2801}'..='\u{28FF}').contains(&c)
}

/// True when the bottom tail lines show an unambiguous active working/loading/compacting/retrying
/// TUI chrome indicator (so heuristic tail-hash polling will NOT prematurely settle `Working` to `Idle`).
pub fn detect_tail_active_busy(agent: AgentKind, tail: &str) -> bool {
    if agent == AgentKind::Shell || tail.trim().is_empty() {
        return false;
    }
    let clean = strip_ansi_escapes(tail);
    let non_empty: Vec<&str> = clean
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if non_empty.is_empty() {
        return false;
    }
    let bottom = &non_empty[non_empty.len().saturating_sub(8)..];
    bottom.iter().any(|line| {
        let lower = line.to_ascii_lowercase();
        let has_braille_status = line.chars().any(is_braille_spinner_char)
            && line.chars().any(|c| c.is_ascii_alphabetic());
        if has_braille_status {
            return true;
        }
        // Ignore interactive selection/permission footers like `Enter to submit · Esc to cancel`
        // or `↑/↓ Navigate · Enter / 1-3 to confirm · Esc to cancel`.
        if (lower.contains("esc to cancel") || lower.contains("esc cancel"))
            && !(lower.contains("enter to submit")
                || lower.contains("enter submit")
                || lower.contains("enter to confirm")
                || lower.contains("enter confirm")
                || lower.contains("to confirm")
                || lower.contains("enter to select")
                || lower.contains("space to toggle"))
        {
            return true;
        }
        [
            "esc to interrupt",
            "esc / ctrl+c to cancel",
            "ctrl+c to interrupt",
            "compacting conversation",
            "loading...",
            "thinking…",
            "generating...",
            "retrying in ",
        ]
        .iter()
        .any(|p| lower.contains(p))
    })
}

fn is_active_busy_or_retrying_line(line: &str) -> bool {
    if line.chars().any(is_braille_spinner_char) {
        return true;
    }
    let lower = line.to_ascii_lowercase();
    if (lower.contains("esc to cancel") || lower.contains("esc cancel"))
        && (lower.contains("enter to submit")
            || lower.contains("enter submit")
            || lower.contains("enter to confirm")
            || lower.contains("enter confirm")
            || lower.contains("to confirm")
            || lower.contains("enter to select")
            || lower.contains("space to toggle"))
    {
        return false;
    }
    [
        "esc to interrupt",
        "esc to cancel",
        "esc / ctrl+c to cancel",
        "ctrl+c to interrupt",
        "reconnecting",
        "retrying in",
        "compacting conversation",
        "loading...",
        "reading file...",
        "thinking...",
        "thinking…",
        "working...",
        "generating...",
    ]
    .iter()
    .any(|p| lower.contains(p))
}

fn is_cli_feedback_survey_line(line: &str) -> bool {
    let stripped = line.trim_matches(|c: char| c == '│' || c == '┃' || c.is_whitespace());
    if stripped.is_empty() {
        return false;
    }
    let lower = stripped.to_ascii_lowercase();
    lower.contains("how's the cli experience so far")
        || (lower.contains("[1] good") && lower.contains("[0] skip"))
        || lower.contains("how is claude doing this session")
        || (lower.contains("0: dismiss") && (lower.contains("1: bad") || lower.contains("3: good")))
}

fn is_horizontal_rule_or_box_edge(line: &str) -> bool {
    let t = line.trim();
    if t.is_empty() {
        return true;
    }
    let mut chars = t.chars();
    let count = t.chars().count();
    let only_rules = chars.all(|c| {
        matches!(
            c,
            '─' | '━'
                | '═'
                | '-'
                | '_'
                | '╭'
                | '╮'
                | '╰'
                | '╯'
                | '│'
                | '┃'
                | '┌'
                | '┐'
                | '└'
                | '┘'
        ) || c.is_whitespace()
    });
    only_rules && count >= 2
}

fn trim_box_edges(line: &str) -> &str {
    line.trim_matches(|c: char| c == '│' || c == '┃' || c.is_whitespace())
}

fn is_agy_timestamped_task_line(stripped: &str) -> bool {
    let Some(rest) = stripped
        .strip_prefix("● [")
        .or_else(|| stripped.strip_prefix("• ["))
    else {
        return false;
    };
    let b = rest.as_bytes();
    b.len() >= 10
        && b[0].is_ascii_digit()
        && b[1].is_ascii_digit()
        && b[2] == b':'
        && b[3].is_ascii_digit()
        && b[4].is_ascii_digit()
        && b[5] == b':'
        && b[6].is_ascii_digit()
        && b[7].is_ascii_digit()
        && b[8] == b']'
        && b[9] == b' '
}

fn is_wrapped_tui_footer_line(non_empty: &[&str], line_idx: usize) -> bool {
    let line = non_empty[line_idx];
    if is_known_tui_footer_chrome(line) {
        return true;
    }
    let stripped = trim_box_edges(line);
    if stripped.is_empty() || is_agy_timestamped_task_line(stripped) {
        return true;
    }
    let lower = stripped.to_ascii_lowercase();
    if lower == "running"
        && line_idx > 0
        && is_agy_timestamped_task_line(trim_box_edges(non_empty[line_idx - 1]))
    {
        return true;
    }
    stripped.starts_with("· ")
        && (lower == "· high"
            || lower == "· medium"
            || lower == "· low"
            || lower == "· xhigh"
            || lower == "· max"
            || lower == "· fixed"
            || lower.contains("/tasks")
            || lower.contains("/agents")
            || lower.contains(" · high")
            || lower.contains(" · medium")
            || lower.contains(" · low")
            || lower.contains(" · xhigh")
            || lower.contains(" · max")
            || lower.contains(" · fixed"))
}

fn is_known_tui_footer_chrome(line: &str) -> bool {
    let stripped = trim_box_edges(line);
    if stripped.is_empty() {
        return true;
    }
    let lower = stripped.to_ascii_lowercase();
    if [
        "? for shortcuts",
        "← for agents",
        "context left",
        "shift+tab",
        "bypass permissions",
        "plan mode",
        "accept edits",
        "ask codex to do anything",
        "ctrl+o to expand",
        "auto-compact",
        "tab to autocomplete",
    ]
    .iter()
    .any(|p| lower.contains(p))
    {
        return true;
    }
    // AGY Swarm status bar (`● Swarm(...) ... · alt+s board · alt+x dismiss`)
    if stripped.starts_with("● Swarm(")
        || stripped.starts_with("• Swarm(")
        || lower.contains("alt+s board")
        || lower.contains("alt+x dismiss")
    {
        return true;
    }
    // AGY background task & subagent status bar (`● [16:54:05] /path/cmd running` / `... · 1 task(s) · /tasks` / `... · 3 subagents · /agents`)
    if ((stripped.starts_with("● [") || stripped.starts_with("• ["))
        && (lower.ends_with(" running") || lower.contains(" running ·")))
        || lower.contains("task(s) · /tasks")
        || lower.contains("subagent · /agents")
        || lower.contains("subagents · /agents")
        || lower.contains("subagent(s) · /agents")
    {
        return true;
    }
    // Wrapped standalone AGY/Claude/Codex model & mode footer line (`auto · Gemini Carbon · high · 3 subagents · /agents`)
    stripped.chars().count() <= 140
        && stripped.contains(" · ")
        && ((lower.starts_with("auto · ")
            || lower.starts_with("plan · ")
            || lower.starts_with("default · ")
            || lower.starts_with("yolo · "))
            || ((lower.contains("gemini ")
                || lower.contains("claude ")
                || lower.contains("orchestrator"))
                && (lower.ends_with(" · high")
                    || lower.ends_with(" · medium")
                    || lower.ends_with(" · low")
                    || lower.ends_with(" · xhigh")
                    || lower.ends_with(" · max")
                    || lower.ends_with(" · fixed")
                    || lower.contains(" · max")
                    || lower.contains("/tasks")
                    || lower.contains("/agents"))))
}

/// Inspect whether `line` is an input prompt for `agent`:
/// - `Some(true)`  => empty idle prompt (`>`, `❯`, `›`, `│ >`, optionally wrapped in box borders)
/// - `Some(false)` => prompt containing typed draft / submitted text (e.g. `> continue`)
/// - `None`        => not a prompt line
fn inspect_prompt_line(agent: AgentKind, line: &str) -> Option<bool> {
    let unboxed = line
        .trim()
        .trim_end_matches(|c: char| c == '│' || c == '┃' || c.is_whitespace())
        .trim_start();
    let prefixes: &[&str] = match agent {
        AgentKind::Agy => &[">"],
        AgentKind::Claude => &["│ >", "❯", ">"],
        AgentKind::Codex => &["›", ">"],
        AgentKind::Dsh => &["❯", ">"],
        AgentKind::Shell => return None,
    };
    for &pfx in prefixes {
        if let Some(rest) = unboxed.strip_prefix(pfx) {
            if rest.is_empty()
                || rest.starts_with(char::is_whitespace)
                || rest.starts_with('\u{a0}')
            {
                let content = rest.trim_matches(|c: char| {
                    c.is_whitespace() || c == '\u{a0}' || c == '│' || c == '┃'
                });
                if agent == AgentKind::Agy && is_agy_empty_mode_placeholder(content) {
                    return Some(true);
                }
                return Some(content.is_empty());
            }
        }
    }
    None
}

fn starts_assistant_or_tool_block(line: &str) -> bool {
    let t = line.trim_start();
    t.starts_with("● ")
        || t.starts_with("• ")
        || t.starts_with("⏺ ")
        || t.starts_with("✓ ")
        || t.starts_with("✔ ")
        || t.starts_with('╭')
        || t.starts_with('╰')
}

fn starts_with_cli_error_prefix(line: &str) -> bool {
    let cleaned = line.trim_start().trim_start_matches('⎿').trim_start();
    if cleaned.starts_with('⚠')
        || cleaned.starts_with('△')
        || cleaned.starts_with('▲')
        || cleaned.starts_with('■')
        || cleaned.starts_with('✕')
        || cleaned.starts_with('✗')
        || cleaned.starts_with('✘')
    {
        return true;
    }
    let lower = cleaned.to_ascii_lowercase();
    [
        "api error",
        "error:",
        "[错误]",
        "stream disconnected",
        "exceeded retry limit",
        "unexpected status",
    ]
    .iter()
    .any(|p| lower.starts_with(p))
}

fn strip_leading_error_glyph(s: &str) -> &str {
    s.trim_start_matches(|c: char| {
        matches!(c, '⚠' | '△' | '▲' | '■' | '✕' | '✗' | '✘' | '⎿') || c.is_whitespace()
    })
}

fn build_error_fingerprint(
    agent: AgentKind,
    kind: TransientErrorKind,
    normalized: &str,
) -> (String, bool) {
    if let Some(id) = extract_error_id_token(normalized) {
        return (format!("{}:{}:{}", agent.as_str(), kind.as_str(), id), true);
    }
    let lower_head: String = normalized.to_ascii_lowercase().chars().take(140).collect();
    let hash_input = format!("{}|{}|{}", agent.as_str(), kind.as_str(), lower_head);
    let h = fnv1a_64(hash_input.as_bytes());
    (
        format!("{}:{}:{h:016x}", agent.as_str(), kind.as_str()),
        false,
    )
}

fn extract_error_id_token(text: &str) -> Option<String> {
    let lower = text.to_ascii_lowercase();
    for needle in [
        "error id:",
        "error_id:",
        "error_id=",
        "request_id:",
        "request_id=",
        "\"request_id\"",
    ] {
        if let Some(pos) = lower.find(needle) {
            let rest = &text[pos + needle.len()..];
            let trimmed = rest.trim_start_matches(|c: char| {
                c.is_whitespace() || c == ':' || c == '=' || c == '"' || c == '\''
            });
            let tok: String = trimmed
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
                .collect();
            if tok.len() >= 6 {
                return Some(tok);
            }
        }
    }
    None
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

fn collapse_whitespace(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let mut out = String::new();
    for (idx, ch) in s.chars().enumerate() {
        if idx >= max_chars {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_agy_401_before_continue_and_ignores_after_continue() {
        let before_continue = "\
● Read(~/Work/workflow/crates/starfane-daemon/src/config.rs)
● Bash(ls crates/starfane-daemon/src/)

\x1b[33m△ UNAUTHENTICATED (code 401): Request had invalid authentication credentials. Expected OAuth\x1b[0m
2 access token, login cookie or other valid authentication
credential. See https://developers.google.com/identity/sign-in/web/devconsole-project.
Error ID: 7aba8787-4d7a-4218-a45d-18ce7aec6b3d-11235
────────────────────────────────────────────────────────────────────────────────
>
────────────────────────────────────────────────────────────────────────────────
";
        let det = detect_tail_transient_error(AgentKind::Agy, before_continue)
            .expect("expected AGY 401 transient error");
        assert_eq!(det.kind, TransientErrorKind::TransientAuth401);
        assert!(det.auto_retryable);
        assert_eq!(
            det.fingerprint,
            "agy:transient_auth_401:7aba8787-4d7a-4218-a45d-18ce7aec6b3d-11235"
        );
        assert!(is_heuristic_transient_error_reason(Some(&det.summary)));

        let after_continue = "\
△ UNAUTHENTICATED (code 401): Request had invalid authentication credentials. Expected OAuth
Error ID: 7aba8787-4d7a-4218-a45d-18ce7aec6b3d-11235
────────────────────────────────────────────────────────────────────────────────
> continue
────────────────────────────────────────────────────────────────────────────────
● Read(~/Work/workflow/crates/starfane-daemon/src/config.rs)
● Read(~/Work/workflow/crates/starfane-daemon/src/notify.rs) (ctrl+o to expand)
⠇ Reading file...
";
        assert_eq!(
            detect_tail_transient_error(AgentKind::Agy, after_continue),
            None
        );
    }

    #[test]
    fn suppresses_active_retrying_user_drafts_and_discussion_prose() {
        // Active built-in retry (`esc to interrupt` still visible) -> busy, must NOT interrupt.
        let active_retry = "\
⚠ API error (attempt 2): UNAVAILABLE (code 503): No capacity available
  Retrying in 4s... (esc to interrupt)
";
        assert_eq!(
            detect_tail_transient_error(AgentKind::Agy, active_retry),
            None
        );

        // User draft sitting in prompt below an error -> must NOT hijack input!
        let user_draft = "\
⚠ UNAUTHENTICATED (code 401): Request had invalid authentication credentials.
────────────────────────────────────────────────────────────────────────────────
> fix bug first
────────────────────────────────────────────────────────────────────────────────
";
        assert_eq!(
            detect_tail_transient_error(AgentKind::Agy, user_draft),
            None
        );

        // Normal conversation prose mentioning 401/UNAUTHENTICATED above prompt -> must NOT trigger.
        let normal_prose = "\
● Fixed the handler and documented why
UNAUTHENTICATED (code 401): Request had invalid authentication credentials happens transiently.
────────────────────────────────────────────────────────────────────────────────
>
";
        assert_eq!(
            detect_tail_transient_error(AgentKind::Agy, normal_prose),
            None
        );
    }

    #[test]
    fn detects_claude_codex_transient_and_marks_permanent_errors_non_retryable() {
        let claude_429 = "\
● Read(src/main.rs)
  ⎿  API Error: 429 {\"type\":\"error\",\"error\":{\"type\":\"rate_limit_error\",\"message\":\"Rate limit exceeded\"},\"request_id\":\"req_01XYZabc999\"}
────────────────────────────────────────────────────────────────────────────────
❯
────────────────────────────────────────────────────────────────────────────────
  shift+tab to cycle · 50% context left
";
        let c429 = detect_tail_transient_error(AgentKind::Claude, claude_429)
            .expect("expected Claude 429 detection");
        assert_eq!(c429.kind, TransientErrorKind::RateLimit429);
        assert!(c429.auto_retryable);
        assert_eq!(c429.fingerprint, "claude:rate_limit_429:req_01XYZabc999");

        let claude_529 = "\
API Error: 529 {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"Overloaded\"}}
────────────────────────────────────────────────────────────────────────────────
❯
";
        let c529 = detect_tail_transient_error(AgentKind::Claude, claude_529)
            .expect("expected Claude 529 detection");
        assert_eq!(c529.kind, TransientErrorKind::Upstream5xx);
        assert!(c529.auto_retryable);

        let codex_disconnect = "\
• Ran cargo test
■ stream disconnected before completion: error sending request for url
›
  gpt-5.3-codex high · 80% context left · ? for shortcuts
";
        let cd = detect_tail_transient_error(AgentKind::Codex, codex_disconnect)
            .expect("expected Codex stream disconnect");
        assert_eq!(cd.kind, TransientErrorKind::StreamDisconnect);
        assert!(cd.auto_retryable);

        let codex_401 = "\
■ unexpected status 401 Unauthorized from upstream API
›
";
        let c401 =
            detect_tail_transient_error(AgentKind::Codex, codex_401).expect("expected Codex 401");
        assert_eq!(c401.kind, TransientErrorKind::TransientAuth401);
        assert!(c401.auto_retryable);

        // Permanent errors classify cleanly with auto_retryable == false.
        for msg in [
            "API Error: 401 invalid_api_key: check key",
            "Error: Please run /login to re-authenticate",
            "API Error: 400 credit balance is too low",
            "API Error: 404 model_not_found: unknown model foo",
        ] {
            let det = classify_error_text(AgentKind::Claude, msg)
                .unwrap_or_else(|| panic!("expected classification for {msg}"));
            assert!(!det.auto_retryable, "must not auto-retry permanent: {msg}");
            assert!(is_heuristic_transient_error_reason(Some(&det.summary)));
        }
    }

    #[test]
    fn detects_agy_404_with_survey_swarm_task_chrome_and_ignores_busy() {
        let agy_404_with_survey = "\
● Bash(ssh ctrltj ') (ctrl+o to expand)

⚠ NOT_FOUND (code 404): Requested entity was not found.
Error ID: 1af8a5af-556d-4d25-b77e-fbabfefef331-2495

  How's the CLI experience so far? Help us improve:
  [1] Good  [2] Fine  [3] Bad  [0] Skip

────────────────────────────────────────────────────────────────────────────────
? for shortcuts
auto · Gemini 4 Neon · high
";
        let det = detect_tail_transient_error(AgentKind::Agy, agy_404_with_survey)
            .expect("expected AGY 404 with inline feedback survey detection");
        assert_eq!(det.kind, TransientErrorKind::TransientNotFound404);
        assert!(det.auto_retryable);
        assert!(det.has_unique_id);
        assert_eq!(
            det.fingerprint,
            "agy:transient_not_found_404:1af8a5af-556d-4d25-b77e-fbabfefef331-2495"
        );
        assert!(is_heuristic_transient_error_reason(Some(&det.summary)));
        assert!(detect_cli_feedback_survey(agy_404_with_survey));
        // Before dismissing survey, check_tail_idle_for_recovery_continue must reject because `>` is absent.
        assert!(
            check_tail_idle_for_recovery_continue(AgentKind::Agy, agy_404_with_survey).is_err()
        );

        let agy_404_with_swarm_and_prompt = "\
⚠ NOT_FOUND (code 404): Requested entity was not found.
Error ID: 99999999-556d-4d25-b77e-fbabfefef331-1111
────────────────────────────────────────────────────────────────────────────────
> Auto mode: edits & safe commands auto-approved (shift+tab to cycle)
────────────────────────────────────────────────────────────────────────────────
  ● Swarm(Manus+Tracker+踏板遥操采集与Retarget调研)  coordinator: @carbon-rev-teleop · 96 posts · alt+s board · alt+x dismiss
────────────────────────────────────────────────────────────────────────────────
? for shortcuts                                     auto · Gemini 4 Neon · high
";
        let det_swarm = detect_tail_transient_error(AgentKind::Agy, agy_404_with_swarm_and_prompt)
            .expect("expected AGY 404 detection above Swarm bar");
        assert_eq!(det_swarm.kind, TransientErrorKind::TransientNotFound404);
        assert!(check_tail_idle_for_recovery_continue(
            AgentKind::Agy,
            agy_404_with_swarm_and_prompt
        )
        .is_ok());

        let agy_with_bg_task_bar = "\
△ UNAUTHENTICATED (code 401): Request had invalid authentication credentials.
Error ID: abcdef12-3456-7890-abcd-ef1234567890
────────────────────────────────────────────────────────────────────────────────
>
────────────────────────────────────────────────────────────────────────────────
  ● [16:54:05] /Users/xiling/Work/IELTS/start-web.sh running
────────────────────────────────────────────────────────────────────────────────
? for shortcuts                  auto · Gemini 4 Neon · high · 1 task(s) · /tasks
";
        let det_task = detect_tail_transient_error(AgentKind::Agy, agy_with_bg_task_bar)
            .expect("expected AGY 401 detection above background task bar");
        assert_eq!(det_task.kind, TransientErrorKind::TransientAuth401);
        assert!(
            check_tail_idle_for_recovery_continue(AgentKind::Agy, agy_with_bg_task_bar).is_ok()
        );

        let agy_busy = "\
⚠ NOT_FOUND (code 404): Requested entity was not found.
────────────────────────────────────────────────────────────────────────────────
> continue
────────────────────────────────────────────────────────────────────────────────
esc to cancel                                        auto · Gemini 4 Carbon · high
";
        assert_eq!(detect_tail_transient_error(AgentKind::Agy, agy_busy), None);
        assert!(detect_tail_active_busy(AgentKind::Agy, agy_busy));
        assert!(detect_tail_active_busy(
            AgentKind::Agy,
            "⢿  Loading...\n────────────────────────────────────\nesc to cancel   auto · Gemini 4 Neon · xhigh\n"
        ));
        assert!(detect_tail_active_busy(
            AgentKind::Agy,
            "⣽  Compacting conversation… (23s · esc to cancel)\n"
        ));
        assert!(!detect_tail_active_busy(
            AgentKind::Agy,
            "› Ask anything\n? for shortcuts\n"
        ));
        assert!(!detect_cli_feedback_survey(agy_with_bg_task_bar));
    }

    #[test]
    fn detects_agy_model_placeholder_without_prose_bleed_and_handles_wrapped_footers() {
        let screenshot_tail = "\
  6 组前端截图视觉验收已全部通过，已推送 v0.4.2 标签并触发官方 GitHub Actions 打包发布流水线（运行编号
  48337232779），正在等待云端构建完成，随后为三台设备执行无打扰静默升级与联通验证。

△ failed to construct executor: unknown model key MODEL_PLACEHOLDER_M427: model not found
Error ID: 8a970ad4-ed27-4d92-acd5-b4e0fd900263-6520

────────────────────────────────────────────────────────────────────────────────
>
────────────────────────────────────────────────────────────────────────────────
  ● Swarm(Airhand 跨平台按键、Windows 增强、CI 与隐私屏方案)  Done · 117 posts · alt+s board · alt+x dismiss
  ● [23:31:04] gh run watch 48337232779 -R starlitxiling/airhand --exit-status --interval 25 running
────────────────────────────────────────────────────────────────────────────────
? for shortcuts                                 auto · Gemini 4 Carbon · high · 1 task(s) · /tasks
";
        let det = detect_tail_transient_error(AgentKind::Agy, screenshot_tail)
            .expect("expected AGY transient executor error");
        assert_eq!(det.kind, TransientErrorKind::TransientExecutorError);
        assert!(det.auto_retryable);
        assert!(det.has_unique_id);
        assert_eq!(
            det.fingerprint,
            "agy:transient_executor_error:8a970ad4-ed27-4d92-acd5-b4e0fd900263-6520"
        );
        assert!(!det.summary.contains("前端截图"));
        assert!(det.summary.contains("瞬时执行器异常"));
        assert!(is_heuristic_transient_error_reason(Some(&det.summary)));
        assert!(check_tail_idle_for_recovery_continue(AgentKind::Agy, screenshot_tail).is_ok());

        // Narrow-pane wrapped footer (timestamped task splits `running`; `? for shortcuts` splits `· high`).
        let narrow_wrapped_tail = "\
⚠ failed to construct executor: unknown model key MODEL_PLACEHOLDER_M427: model not found
Error ID: 8a970ad4-ed27-4d92-acd5-b4e0fd900263-6520
────────────────────────────────────────
>
────────────────────────────────────────
  ● Swarm(Airhand 跨平台按键)  Done · 117 posts · alt+s board ·
alt+x dismiss
  ● [23:31:04] gh run watch 48337232779 -R starlitxiling/airhand --interval 25
running
────────────────────────────────────────
? for shortcuts                                       auto · Gemini 4 Carbon
· high · 1 task(s) · /tasks
";
        let det_narrow = detect_tail_transient_error(AgentKind::Agy, narrow_wrapped_tail)
            .expect("expected detection through narrow wrapped footer chrome");
        assert_eq!(det_narrow.kind, TransientErrorKind::TransientExecutorError);
        assert!(det_narrow.auto_retryable);
        assert!(check_tail_idle_for_recovery_continue(AgentKind::Agy, narrow_wrapped_tail).is_ok());

        // Preceding prose containing permanent-looking keywords must NOT taint auto_retryable/kind.
        let prose_with_keywords = "\
Please check billing and code 403 details in the docs before retrying.
⚠ failed to construct executor: unknown model key MODEL_PLACEHOLDER_M427: model not found
Error ID: 12345678-1111-2222-3333-444455556666
────────────────────────────────────────
>
";
        let det_clean = detect_tail_transient_error(AgentKind::Agy, prose_with_keywords)
            .expect("expected isolated transient executor error");
        assert_eq!(det_clean.kind, TransientErrorKind::TransientExecutorError);
        assert!(det_clean.auto_retryable);
        assert!(!det_clean.summary.contains("billing"));

        // Non-placeholder model failure, context limit, and unrecognized error w/ Error ID -> CliRuntimeError (non-retryable).
        for msg in [
            "⚠ failed to construct executor: unknown model key bogus-model: model not found\nError ID: aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee",
            "API Error: context_length_exceeded: maximum context length reached",
            "⚠ unexpected runtime panic\nError ID: cafebabe-1234-5678-90ab-cdef12345678",
        ] {
            let cli_err = classify_error_text(AgentKind::Agy, msg)
                .unwrap_or_else(|| panic!("expected CliRuntimeError for {msg}"));
            assert_eq!(cli_err.kind, TransientErrorKind::CliRuntimeError);
            assert!(!cli_err.auto_retryable);
            assert!(cli_err.summary.starts_with("🛑 CLI 错误："));
            assert!(is_heuristic_transient_error_reason(Some(&cli_err.summary)));
        }

        // Normal prose mentioning MODEL_PLACEHOLDER_M427 without a CLI error banner prefix -> None.
        let normal_prose = "\
● Checked logs and found MODEL_PLACEHOLDER_M427 mentioned in prose only.
────────────────────────────────────────
>
";
        assert_eq!(
            detect_tail_transient_error(AgentKind::Agy, normal_prose),
            None
        );
    }

    #[test]
    fn recognizes_agy_1_6_2_helium_subagents_and_max_footer_chrome() {
        let agy_subagents_tail = "\
△ UNAUTHENTICATED (code 401): Request had invalid authentication credentials.
Error ID: 55555555-4d7a-4218-a45d-18ce7aec6b3d-9999
────────────────────────────────────────────────────────────────────────────────
>
────────────────────────────────────────────────────────────────────────────────
? for shortcuts                  auto · Gemini Carbon · high · 3 subagents · /agents
";
        let det = detect_tail_transient_error(AgentKind::Agy, agy_subagents_tail)
            .expect("expected AGY 401 detection above /agents footer");
        assert_eq!(det.kind, TransientErrorKind::TransientAuth401);
        assert!(check_tail_idle_for_recovery_continue(AgentKind::Agy, agy_subagents_tail).is_ok());

        let wrapped_helium_and_max = "\
⚠ NOT_FOUND (code 404): Requested entity was not found.
Error ID: 77777777-556d-4d25-b77e-fbabfefef331-2222
────────────────────────────────────────
>
────────────────────────────────────────
? for shortcuts            Gemini Helium · high
· 4 subagents · /agents · max
";
        let det_wrapped = detect_tail_transient_error(AgentKind::Agy, wrapped_helium_and_max)
            .expect("expected AGY 404 detection through wrapped Helium + /agents + max footer");
        assert_eq!(det_wrapped.kind, TransientErrorKind::TransientNotFound404);
        assert!(
            check_tail_idle_for_recovery_continue(AgentKind::Agy, wrapped_helium_and_max).is_ok()
        );

        // DSH ephemeral spinner marks tail as busy; permission confirmation footer does not.
        assert!(detect_tail_active_busy(
            AgentKind::Dsh,
            "● bash(cargo test)\n⠋ Thinking… (Esc / Ctrl+C to cancel)\n"
        ));
        assert!(!detect_tail_active_busy(
            AgentKind::Dsh,
            "Permission\nRequesting permission for: bash(rm -rf tmp)\nDo you want to proceed?\n❯ 1. Yes, allow once\n  2. No, deny\n↑/↓ Navigate · Enter / 1-2 to confirm · Esc to cancel\n"
        ));
    }
}
