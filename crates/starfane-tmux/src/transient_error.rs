//! Pure transient API / stream / rate-limit error detection & classification
//! across AGY, Claude Code, and Codex (screen tail & hook/structured error text).

use crate::gate::{detect_blocking_startup_prompt, strip_ansi_escapes};
use serde::{Deserialize, Serialize};
use starfane_proto::AgentKind;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransientErrorKind {
    TransientAuth401,
    RateLimit429,
    Upstream5xx,
    StreamDisconnect,
}

impl TransientErrorKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            TransientErrorKind::TransientAuth401 => "transient_auth_401",
            TransientErrorKind::RateLimit429 => "rate_limit_429",
            TransientErrorKind::Upstream5xx => "upstream_5xx",
            TransientErrorKind::StreamDisconnect => "stream_disconnect",
        }
    }

    pub fn zh_label(&self) -> &'static str {
        match self {
            TransientErrorKind::TransientAuth401 => "瞬时认证错误 (401)",
            TransientErrorKind::RateLimit429 => "请求限流 (429)",
            TransientErrorKind::Upstream5xx => "上游服务异常 (5xx)",
            TransientErrorKind::StreamDisconnect => "连接中断",
        }
    }

    pub fn en_label(&self) -> &'static str {
        match self {
            TransientErrorKind::TransientAuth401 => "Transient auth error (401)",
            TransientErrorKind::RateLimit429 => "Rate limit (429)",
            TransientErrorKind::Upstream5xx => "Upstream service error (5xx)",
            TransientErrorKind::StreamDisconnect => "Stream disconnected",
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

/// Hard authentication, billing, permission, or context-limit errors where retrying `continue`
/// would be futile and dangerous; surface them clearly with `auto_retryable = false`.
pub fn is_permanent_non_retryable(lower: &str) -> bool {
    const PATTERNS: &[&str] = &[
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
    ];
    PATTERNS.iter().any(|p| lower.contains(p))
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

    let kind = if is_auth_401 || is_permanent_auth {
        TransientErrorKind::TransientAuth401
    } else if is_rate_limit_429 || is_permanent_quota {
        TransientErrorKind::RateLimit429
    } else if is_upstream_5xx {
        TransientErrorKind::Upstream5xx
    } else if is_stream_disconnect {
        TransientErrorKind::StreamDisconnect
    } else {
        return None;
    };

    let auto_retryable = !is_permanent_non_retryable(&lower);
    let (fingerprint, has_unique_id) = build_error_fingerprint(agent, kind, &normalized);
    let snippet = strip_leading_error_glyph(&normalized);
    let body = truncate_chars(snippet, 190);
    let summary = if auto_retryable {
        truncate_chars(&format!("⚠ {}：{}", kind.zh_label(), body), 240)
    } else {
        truncate_chars(&format!("🛑 认证/配额错误：{}", body), 240)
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

    // Walk upward from bottom past footer chrome, horizontal rules, and empty idle prompt.
    let mut idx = non_empty.len();
    let mut saw_empty_prompt = false;
    while idx > 0 {
        let line = non_empty[idx - 1];
        if is_horizontal_rule_or_box_edge(line) || is_known_tui_footer_chrome(line) {
            idx -= 1;
            continue;
        }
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
            || inspect_prompt_line(agent, line).is_some()
            || starts_assistant_or_tool_block(line)
        {
            break;
        }
        block_rev.push(line);
        idx -= 1;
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
    for &line in non_empty.iter().rev() {
        if is_horizontal_rule_or_box_edge(line) || is_known_tui_footer_chrome(line) {
            continue;
        }
        return match inspect_prompt_line(agent, line) {
            Some(true) => Ok(()),
            Some(false) => Err("input box holds a draft"),
            None => Err("cursor area is not a recognised idle prompt"),
        };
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
            || t.contains("请求限流")
            || t.contains("上游服务异常")
            || t.contains("连接中断")
            || t.contains("认证/配额错误"))
}

fn is_active_busy_or_retrying_line(line: &str) -> bool {
    if line
        .chars()
        .any(|c| matches!(c, '⠋' | '⠙' | '⠹' | '⠸' | '⠼' | '⠴' | '⠦' | '⠧' | '⠇' | '⠏'))
    {
        return true;
    }
    let lower = line.to_ascii_lowercase();
    [
        "esc to interrupt",
        "ctrl+c to interrupt",
        "reconnecting",
        "retrying in",
        "reading file...",
        "thinking...",
        "working...",
        "generating...",
    ]
    .iter()
    .any(|p| lower.contains(p))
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

fn is_known_tui_footer_chrome(line: &str) -> bool {
    let stripped = line.trim_matches(|c: char| c == '│' || c == '┃' || c.is_whitespace());
    if stripped.is_empty() {
        return true;
    }
    let lower = stripped.to_ascii_lowercase();
    [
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
        ] {
            let det = classify_error_text(AgentKind::Claude, msg)
                .unwrap_or_else(|| panic!("expected classification for {msg}"));
            assert!(!det.auto_retryable, "must not auto-retry permanent: {msg}");
            assert!(is_heuristic_transient_error_reason(Some(&det.summary)));
        }
    }
}
