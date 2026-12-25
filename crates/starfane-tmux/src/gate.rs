//! Pure functions: user-watching detection, the injection gate, and pointer-text validation.

use crate::error::TmuxError;
use crate::model::{ClientInfo, PaneInfo};
use serde::{Deserialize, Serialize};
use starfane_proto::{AgentKind, GateCheck, GateReport, SessionState};
use std::collections::BTreeMap;

#[derive(Debug, Clone)]
pub struct GateConfig {
    /// Minimum seconds since the last client input before we may inject (default 15).
    pub user_inactive_secs: u64,
    /// Pause between `paste-buffer` and `C-m` (default 250 ms): clears Codex
    /// `PasteBurst` / Claude `isPasting` so Enter is a submit, not a literal newline.
    pub paste_settle_ms: u64,
    /// ACK wait (default 4000 ms). Owned by the daemon, carried here for one config surface.
    pub ack_timeout_ms: u64,
    /// Max pointer length in chars (default 300).
    pub max_pointer_len: usize,
    /// Idle prompt prefixes of the cursor line, per agent.
    pub idle_prompts: BTreeMap<AgentKind, Vec<String>>,
}

impl Default for GateConfig {
    fn default() -> Self {
        let mut idle_prompts = BTreeMap::new();
        idle_prompts.insert(
            AgentKind::Claude,
            vec![
                "❯\u{a0}".to_string(),
                "❯ ".to_string(),
                "> ".to_string(),
                "│ > ".to_string(),
            ],
        );
        idle_prompts.insert(AgentKind::Codex, vec!["› ".to_string()]);
        idle_prompts.insert(AgentKind::Agy, vec!["> ".to_string()]);
        idle_prompts.insert(
            AgentKind::Dsh,
            vec!["❯\u{a0}".to_string(), "❯ ".to_string(), "> ".to_string()],
        );
        GateConfig {
            user_inactive_secs: 15,
            paste_settle_ms: 250,
            ack_timeout_ms: 4000,
            max_pointer_len: 300,
            idle_prompts,
        }
    }
}

/// True when `client` is an interactive (non-control-mode) client attached to `pane`'s
/// session (or shared `session_group`) AND currently viewing `pane`'s window. Falls back to
/// `pane.window_active` when `client.window_id` is empty (legacy 4-field client records).
fn client_viewing_pane_window(client: &ClientInfo, pane: &PaneInfo) -> bool {
    if client.is_control_mode() {
        return false;
    }
    if !pane.same_session_or_group(client) {
        return false;
    }
    if !client.window_id.is_empty() {
        client.window_id == pane.window_id
    } else {
        pane.window_active
    }
}

/// Newest `activity_s` among clients viewing `pane`'s window (same session or session group),
/// or `None` if no client is currently viewing that window.
fn newest_activity_for_pane(clients: &[ClientInfo], pane: &PaneInfo) -> Option<u64> {
    clients
        .iter()
        .filter(|c| client_viewing_pane_window(c, pane))
        .map(|c| c.activity_s)
        .max()
}

/// Seconds since `activity_s`; clock skew (activity in the future) counts as "just now".
fn idle_for(now_s: u64, activity_s: u64) -> u64 {
    now_s.saturating_sub(activity_s)
}

/// Is a human plausibly looking at this pane right now?
///
/// Requires the pane to be visible (`session_attached > 0 && pane_active` and either
/// `window_active` or a grouped-session client displaying `pane.window_id`) AND the *newest*
/// `client_activity` among clients viewing that window to be younger than `watch_window_secs`.
/// Background windows in an attached session are never falsely treated as watched.
/// If the session is attached and visible (`window_active && pane_active`) but no client
/// records were supplied at all (`clients.is_empty()`), we cannot prove the user is away,
/// so we answer `true` (conservative).
pub fn is_user_watching(
    pane: &PaneInfo,
    clients: &[ClientInfo],
    now_s: u64,
    watch_window_secs: u64,
) -> bool {
    if pane.session_attached == 0 || !pane.pane_active {
        return false;
    }
    let has_group_window_viewer = clients.iter().any(|c| {
        !c.is_control_mode()
            && pane.same_session_or_group(c)
            && !c.window_id.is_empty()
            && c.window_id == pane.window_id
    });
    if !pane.window_active && !has_group_window_viewer {
        return false;
    }
    match newest_activity_for_pane(clients, pane) {
        Some(act) => idle_for(now_s, act) < watch_window_secs,
        None => clients.is_empty(),
    }
}

/// True when the bottom-most lines of a multi-line capture show active TUI chat chrome
/// (normal conversation prompt/footer), suppressing false positives when normal chat
/// merely quotes trust/MCP/update prompt text higher up in the scrollback.
///
/// Restricted to the bottom 5 non-empty lines so stale chat chrome left above a newly
/// launched startup modal (e.g. exiting an old CLI and immediately restarting it in the
/// same tmux pane) never suppresses detection of the active modal at the bottom.
fn has_bottom_active_chat_chrome(non_empty: &[&str]) -> bool {
    if non_empty.len() <= 1 {
        return false;
    }
    let bottom = &non_empty[non_empty.len().saturating_sub(5)..];
    bottom.iter().any(|l| {
        let ll = l.to_ascii_lowercase();
        ll.contains("? for shortcuts")
            || ll.contains("esc to interrupt")
            || ll.contains("ctrl+c to interrupt")
            || ll.contains("context left")
            || ll.contains("ask codex to do anything")
            || ll.contains("shift+tab to cycle")
    })
}

/// Detect whether terminal screen text (visible screen capture, tail capture, or a single cursor
/// line) displays an interactive folder/workspace trust or Claude project MCP server confirmation
/// prompt for `agent`.
///
/// Returns a clear human-readable reason (e.g. `"codex waiting for folder trust approval"` or
/// `"claude waiting for mcp server approval"`) when a confirmation dialog is active, or `None`
struct PreparedPromptInput<'a> {
    non_empty: Vec<&'a str>,
    lower: String,
    has_bottom_chrome: bool,
}

impl<'a> PreparedPromptInput<'a> {
    fn new(text: &'a str) -> Option<Self> {
        if text.trim().is_empty() {
            return None;
        }
        let non_empty: Vec<&'a str> = text
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect();
        if non_empty.is_empty() {
            return None;
        }
        let has_bottom_chrome = has_bottom_active_chat_chrome(&non_empty);
        let lower = text.to_ascii_lowercase();
        Some(Self {
            non_empty,
            lower,
            has_bottom_chrome,
        })
    }
}

/// Detect whether visible terminal text is displaying a folder-trust confirmation modal or an
/// interactive MCP server approval modal that blocks initial prompt delivery.
///
/// Handles both single-line captures (cursor line / last line of a TUI dialog) and multi-line
/// captures; requires confirmation wording alongside an explicit action option or prompt context
/// otherwise. In multi-line captures, active TUI chat chrome at the bottom of the screen
/// suppresses false positives when a normal conversation merely mentions prompt text.
pub fn detect_folder_trust_prompt(agent: AgentKind, text: &str) -> Option<&'static str> {
    if agent == AgentKind::Shell || agent == AgentKind::Dsh {
        return None;
    }
    let prep = PreparedPromptInput::new(text)?;
    detect_folder_trust_prepared(agent, &prep)
}

fn detect_folder_trust_prepared(
    agent: AgentKind,
    prep: &PreparedPromptInput<'_>,
) -> Option<&'static str> {
    if prep.has_bottom_chrome {
        return None;
    }
    let non_empty = &prep.non_empty;
    let single_line = non_empty.len() == 1;
    let lower = prep.lower.as_str();

    match agent {
        AgentKind::Codex => {
            let has_question = lower.contains("trust this folder?")
                || lower.contains("do you trust the contents of this directory?")
                || lower.contains("do you trust the contents of this folder?");
            let has_header = lower.contains("folder access");
            let has_action = lower.contains("trust and continue")
                || lower.contains("back to agent command center")
                || (lower.contains("yes, continue") && lower.contains("trust"))
                || non_empty.iter().any(|l| {
                    let ll = l.to_ascii_lowercase();
                    ll.contains("trust and continue")
                        || (ll.starts_with("› 1.") && ll.contains("trust"))
                });
            let hit = if single_line {
                has_question
                    || has_action
                    || (has_header && lower.contains("trust"))
                    || non_empty[0].eq_ignore_ascii_case("folder access")
            } else {
                (has_question && (has_action || has_header || lower.contains("enter continue")))
                    || (has_header && has_action)
                    || (has_question && lower.contains("trust decision"))
            };
            hit.then_some("codex waiting for folder trust approval")
        }
        AgentKind::Claude => {
            let has_question = lower.contains("do you trust the files in this folder?")
                || lower.contains("is this a project you created or one you trust?")
                || lower.contains("quick safety check");
            let has_action = lower.contains("yes, i trust this folder")
                || lower.contains("yes, proceed")
                || (lower.contains("no, exit") && lower.contains("trust"))
                || non_empty.iter().any(|l| {
                    let ll = l.to_ascii_lowercase();
                    ll.contains("yes, i trust this folder")
                        || (ll.starts_with('❯') && ll.contains("no, exit"))
                });
            let has_context = lower.contains("accessing workspace")
                || lower.contains("claude code'll be able to read, edit, and execute files here")
                || lower.contains("enter to confirm");
            let trust_hit = if single_line {
                has_question
                    || lower.contains("yes, i trust this folder")
                    || (non_empty[0].starts_with('❯')
                        && non_empty[0].to_ascii_lowercase().contains("no, exit"))
            } else {
                (has_question && (has_action || has_context))
                    || (lower.contains("yes, i trust this folder") && has_context)
            };
            if trust_hit {
                return Some("claude waiting for folder trust approval");
            }

            let has_mcp_header = lower.contains("new mcp server found in this project")
                || lower.contains("new mcp servers found in this project");
            let has_mcp_action = lower.contains("continue without using this mcp server")
                || lower.contains("continue without using these mcp servers")
                || lower.contains("use this and all future mcp servers")
                || lower.contains("use these and all future mcp servers")
                || non_empty.iter().any(|l| {
                    let ll = l.to_ascii_lowercase();
                    ll.starts_with('❯')
                        && (ll.contains("use this mcp server")
                            || ll.contains("use these mcp servers")
                            || ll.contains("continue without using this mcp")
                            || ll.contains("continue without using these mcp"))
                });
            let has_mcp_context = lower.contains("enter to confirm")
                || lower.contains("esc to cancel")
                || lower.contains("mcp servers may execute code")
                || lower.contains("use this mcp server")
                || lower.contains("use these mcp servers");
            let mcp_hit = if single_line {
                has_mcp_header || has_mcp_action
            } else {
                (has_mcp_header && (has_mcp_action || has_mcp_context))
                    || (has_mcp_action && has_mcp_context)
            };
            mcp_hit.then_some("claude waiting for mcp server approval")
        }
        AgentKind::Agy => {
            let has_question = lower.contains("do you trust the contents of this project?")
                || lower.contains("trust this workspace")
                || lower.contains("trust this folder")
                || lower.contains("trust folder");
            let has_action = lower.contains("yes, i trust this folder")
                || lower.contains("yes, trust")
                || non_empty.iter().any(|l| {
                    let ll = l.to_ascii_lowercase();
                    ll.starts_with('>') && ll.contains("trust")
                });
            let has_context = lower.contains("accessing workspace")
                || lower.contains(
                    "antigravity cli requires permission to read, edit, and execute files here",
                )
                || (lower.contains("no, exit") && lower.contains("navigate"))
                || lower.contains("enter confirm");
            let hit = if single_line {
                has_question || has_action
            } else {
                (has_question && (has_action || has_context)) || (has_action && has_context)
            };
            hit.then_some("agy waiting for folder trust approval")
        }
        AgentKind::Dsh | AgentKind::Shell => None,
    }
}

/// Detect Codex's interactive `Update available` startup modal (`Update available · ... /
/// › 1. Update now / 2. Skip / enter continue · esc skip`) so `starfane` never treats its `›`
/// menu marker as an empty idle prompt or injects keystrokes (which could trigger an unwanted
/// npm update).
pub fn detect_codex_update_prompt(agent: AgentKind, text: &str) -> Option<&'static str> {
    if agent != AgentKind::Codex {
        return None;
    }
    let prep = PreparedPromptInput::new(text)?;
    detect_codex_update_prepared(agent, &prep)
}

fn detect_codex_update_prepared(
    agent: AgentKind,
    prep: &PreparedPromptInput<'_>,
) -> Option<&'static str> {
    if agent != AgentKind::Codex || prep.has_bottom_chrome {
        return None;
    }
    let non_empty = &prep.non_empty;
    let single_line = non_empty.len() == 1;
    let lower = prep.lower.as_str();

    let has_header = lower.contains("update available");
    let has_action = lower.contains("update now")
        || lower.contains("skip until next version")
        || lower.contains("enter continue · esc skip")
        || non_empty.iter().any(|l| {
            let ll = l.to_ascii_lowercase();
            ll.starts_with("› 1. update now") || ll.starts_with("1. update now")
        });
    let hit = if single_line {
        (has_header && (lower.contains('·') || lower.contains('→') || lower.contains("->")))
            || has_action
    } else {
        has_header && (has_action || lower.contains("release notes:"))
    };
    hit.then_some("codex waiting on update prompt")
}

/// Detect OAuth login / authorization-code entry / token-exchange error modals across
/// AGY, Claude Code, and Codex so Starfane never classifies an unauthenticated CLI as `Idle`
/// or pastes a handoff payload into an OAuth authorization-code input prompt.
pub fn detect_auth_login_prompt(agent: AgentKind, text: &str) -> Option<&'static str> {
    if agent == AgentKind::Shell || agent == AgentKind::Dsh {
        return None;
    }
    let prep = PreparedPromptInput::new(text)?;
    detect_auth_login_prepared(agent, &prep)
}

fn detect_auth_login_prepared(
    agent: AgentKind,
    prep: &PreparedPromptInput<'_>,
) -> Option<&'static str> {
    if prep.has_bottom_chrome {
        return None;
    }
    let single_line = prep.non_empty.len() == 1;
    let lower = prep.lower.as_str();

    match agent {
        AgentKind::Agy => {
            let has_code_entry = lower.contains("enter the authorization code")
                || lower.contains("please enter the authorization code")
                || lower.contains("paste the authorization code")
                || (lower.contains("authorization code")
                    && (lower.contains("sign in")
                        || lower.contains("oauth")
                        || lower.contains("remote ssh session detected")));
            let has_login_menu = lower.contains("select login method:")
                || (lower.contains("sign in with google")
                    && (lower.contains("other sign-in options")
                        || lower.contains("navigate")
                        || single_line));
            let has_oauth_error = (lower.contains("token exchange failed")
                || lower.contains("malformed auth code")
                || lower.contains("oauth callback error")
                || lower.contains("missing authorization code"))
                && (lower.contains("got an error:")
                    || lower.contains("press any key to go back")
                    || lower.contains("press enter to retry")
                    || single_line);
            (has_code_entry || has_login_menu || has_oauth_error)
                .then_some("agy waiting for oauth sign-in")
        }
        AgentKind::Claude => {
            let hit = lower.contains("paste code here if prompted")
                || (lower.contains("select login method")
                    && (lower.contains("claude account") || lower.contains("anthropic console")));
            hit.then_some("claude waiting for oauth sign-in")
        }
        AgentKind::Codex => {
            let hit = (lower.contains("sign in with chatgpt")
                && (lower.contains("api key") || lower.contains("device code") || single_line))
                || (lower.contains("enter this one-time code") && lower.contains("device"));
            hit.then_some("codex waiting for oauth sign-in")
        }
        AgentKind::Dsh | AgentKind::Shell => None,
    }
}

fn strip_ansi_escapes_cow<'a>(text: &'a str) -> std::borrow::Cow<'a, str> {
    if !text.contains('\x1b') {
        std::borrow::Cow::Borrowed(text)
    } else {
        std::borrow::Cow::Owned(strip_ansi_escapes(text))
    }
}

/// Strip ANSI CSI and OSC escape sequences cleanly for plain-text TUI pattern matching.
pub(crate) fn strip_ansi_escapes(text: &str) -> String {
    if !text.contains('\x1b') {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\x1b' {
            out.push(c);
            continue;
        }
        match chars.peek().copied() {
            Some('[') => {
                let _ = chars.next();
                for nc in chars.by_ref() {
                    if ('@'..='~').contains(&nc) {
                        break;
                    }
                }
            }
            Some(']') => {
                let _ = chars.next();
                while let Some(nc) = chars.next() {
                    if nc == '\x07' {
                        break;
                    }
                    if nc == '\x1b' && chars.peek() == Some(&'\\') {
                        let _ = chars.next();
                        break;
                    }
                }
            }
            Some(_) => {
                let _ = chars.next();
            }
            None => {}
        }
    }
    out
}

/// True when the bottom-most lines of a screen capture show an active agent chat composer bar
/// (`? for shortcuts`, `esc to interrupt`, `ctrl+c to interrupt`, `ask codex to do anything`).
/// Unlike [`has_bottom_active_chat_chrome`], this intentionally does NOT treat `context left`
/// or `shift+tab` alone as chat composer chrome because Codex keeps `context left` visible
/// beneath `request_user_input` prompts.
fn has_bottom_chat_composer_chrome(bottom: &[&str]) -> bool {
    bottom.iter().any(|l| {
        let ll = l.to_ascii_lowercase();
        ll.contains("? for shortcuts")
            || ll.contains("esc to interrupt")
            || ll.contains("ctrl+c to interrupt")
            || ll.contains("ask codex to do anything")
    })
}

/// True when `line` matches a selector navigation/submit/approval footer line of AGY,
/// Claude Code, or Codex CLI.
fn is_interactive_question_footer(line: &str) -> bool {
    let fl = line.to_ascii_lowercase();
    let has_nav_and_action = fl.contains("navigate")
        && [
            "submit",
            "select",
            "toggle",
            "skip",
            "cancel",
            "confirm",
            "next",
            "prev",
            "continue",
            "switch",
            "back",
            "amend",
            "edit/expand",
            "expand",
            "ctrl+g",
        ]
        .iter()
        .any(|kw| fl.contains(kw));
    let has_amend_or_expand_footer = (fl.contains("tab amend")
        || fl.contains("tab to amend")
        || fl.contains("edit/expand")
        || fl.contains("ctrl+g"))
        && (fl.contains("esc") || fl.contains("navigate") || fl.contains("↑") || fl.contains("↓"));
    let has_submit_and_modifier = [
        "enter to submit",
        "enter to select",
        "enter to confirm",
        "enter to continue",
        "enter submit",
        "enter confirm",
        "enter continue",
    ]
    .iter()
    .any(|kw| fl.contains(kw))
        && [
            "tab",
            "esc",
            "cancel",
            "skip",
            "back",
            "notes",
            "unanswered",
            "navigate",
            "select",
            "toggle",
            "next",
            "prev",
            "↑",
            "↓",
            "up/down",
        ]
        .iter()
        .any(|kw| fl.contains(kw));
    let has_toggle = (fl.contains("space to toggle") || fl.contains("space toggle"))
        && [
            "enter", "esc", "navigate", "↑", "↓", "cancel", "submit", "confirm", "skip",
        ]
        .iter()
        .any(|kw| fl.contains(kw));
    let has_writein_footer = (fl.contains("enter to submit") || fl.contains("enter submit"))
        && (fl.contains("esc back")
            || fl.contains("esc to cancel")
            || fl.contains("esc cancel")
            || fl.contains("esc to go back"));
    let has_codex_notes = fl.contains("tab or esc to add notes")
        || fl.contains("enter to submit answer")
        || (fl.contains("unanswered") && fl.contains("enter") && fl.contains("submit"));
    has_nav_and_action
        || has_amend_or_expand_footer
        || has_submit_and_modifier
        || has_toggle
        || has_writein_footer
        || has_codex_notes
}

fn is_footer_status_continuation(line: &str) -> bool {
    let fl = line.to_ascii_lowercase();
    fl.contains("esc to cancel")
        || fl.contains("esc cancel")
        || fl.contains("context left")
        || fl.contains("shift+tab")
        || fl.contains("edit/expand")
        || fl.contains("tab amend")
        || fl.starts_with("auto ·")
        || fl.contains(" · high")
        || fl.contains(" · medium")
        || fl.contains(" · low")
}

/// Kind of active interactive TUI prompt detected on a pane screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InteractivePromptKind {
    Permission,
    Question,
}

/// Keystroke sequence needed to enter write-in input mode for a write-in option.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WriteInTrigger {
    Direct,
    Enter,
    Tab,
}

/// One numbered option row extracted from an interactive TUI chooser or permission prompt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InteractivePromptOption {
    pub index: usize,
    pub number: u8,
    pub label: String,
    pub description: Option<String>,
    pub active: bool,
    pub checked: bool,
    pub recommended: bool,
    pub is_write_in: bool,
    pub write_in_trigger: WriteInTrigger,
}

/// Structured representation of an active interactive permission or question prompt parsed
/// from a terminal capture.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParsedInteractivePrompt {
    pub kind: InteractivePromptKind,
    pub header: Option<String>,
    pub title: String,
    pub reason: Option<String>,
    pub command_preview: Option<String>,
    pub multi_select: bool,
    pub in_write_in_mode: bool,
    pub active_index: usize,
    pub step_current: Option<usize>,
    pub step_total: Option<usize>,
    pub has_prev: bool,
    pub has_next: bool,
    pub has_amend: bool,
    pub has_expand: bool,
    pub options: Vec<InteractivePromptOption>,
}

/// Locate the active TUI menu footer near the bottom of `window`, supporting both single-line
/// footers and multi-line wrapped/split footers (such as AGY's `↑/↓ Navigate · tab Amend · ...`
/// above `esc to cancel · ...`). Returns `(footer_start_idx_in_window, footer_text, lowercased_footer_text)`.
fn find_interactive_menu_footer(window: &[&str]) -> Option<(usize, String, String)> {
    let bottom_start = window.len().saturating_sub(6);
    let bottom = &window[bottom_start..];
    for i in (0..bottom.len()).rev() {
        // Keep the footer anchored within the bottom 4 non-empty lines unless only 1-2 short
        // status/continuation lines sit beneath it.
        let dist_from_end = bottom.len() - 1 - i;
        if dist_from_end >= 4
            && !bottom[i + 1..]
                .iter()
                .all(|l| is_footer_status_continuation(l))
        {
            continue;
        }
        if parse_question_option_line(bottom[i]).is_some() {
            continue;
        }
        if is_interactive_question_footer(bottom[i]) {
            let mut combined = bottom[i].to_string();
            if i + 1 < bottom.len() && is_footer_status_continuation(bottom[i + 1]) {
                combined.push(' ');
                combined.push_str(bottom[i + 1]);
            }
            if i + 2 < bottom.len()
                && is_footer_status_continuation(bottom[i + 1])
                && is_footer_status_continuation(bottom[i + 2])
            {
                combined.push(' ');
                combined.push_str(bottom[i + 2]);
            }
            let lower = combined.to_ascii_lowercase();
            return Some((bottom_start + i, combined, lower));
        }
        if i + 1 < bottom.len()
            && parse_question_option_line(bottom[i + 1]).is_none()
            && is_footer_status_continuation(bottom[i + 1])
        {
            let mut combined = format!("{} {}", bottom[i], bottom[i + 1]);
            if i + 2 < bottom.len() && is_footer_status_continuation(bottom[i + 2]) {
                combined.push(' ');
                combined.push_str(bottom[i + 2]);
            }
            if is_interactive_question_footer(&combined) {
                let lower = combined.to_ascii_lowercase();
                return Some((bottom_start + i, combined, lower));
            }
        }
    }
    None
}

struct ParsedInteractiveDialog<'a> {
    body: &'a [&'a str],
    body_start_in_clean: usize,
    box_header: Option<String>,
    footer_text: String,
    footer_lower: String,
    option_count: usize,
    has_cursor_or_checkbox: bool,
    option_texts_lower: Vec<String>,
}

fn unbox_line(raw: &str) -> &str {
    let trimmed_start = raw.trim_start();
    if let Some(after_left) = trimmed_start.strip_prefix('│') {
        let trimmed_end = after_left.trim_end();
        if let Some(inner) = trimmed_end.strip_suffix('│') {
            let inner = inner.strip_prefix(' ').unwrap_or(inner);
            return inner.strip_suffix(' ').unwrap_or(inner);
        }
    }
    raw
}

fn leading_indent(raw: &str) -> usize {
    raw.chars().take_while(|c| c.is_whitespace()).count()
}

fn is_permission_box_header(line: &str) -> bool {
    matches!(
        line.trim().to_ascii_lowercase().as_str(),
        "command" | "bash command" | "permission" | "tool permission"
    )
}

struct OptionRowParts<'a> {
    indent: usize,
    number: u8,
    has_cursor: bool,
    has_checkbox: bool,
    checked: bool,
    text: &'a str,
}

fn parse_option_row(raw_line: &str) -> Option<OptionRowParts<'_>> {
    let indent = leading_indent(raw_line);
    let mut s = raw_line[raw_line
        .char_indices()
        .nth(indent)
        .map_or(raw_line.len(), |(idx, _)| idx)..]
        .trim_end();
    let mut has_cursor = false;
    if let Some(first) = s.chars().next() {
        if matches!(first, '>' | '❯' | '›' | '▸' | '▶') {
            has_cursor = true;
            s = s[first.len_utf8()..].trim_start();
        }
    }
    let mut chars = s.chars();
    let digit = chars.next()?;
    if !('1'..='9').contains(&digit) || chars.next() != Some('.') {
        return None;
    }
    let after_dot = chars.as_str();
    if !after_dot.starts_with(char::is_whitespace) {
        return None;
    }
    let mut rest = after_dot.trim_start();
    let mut has_checkbox = false;
    let mut checked = false;
    for (prefix, is_checked) in [
        ("[ ]", false),
        ("[x]", true),
        ("[X]", true),
        ("[✓]", true),
        ("[✔]", true),
        ("☐", false),
        ("☑", true),
    ] {
        if let Some(after_cb) = rest.strip_prefix(prefix) {
            has_checkbox = true;
            checked = is_checked;
            rest = after_cb.trim_start();
            break;
        }
    }
    Some(OptionRowParts {
        indent,
        number: digit as u8 - b'0',
        has_cursor,
        has_checkbox,
        checked,
        text: rest,
    })
}

fn strip_option_prefix_and_checkbox(line: &str) -> Option<(u8, bool, bool, String)> {
    let row = parse_option_row(line)?;
    let lower_with_cb = if row.has_checkbox {
        let mut s = line.trim_start();
        if let Some(first) = s.chars().next() {
            if matches!(first, '>' | '❯' | '›' | '▸' | '▶') {
                s = s[first.len_utf8()..].trim_start();
            }
        }
        let rest = s.get(2..).unwrap_or("").trim_start();
        rest.to_ascii_lowercase()
    } else {
        row.text.to_ascii_lowercase()
    };
    Some((row.number, row.has_cursor, row.has_checkbox, lower_with_cb))
}

/// Parse a numbered TUI chooser row (`[>❯›▸▶]? [1-9]. [checkbox]? <text>`), returning
/// `(option_number, has_cursor_marker, has_checkbox_marker)`.
fn parse_question_option_line(line: &str) -> Option<(u8, bool, bool)> {
    let (num, has_cursor, has_checkbox, _) = strip_option_prefix_and_checkbox(line)?;
    Some((num, has_cursor, has_checkbox))
}

fn is_question_tabs_line(line: &str) -> bool {
    let t = line.trim();
    (t.contains('☐') || t.contains('☑'))
        && (t.contains('✔') || t.contains('✓') || t.matches('☐').count() >= 2)
}

/// Parse a `Question X/Y` / `Question X of Y` / `问题 X/Y` header, returning
/// `(step_current, step_total, optional_inline_title)`.
fn parse_question_step_line(line: &str) -> Option<(usize, usize, Option<String>)> {
    let t = line.trim();
    let lower = t.to_ascii_lowercase();
    let rest = if lower.starts_with("question") {
        &t["question".len()..]
    } else {
        t.strip_prefix("问题")?
    };
    let rest = rest.trim_start();
    if rest.is_empty() || !rest.chars().next().is_some_and(|c| c.is_ascii_digit()) {
        return None;
    }
    let cur_digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    let step_current: usize = cur_digits.parse().ok()?;
    let after_cur = rest[cur_digits.len()..].trim_start();
    let after_sep = if let Some(s) = after_cur.strip_prefix('/') {
        s
    } else if after_cur.len() >= 2
        && after_cur[..2].eq_ignore_ascii_case("of")
        && after_cur[2..]
            .chars()
            .next()
            .is_some_and(|c| c.is_whitespace() || c.is_ascii_digit())
    {
        &after_cur[2..]
    } else {
        return None;
    };
    let after_sep = after_sep.trim_start();
    let total_digits: String = after_sep
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    if total_digits.is_empty() {
        return None;
    }
    let step_total: usize = total_digits.parse().ok()?;
    let mut tail = after_sep[total_digits.len()..].trim_start();
    if let Some(after_paren) = tail.strip_prefix('(') {
        let close = after_paren.find(')')?;
        tail = after_paren[close + 1..].trim_start();
    }
    if tail.is_empty() {
        return Some((step_current, step_total, None));
    }
    let inline = {
        let s = tail
            .strip_prefix(':')
            .or_else(|| tail.strip_prefix('：'))?
            .trim();
        (!s.is_empty()).then(|| s.to_string())
    };
    Some((step_current, step_total, inline))
}

fn line_is_question_header_or_tabs(line: &str) -> bool {
    let t = line.trim();
    let tl = t.to_ascii_lowercase();
    let is_q = tl == "question"
        || tl.starts_with("question:")
        || tl.starts_with("question ")
        || (t.starts_with("问题") && (t.contains('/') || t.contains('：') || t.contains(':')));
    is_q || is_question_tabs_line(t) || parse_question_step_line(t).is_some()
}

fn parse_interactive_dialog<'a>(clean_lines: &'a [&'a str]) -> Option<ParsedInteractiveDialog<'a>> {
    if clean_lines.len() < 3 {
        return None;
    }
    let window_start = clean_lines.len().saturating_sub(36);
    let window = &clean_lines[window_start..];
    let bottom4 = &window[window.len().saturating_sub(4)..];
    if has_bottom_chat_composer_chrome(bottom4) {
        return None;
    }
    let (footer_idx, footer_text, footer_lower) = find_interactive_menu_footer(window)?;
    let raw_body = &window[..footer_idx];
    if raw_body.is_empty() {
        return None;
    }

    let mut dialog_start = 0usize;
    let mut box_header: Option<String> = None;
    let mut seen_opt_one = false;
    for i in (0..raw_body.len()).rev() {
        let l = raw_body[i];
        if is_tui_divider_line(l) {
            dialog_start = i + 1;
            let mut k = i;
            while k > 0 && is_tui_divider_line(raw_body[k - 1]) {
                k -= 1;
            }
            if k > 0 && is_permission_box_header(raw_body[k - 1]) {
                box_header = Some(raw_body[k - 1].trim().to_string());
            }
            break;
        }
        if let Some((num, _, _)) = parse_question_option_line(l) {
            if seen_opt_one {
                dialog_start = i + 1;
                break;
            }
            if num == 1 {
                seen_opt_one = true;
            }
            continue;
        }
        if seen_opt_one && (l.starts_with("? ") || l.starts_with("● ") || l.starts_with("▸ ")) {
            dialog_start = i + 1;
            break;
        }
        if line_is_question_header_or_tabs(l)
            && !l.eq_ignore_ascii_case("question")
            && l.trim() != "问题"
        {
            dialog_start = i;
            break;
        }
    }
    let body = &raw_body[dialog_start..];
    if body.is_empty() {
        return None;
    }

    let mut option_count = 0usize;
    let mut has_cursor_or_checkbox = false;
    let mut option_texts_lower = Vec::new();
    for line in body {
        if let Some((_, cur, chk, text_lower)) = strip_option_prefix_and_checkbox(line) {
            option_count += 1;
            if cur || chk {
                has_cursor_or_checkbox = true;
            }
            option_texts_lower.push(text_lower);
        }
    }

    Some(ParsedInteractiveDialog {
        body,
        body_start_in_clean: window_start + dialog_start,
        box_header,
        footer_text,
        footer_lower,
        option_count,
        has_cursor_or_checkbox,
        option_texts_lower,
    })
}

fn is_permission_dialog(dialog: &ParsedInteractiveDialog<'_>) -> bool {
    if dialog.option_count < 2 || !dialog.has_cursor_or_checkbox {
        return false;
    }
    let has_question_header = dialog
        .body
        .iter()
        .any(|l| line_is_question_header_or_tabs(l));
    let fl = &dialog.footer_lower;
    let has_footer_perm_cue = fl.contains("tab amend")
        || fl.contains("tab to amend")
        || fl.contains("edit/expand")
        || fl.contains("ctrl+g");
    let has_strong_body_cue = dialog.body.iter().any(|l| {
        let ll = l.to_ascii_lowercase();
        ll.contains("run this command?")
            || ll.contains("requesting permission")
            || ll.contains("do you want to proceed")
            || ll.contains("do you want to run")
            || ll.contains("would you like to run")
            || ll.contains("allow this command")
            || ll.contains("allow this tool")
            || ll.contains("allow execution")
            || ll.contains("approve this command")
            || ll.contains("approve tool")
            || ll.contains("permission required")
            || ll.contains("execute this command?")
            || ll.trim() == "run command?"
    });
    let has_reason_line = dialog
        .body
        .iter()
        .any(|l| l.trim_start().to_ascii_lowercase().starts_with("reason:"));
    let has_perm_framing =
        has_footer_perm_cue || has_strong_body_cue || (!has_question_header && has_reason_line);
    if !has_perm_framing {
        return false;
    }
    let has_approve_option = dialog.option_texts_lower.iter().any(|opt| {
        opt.starts_with("yes")
            || opt.starts_with("allow")
            || opt.starts_with("always allow")
            || opt.starts_with("approve")
            || opt.starts_with("run ")
            || opt.starts_with("run,")
            || opt == "run"
            || opt.starts_with("proceed")
            || opt.starts_with("confirm")
            || opt.starts_with("accept")
            || opt.starts_with("grant")
    });
    let has_reject_option = dialog.option_texts_lower.iter().any(|opt| {
        opt.starts_with("no")
            || opt.starts_with("deny")
            || opt.starts_with("reject")
            || opt.starts_with("cancel")
            || opt.starts_with("decline")
            || opt.starts_with("abort")
    });
    has_approve_option && has_reject_option
}

fn dialog_has_active_question_writein(dialog: &ParsedInteractiveDialog<'_>) -> bool {
    let fl = &dialog.footer_lower;
    let has_header = dialog
        .body
        .iter()
        .any(|l| line_is_question_header_or_tabs(l));
    let footer_allows_writein =
        (fl.contains("submit") || fl.contains("confirm") || fl.contains("select"))
            && (fl.contains("esc")
                || fl.contains("back")
                || fl.contains("cancel")
                || fl.contains("notes"));
    let has_writein_cue = dialog.body.iter().any(|l| {
        let lt = l.trim_start();
        let ll = lt.to_ascii_lowercase();
        lt.starts_with('>')
            || lt.starts_with('❯')
            || lt.starts_with('›')
            || ll.contains("write-in")
            || ll.contains("type something")
            || ll.starts_with("notes:")
            || ll.starts_with("your answer")
    });
    has_header && footer_allows_writein && has_writein_cue
}

/// Detect whether terminal screen text displays an interactive command/tool permission approval
/// prompt (e.g. AGY `Command / Reason: / Requesting permission for: / Run this command?`,
/// Claude `Do you want to proceed?`, or Codex command approval).
pub fn detect_interactive_permission_prompt(agent: AgentKind, text: &str) -> Option<&'static str> {
    if agent == AgentKind::Shell {
        return None;
    }
    let prep = PreparedPromptInput::new(text)?;
    if detect_folder_trust_prepared(agent, &prep).is_some()
        || detect_codex_update_prepared(agent, &prep).is_some()
    {
        return None;
    }
    let clean = strip_ansi_escapes_cow(text);
    let non_empty: Vec<&str> = clean
        .lines()
        .map(|l| unbox_line(l).trim())
        .filter(|l| !l.is_empty())
        .collect();
    let dialog = parse_interactive_dialog(&non_empty)?;
    if !is_permission_dialog(&dialog) {
        return None;
    }
    Some(permission_prompt_reason(agent))
}

fn permission_prompt_reason(agent: AgentKind) -> &'static str {
    match agent {
        AgentKind::Agy => "command permission awaiting approval in AGY",
        AgentKind::Claude => "command permission awaiting approval in Claude",
        AgentKind::Codex => "command permission awaiting approval in Codex",
        AgentKind::Dsh => "command permission awaiting approval in DSH",
        AgentKind::Shell => unreachable!(),
    }
}

/// Detect whether terminal screen text displays an interactive multi-choice / single-choice /
/// Write-in question widget from AGY (`ask_question`), Claude Code (`AskUserQuestion`), or
/// Codex CLI (`request_user_input`).
///
/// Walks bottom-up from an active selector footer near the bottom of the capture to isolate ONLY
/// the bottom-most chooser dialog so numbered lists earlier in scrollback never bleed in.
pub fn detect_interactive_question_prompt(agent: AgentKind, text: &str) -> Option<&'static str> {
    if agent == AgentKind::Shell {
        return None;
    }
    let prep = PreparedPromptInput::new(text)?;
    if detect_folder_trust_prepared(agent, &prep).is_some()
        || detect_codex_update_prepared(agent, &prep).is_some()
    {
        return None;
    }
    let clean = strip_ansi_escapes_cow(text);
    let non_empty: Vec<&str> = clean
        .lines()
        .map(|l| unbox_line(l).trim())
        .filter(|l| !l.is_empty())
        .collect();
    let dialog = parse_interactive_dialog(&non_empty)?;
    if is_permission_dialog(&dialog) {
        return None;
    }

    let active_writein = dialog_has_active_question_writein(&dialog);
    if (dialog.option_count >= 2 && dialog.has_cursor_or_checkbox) || active_writein {
        Some(question_prompt_reason(agent))
    } else {
        None
    }
}

fn question_prompt_reason(agent: AgentKind) -> &'static str {
    match agent {
        AgentKind::Agy => "interactive question awaiting selection in AGY",
        AgentKind::Claude => "interactive question awaiting selection in Claude",
        AgentKind::Codex => "interactive question awaiting selection in Codex",
        AgentKind::Dsh => "interactive question awaiting selection in DSH",
        AgentKind::Shell => unreachable!(),
    }
}

fn is_cjk_char(ch: char) -> bool {
    ('\u{3000}'..='\u{9fff}').contains(&ch) || ('\u{ff00}'..='\u{ffef}').contains(&ch)
}

fn join_wrapped_text(prev: &str, next: &str) -> String {
    if prev.is_empty() {
        return next.to_string();
    }
    if next.is_empty() {
        return prev.to_string();
    }
    let last = prev.chars().last();
    let first = next.chars().next();
    if matches!((last, first), (Some(l), Some(f)) if is_cjk_char(l) && is_cjk_char(f)) {
        format!("{prev}{next}")
    } else {
        format!("{prev} {next}")
    }
}

fn strip_recommended_tag(raw: &str) -> (String, bool) {
    let mut recommended = false;
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while !rest.is_empty() {
        let matched_len = if rest.starts_with('(') || rest.starts_with('（') {
            let open_ch = rest.chars().next().unwrap_or('(');
            let close_ch = if open_ch == '（' { '）' } else { ')' };
            let after_open = &rest[open_ch.len_utf8()..];
            after_open.find(close_ch).and_then(|end_rel| {
                let inner = after_open[..end_rel].trim();
                if inner.eq_ignore_ascii_case("recommended") || inner == "推荐" {
                    Some(open_ch.len_utf8() + end_rel + close_ch.len_utf8())
                } else {
                    None
                }
            })
        } else {
            None
        };
        if let Some(len) = matched_len {
            recommended = true;
            rest = &rest[len..];
            continue;
        }
        if let Some(ch) = rest.chars().next() {
            out.push(ch);
            rest = &rest[ch.len_utf8()..];
        }
    }
    let collapsed = out.split_whitespace().collect::<Vec<_>>().join(" ");
    (collapsed, recommended)
}

fn is_write_in_option_label(label: &str) -> bool {
    let trimmed = label.trim();
    if trimmed.is_empty() {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    let base = lower
        .trim_end_matches("...")
        .trim_end_matches('…')
        .trim_end_matches('.')
        .trim();
    matches!(
        base,
        "write-in" | "type something" | "other" | "something else" | "custom" | "none of the above"
    ) || lower.starts_with("type your own answer")
        || lower.ends_with("write-in")
        || lower.ends_with("write-in...")
        || lower.ends_with("write-in…")
        || matches!(
            trimmed,
            "自定义" | "自定义输入" | "自定义回答" | "自定义选项" | "输入其他" | "其他"
        )
}

fn resolve_write_in_trigger(
    is_write_in: bool,
    label: &str,
    agent: AgentKind,
    footer_lower: &str,
) -> WriteInTrigger {
    if !is_write_in {
        return WriteInTrigger::Enter;
    }
    let clean = label.trim().trim_end_matches('.');
    if clean.eq_ignore_ascii_case("none of the above") && footer_lower.contains("tab") {
        WriteInTrigger::Tab
    } else if clean.eq_ignore_ascii_case("type something")
        && (agent == AgentKind::Claude || footer_lower.contains("enter to select"))
    {
        WriteInTrigger::Direct
    } else {
        WriteInTrigger::Enter
    }
}

fn has_ascii_word(haystack_lower: &str, word: &str) -> bool {
    let bytes = haystack_lower.as_bytes();
    let wlen = word.len();
    let mut idx = 0usize;
    while let Some(rel) = haystack_lower[idx..].find(word) {
        let start = idx + rel;
        let end = start + wlen;
        let before_ok = start == 0 || !bytes[start - 1].is_ascii_alphanumeric();
        let after_ok = end == bytes.len() || !bytes[end].is_ascii_alphanumeric();
        if before_ok && after_ok {
            return true;
        }
        idx = start + 1;
    }
    false
}

fn is_permission_prompt_question(trimmed: &str) -> bool {
    let lower = trimmed.trim().to_ascii_lowercase();
    let no_q = lower.trim_end_matches('?').trim();
    matches!(
        no_q,
        "run this command"
            | "run command"
            | "do you want to proceed"
            | "do you want to run"
            | "allow this command"
            | "allow this tool"
            | "execute this command"
    ) || lower.starts_with("do you want to run ")
        || lower.starts_with("would you like to run")
        || lower.starts_with("approve ")
}

fn anchor_option_block_start(raw_body: &[&str], trimmed_body: &[&str]) -> usize {
    let mut prev_num = u8::MAX;
    let mut first_opt_idx: Option<usize> = None;
    let mut opt_count = 0usize;
    for i in (0..trimmed_body.len()).rev() {
        let t = trimmed_body[i];
        if is_tui_divider_line(t) {
            if opt_count > 0 {
                break;
            }
            continue;
        }
        if let Some((num, _, _)) = parse_question_option_line(t) {
            if opt_count == 0 || num < prev_num {
                opt_count += 1;
                prev_num = num;
                first_opt_idx = Some(i);
                if num == 1 {
                    break;
                }
                continue;
            }
            break;
        }
        if opt_count == 0 {
            if t.starts_with('>')
                || t.starts_with('❯')
                || t.starts_with('›')
                || t.ends_with(['?', '？', ':', '：'])
                || line_is_question_header_or_tabs(t)
            {
                return trimmed_body.len();
            }
        } else if leading_indent(raw_body[i]) == 0
            && (t.ends_with(['?', '？', ':', '：']) || line_is_question_header_or_tabs(t))
        {
            break;
        }
    }
    if opt_count > 0 {
        first_opt_idx.unwrap_or(trimmed_body.len())
    } else {
        trimmed_body.len()
    }
}

struct PermissionPreFields {
    header: Option<String>,
    reason: Option<String>,
    command_preview: Option<String>,
    title: String,
}

fn strip_ci_label<'a>(line: &'a str, label: &str) -> Option<&'a str> {
    if line.len() < label.len() || !line.is_char_boundary(label.len()) {
        return None;
    }
    if !line[..label.len()].eq_ignore_ascii_case(label) {
        return None;
    }
    let rest = line[label.len()..].trim_start();
    rest.strip_prefix(':').map(str::trim_start)
}

fn extract_permission_pre_fields(
    pre_raw: &[&str],
    pre_trimmed: &[&str],
    box_header: Option<String>,
) -> PermissionPreFields {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Mode {
        Top,
        Reason,
        Command,
        Prompt,
    }
    let mut header = box_header;
    let mut mode = Mode::Top;
    let mut reason_lines: Vec<String> = Vec::new();
    let mut cmd_lines: Vec<String> = Vec::new();
    let mut prompt_lines: Vec<String> = Vec::new();
    let mut loose_cmd_lines: Vec<String> = Vec::new();

    for (raw, t) in pre_raw.iter().zip(pre_trimmed.iter()) {
        if t.is_empty() || is_tui_divider_line(t) {
            continue;
        }
        if mode == Mode::Top
            && reason_lines.is_empty()
            && cmd_lines.is_empty()
            && loose_cmd_lines.is_empty()
            && is_permission_box_header(t)
        {
            header = Some((*t).to_string());
            continue;
        }
        if let Some(after) = strip_ci_label(t, "reason") {
            mode = Mode::Reason;
            if !after.is_empty() {
                reason_lines.push(after.to_string());
            }
            continue;
        }
        if let Some(after) = strip_ci_label(t, "requesting permission for") {
            mode = Mode::Command;
            if !after.is_empty() {
                cmd_lines.push(after.to_string());
            }
            continue;
        }
        if is_permission_prompt_question(t) {
            mode = Mode::Prompt;
            prompt_lines.push((*t).to_string());
            continue;
        }
        match mode {
            Mode::Reason => reason_lines.push((*t).to_string()),
            Mode::Command => cmd_lines.push(raw.strip_prefix("  ").unwrap_or(raw).to_string()),
            Mode::Prompt => prompt_lines.push((*t).to_string()),
            Mode::Top => loose_cmd_lines.push(raw.strip_prefix("  ").unwrap_or(raw).to_string()),
        }
    }

    let reason = reason_lines
        .into_iter()
        .fold(String::new(), |acc, s| join_wrapped_text(&acc, &s))
        .trim()
        .to_string();
    let cmd_source = if cmd_lines.is_empty() {
        loose_cmd_lines
    } else {
        cmd_lines
    };
    let command_preview = cmd_source.join("\n").trim().to_string();
    let title = {
        let joined = prompt_lines.join(" ");
        let trimmed = joined.trim();
        if trimmed.is_empty() {
            "Allow this action?".to_string()
        } else {
            trimmed.to_string()
        }
    };
    PermissionPreFields {
        header: header.filter(|h| !h.trim().is_empty()),
        reason: (!reason.is_empty()).then_some(reason),
        command_preview: (!command_preview.is_empty()).then_some(command_preview),
        title,
    }
}

/// Parse an active interactive TUI permission or question prompt from terminal output into a
/// structured [`ParsedInteractivePrompt`].
///
/// Reuses [`parse_interactive_dialog`] and [`is_permission_dialog`] so classification stays in
/// lockstep with [`detect_interactive_permission_prompt`] and
/// [`detect_interactive_question_prompt`]. Returns `None` for `AgentKind::Shell`, empty captures,
/// folder-trust / Codex update startup modals, scrolled-up historical dialogs, or normal chat
/// chrome.
pub fn parse_interactive_prompt(agent: AgentKind, text: &str) -> Option<ParsedInteractivePrompt> {
    if agent == AgentKind::Shell || text.trim().is_empty() {
        return None;
    }
    if detect_folder_trust_prompt(agent, text).is_some()
        || detect_codex_update_prompt(agent, text).is_some()
        || detect_auth_login_prompt(agent, text).is_some()
    {
        return None;
    }

    let clean = strip_ansi_escapes(text);
    let mut raw_non_empty: Vec<&str> = Vec::new();
    let mut trimmed_non_empty: Vec<&str> = Vec::new();
    for line in clean.lines() {
        let unboxed = unbox_line(line).trim_end();
        let trimmed = unboxed.trim();
        if trimmed.is_empty() {
            continue;
        }
        raw_non_empty.push(unboxed);
        trimmed_non_empty.push(trimmed);
    }

    let dialog = parse_interactive_dialog(&trimmed_non_empty)?;
    let is_perm = is_permission_dialog(&dialog);
    let active_writein_guard = !is_perm && dialog_has_active_question_writein(&dialog);
    let has_interactive_body = is_perm
        || active_writein_guard
        || (dialog.option_count >= 2 && dialog.has_cursor_or_checkbox);
    if !has_interactive_body {
        return None;
    }

    let raw_body =
        &raw_non_empty[dialog.body_start_in_clean..dialog.body_start_in_clean + dialog.body.len()];
    let first_opt_idx = anchor_option_block_start(raw_body, dialog.body);
    let pre_raw = &raw_body[..first_opt_idx];
    let pre_trimmed = &dialog.body[..first_opt_idx];
    let opt_raw = &raw_body[first_opt_idx..];
    let opt_trimmed = &dialog.body[first_opt_idx..];

    struct OptionAcc {
        option: InteractivePromptOption,
        indent: usize,
        description: String,
    }
    let mut accs: Vec<OptionAcc> = Vec::new();
    let mut has_any_checkbox = false;

    for (raw, t) in opt_raw.iter().zip(opt_trimmed.iter()) {
        if t.is_empty() || is_tui_divider_line(t) {
            continue;
        }
        if let Some(row) = parse_option_row(raw) {
            if row.has_checkbox {
                has_any_checkbox = true;
            }
            let (label_clean, recommended) = strip_recommended_tag(row.text);
            let final_label = if label_clean.is_empty() {
                row.text.trim().to_string()
            } else {
                label_clean
            };
            let is_write_in = is_write_in_option_label(&final_label);
            let write_in_trigger =
                resolve_write_in_trigger(is_write_in, &final_label, agent, &dialog.footer_lower);
            let idx = accs.len();
            accs.push(OptionAcc {
                option: InteractivePromptOption {
                    index: idx,
                    number: row.number,
                    label: final_label,
                    description: None,
                    active: row.has_cursor,
                    checked: row.checked,
                    recommended,
                    is_write_in,
                    write_in_trigger,
                },
                indent: row.indent,
                description: String::new(),
            });
            continue;
        }
        if let Some(prev) = accs.last_mut() {
            let line_indent = leading_indent(raw);
            let is_desc = (line_indent >= prev.indent + 3 && prev.indent <= 4)
                || (line_indent >= prev.indent + 2 && !prev.description.is_empty())
                || (line_indent >= prev.indent + 2
                    && prev.description.is_empty()
                    && !prev.option.is_write_in
                    && prev.option.label.chars().count() < 28
                    && !t.ends_with(['?', '？']));
            if is_desc {
                prev.description = join_wrapped_text(&prev.description, t);
            } else {
                prev.option.label = join_wrapped_text(&prev.option.label, t);
            }
        }
    }

    let options: Vec<InteractivePromptOption> = accs
        .into_iter()
        .map(|mut a| {
            let desc = a.description.trim().to_string();
            a.option.description = (!desc.is_empty()).then_some(desc);
            a.option
        })
        .collect();

    let active_index = options.iter().position(|o| o.active).unwrap_or(0);
    let fl = &dialog.footer_lower;

    if is_perm {
        if options.len() < 2 {
            return None;
        }
        let pre = extract_permission_pre_fields(pre_raw, pre_trimmed, dialog.box_header);
        return Some(ParsedInteractivePrompt {
            kind: InteractivePromptKind::Permission,
            header: pre.header,
            title: pre.title,
            reason: pre.reason,
            command_preview: pre.command_preview,
            multi_select: false,
            in_write_in_mode: false,
            active_index,
            step_current: None,
            step_total: None,
            has_prev: false,
            has_next: false,
            has_amend: fl.contains("tab amend")
                || fl.contains("tab to amend")
                || has_ascii_word(fl, "amend"),
            has_expand: fl.contains("ctrl+g") || fl.contains("edit/expand"),
            options,
        });
    }

    let mut step_current: Option<usize> = None;
    let mut step_total: Option<usize> = None;
    let mut inline_title = String::new();
    let mut has_question_banner = false;
    let mut title_lines: Vec<&str> = Vec::new();
    let mut in_write_in_cue = false;

    for t in pre_trimmed {
        if t.is_empty() || is_tui_divider_line(t) {
            continue;
        }
        if is_question_tabs_line(t) {
            has_question_banner = true;
            continue;
        }
        if t.eq_ignore_ascii_case("question") || *t == "问题" {
            has_question_banner = true;
            continue;
        }
        if let Some((cur, total, inline)) = parse_question_step_line(t) {
            step_current = Some(cur);
            step_total = Some(total);
            has_question_banner = true;
            if let Some(rest) = inline {
                inline_title = rest;
            }
            continue;
        }
        let ll = t.to_ascii_lowercase();
        if t.starts_with('>')
            || t.starts_with('❯')
            || t.starts_with('›')
            || ll.starts_with("write-in")
            || ll.starts_with("type something")
            || ll.starts_with("notes:")
            || ll.starts_with("your answer")
        {
            in_write_in_cue = true;
            continue;
        }
        title_lines.push(t);
    }

    let footer_has_toggle = fl.contains("space to toggle") || fl.contains("space toggle");
    let footer_allows_writein =
        (fl.contains("submit") || fl.contains("confirm") || fl.contains("select"))
            && (fl.contains("esc")
                || fl.contains("back")
                || fl.contains("cancel")
                || fl.contains("notes"));
    let in_write_in_mode = options.is_empty()
        && (has_question_banner || step_current.is_some())
        && in_write_in_cue
        && footer_allows_writein;
    if !in_write_in_mode && options.len() < 2 {
        return None;
    }

    let multi_select = has_any_checkbox || footer_has_toggle;
    let title = if !inline_title.is_empty() {
        inline_title
    } else if !title_lines.is_empty() {
        title_lines.join(" ")
    } else {
        "Choose an option".to_string()
    };

    Some(ParsedInteractivePrompt {
        kind: InteractivePromptKind::Question,
        header: None,
        title,
        reason: None,
        command_preview: None,
        multi_select,
        in_write_in_mode,
        active_index,
        step_current,
        step_total,
        has_prev: dialog.footer_text.contains('←')
            || has_ascii_word(fl, "prev")
            || has_ascii_word(fl, "switch")
            || fl.contains("←/→"),
        has_next: dialog.footer_text.contains('→')
            || has_ascii_word(fl, "next")
            || has_ascii_word(fl, "switch")
            || fl.contains("←/→"),
        has_amend: false,
        has_expand: false,
        options,
    })
}

/// True when `reason` matches any of the static heuristic interactive/startup prompt strings
/// produced by [`detect_folder_trust_prompt`], [`detect_codex_update_prompt`],
/// [`detect_interactive_permission_prompt`], or [`detect_interactive_question_prompt`].
pub fn is_heuristic_interactive_prompt_reason(reason: Option<&str>) -> bool {
    matches!(
        reason.map(str::trim),
        Some(
            "codex waiting for folder trust approval"
                | "claude waiting for folder trust approval"
                | "claude waiting for mcp server approval"
                | "agy waiting for folder trust approval"
                | "codex waiting on update prompt"
                | "agy waiting for oauth sign-in"
                | "claude waiting for oauth sign-in"
                | "codex waiting for oauth sign-in"
                | "command permission awaiting approval in AGY"
                | "command permission awaiting approval in Claude"
                | "command permission awaiting approval in Codex"
                | "interactive question awaiting selection in AGY"
                | "interactive question awaiting selection in Claude"
                | "interactive question awaiting selection in Codex"
                | "interactive question awaiting selection"
        )
    )
}

/// Detect any interactive blocking prompt (folder-trust confirmation, Codex `Update available`,
/// OAuth sign-in / authorization-code modal, interactive command/tool permission approval,
/// or active question chooser across Claude/Codex/AGY) where L2 text injection must be blocked.
pub fn detect_blocking_startup_prompt(agent: AgentKind, text: &str) -> Option<&'static str> {
    if agent == AgentKind::Shell {
        return None;
    }
    let prep = PreparedPromptInput::new(text)?;
    if let Some(hit) = detect_folder_trust_prepared(agent, &prep) {
        return Some(hit);
    }
    if let Some(hit) = detect_codex_update_prepared(agent, &prep) {
        return Some(hit);
    }
    if let Some(hit) = detect_auth_login_prepared(agent, &prep) {
        return Some(hit);
    }
    let clean = strip_ansi_escapes_cow(text);
    let clean_non_empty: Vec<&str> = clean
        .lines()
        .map(|l| unbox_line(l).trim())
        .filter(|l| !l.is_empty())
        .collect();
    let dialog = parse_interactive_dialog(&clean_non_empty)?;
    if is_permission_dialog(&dialog) {
        return Some(permission_prompt_reason(agent));
    }
    let active_writein = dialog_has_active_question_writein(&dialog);
    if (dialog.option_count >= 2 && dialog.has_cursor_or_checkbox) || active_writein {
        Some(question_prompt_reason(agent))
    } else {
        None
    }
}

pub(crate) fn is_agy_empty_mode_placeholder(text: &str) -> bool {
    let lower = text.trim().to_ascii_lowercase();
    lower.contains("(shift+tab to cycle)")
        && (lower.starts_with("auto mode:")
            || lower.starts_with("plan mode:")
            || lower.starts_with("default mode:"))
}

/// Strip an idle prompt prefix from the cursor line and report whether the remaining input
/// area is blank. `None` = the line does not look like this agent's idle prompt.
fn input_area_is_empty(
    agent: AgentKind,
    pane: &PaneInfo,
    line: &str,
    prompts: &[String],
) -> Option<bool> {
    if detect_blocking_startup_prompt(agent, line).is_some() {
        return Some(false);
    }
    let is_filler =
        |c: char| c.is_whitespace() || c == '\u{a0}' || c == '│' || c == '┃' || c == '║';
    for p in prompts {
        // capture-pane trims trailing blanks, so an idle "> " comes back as ">".
        let rest = if let Some(r) = line.strip_prefix(p.as_str()) {
            r
        } else if line.trim_end() == p.trim_end() && !p.trim().is_empty() {
            ""
        } else {
            continue;
        };
        if agent == AgentKind::Agy && pane.cursor_x <= 4 && is_agy_empty_mode_placeholder(rest) {
            return Some(true);
        }
        if agent == AgentKind::Codex
            && rest.trim() == "Ask Codex to do anything"
            && pane.cursor_x <= 4
        {
            return Some(true);
        }
        if agent == AgentKind::Claude && pane.cursor_x <= 4 {
            let trimmed = rest.trim_start();
            if trimmed.starts_with("Try \"") || trimmed.starts_with("Try '") {
                return Some(true);
            }
        }
        return Some(rest.chars().all(is_filler));
    }
    None
}

/// Compute the settle pause between bracketed paste and Enter (`C-m`), scaling up
/// modestly for multi-line or long payloads so TUI paste-burst detectors (Claude
/// `isPasting`, Codex `PasteBurst`, AGY Ink paste handler) finish settling before
/// submit arrives.
pub fn adaptive_paste_settle_ms(base_ms: u64, text: &str) -> u64 {
    if base_ms == 0 {
        return 0;
    }
    let chars = text.chars().count() as u64;
    let effective_units = chars.max((text.len() as u64) / 2);
    let newlines = text.bytes().filter(|&b| b == b'\n').count() as u64;
    let mut extra = 0u64;
    if newlines > 0 {
        extra += 150 + newlines.saturating_sub(1).min(10) * 20;
    }
    if effective_units > 120 {
        extra += (effective_units - 120).div_ceil(160).min(6) * 55;
    }
    let cap = base_ms.max(900);
    base_ms.saturating_add(extra).min(cap)
}

/// True when `line` is a horizontal TUI divider rule (e.g. `──────` bordering an input box).
fn is_tui_divider_line(line: &str) -> bool {
    let t = line.trim();
    t.chars().count() >= 4
        && t.chars().all(|c| {
            matches!(
                c,
                '─' | '━'
                    | '═'
                    | '-'
                    | '_'
                    | '┌'
                    | '┐'
                    | '└'
                    | '┘'
                    | '╭'
                    | '╮'
                    | '╰'
                    | '╯'
                    | '├'
                    | '┤'
                    | '┬'
                    | '┴'
                    | '┼'
            )
        })
}

/// True when `line` starts with a recognized prompt marker for `agent`.
fn line_starts_with_agent_prompt(agent: AgentKind, raw: &str) -> bool {
    let prefixes: &[&str] = match agent {
        AgentKind::Claude => &["❯\u{a0}", "❯ ", "❯", "> ", "│ > "],
        AgentKind::Codex => &["› ", "›"],
        AgentKind::Agy => &["> ", ">"],
        AgentKind::Dsh => &["❯\u{a0}", "❯ ", "❯", "> "],
        AgentKind::Shell => return false,
    };
    let line = raw.trim_start_matches(['│', '┃', '║', ' ']);
    prefixes
        .iter()
        .any(|p| line.starts_with(p) || (line.trim_end() == p.trim_end() && !p.trim().is_empty()))
}

fn is_tui_footer_hint(lower: &str, trimmed: &str) -> bool {
    lower.starts_with("? for shortcuts")
        || trimmed.starts_with("● Swarm(")
        || lower.contains("context left")
        || lower.contains("esc to interrupt")
        || lower.contains("esc to cancel")
        || lower.contains("esc / ctrl+c to cancel")
        || lower.contains("ctrl+c to cancel")
        || lower.contains("ctrl+c to interrupt")
        || lower.contains("shift+tab")
        || lower.ends_with(" · /tasks")
}

/// True when `trimmed` is a post-submit DSH terminal bridge status, spinner, tool, or stream line
/// (`⠋ Thinking…`, `[thought]`, `●`, `⎿`, `[dsh]`, `[permission]`, etc.) rather than user draft text.
fn is_dsh_non_prompt_output_line(trimmed: &str) -> bool {
    if trimmed.is_empty() {
        return false;
    }
    if trimmed
        .chars()
        .next()
        .is_some_and(|c| ('\u{2801}'..='\u{28FF}').contains(&c))
    {
        return true;
    }
    trimmed.starts_with("[thought]")
        || trimmed.starts_with("[deepseek-harness]")
        || trimmed.starts_with("[dsh]")
        || trimmed.starts_with("[error]")
        || trimmed.starts_with("[permission]")
        || trimmed == "Permission"
        || trimmed.starts_with("Requesting permission for:")
        || trimmed.starts_with("(press Ctrl+C")
        || trimmed.starts_with("^C [cancelling")
        || trimmed.starts_with("Esc [cancelling")
        || trimmed.starts_with('●')
        || trimmed.starts_with('•')
        || trimmed.starts_with('⎿')
}

/// Strip the leading TUI prompt marker from the first line of an extracted input box and
/// collapse whitespace so pasted user text can be compared accurately against it.
fn strip_prompt_prefix_body(agent: AgentKind, box_text: &str) -> String {
    let prefixes: &[&str] = match agent {
        AgentKind::Claude => &["❯\u{a0}", "❯ ", "❯", "> "],
        AgentKind::Codex => &["› ", "›"],
        AgentKind::Agy => &["> ", ">"],
        AgentKind::Dsh => &["❯\u{a0}", "❯ ", "❯", "> "],
        AgentKind::Shell => return String::new(),
    };
    let mut parts: Vec<String> = Vec::new();
    for (idx, raw) in box_text.lines().enumerate() {
        let stripped_frame = raw.trim_start_matches(['│', '┃', '║', ' ']);
        let body = if idx == 0 {
            let mut matched = stripped_frame;
            for p in prefixes {
                if let Some(rest) = stripped_frame.strip_prefix(p) {
                    matched = rest;
                    break;
                }
            }
            matched
        } else {
            stripped_frame
        };
        let cleaned = body.trim_end_matches(['│', '┃', '║']).trim();
        if !cleaned.is_empty() {
            parts.push(cleaned.to_string());
        }
    }
    parts
        .join(" ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Extract the active TUI input-box lines containing `cursor_y` from a visible screen capture.
/// Returns `None` if `cursor_y` does not sit inside an active agent prompt box (e.g. during
/// streaming/spinner output or in a non-TUI shell), preventing false-positive duplicate Enters.
fn extract_active_input_box_at_cursor(
    agent: AgentKind,
    screen: &str,
    cursor_y: u32,
) -> Option<String> {
    if agent == AgentKind::Shell {
        return None;
    }
    let lines: Vec<&str> = screen.lines().collect();
    if lines.is_empty() {
        return None;
    }
    if agent == AgentKind::Dsh && (cursor_y as usize) >= lines.len() {
        // Cooked-mode DSH cursor advanced onto a trailing blank row below all non-empty lines
        // (e.g. immediately after Enter scrolled the submitted `❯ <prompt>` up by 1 row).
        // Never clamp `cursor_y` back up onto the already-submitted echoed prompt line!
        return None;
    }
    let cy = (cursor_y as usize).min(lines.len().saturating_sub(1));
    if agent == AgentKind::Dsh {
        let cur = lines[cy].trim();
        // Cooked/raw-bridge DSH has no horizontal TUI dividers: once Enter is accepted, the cursor
        // moves onto a blank line, ephemeral Braille spinner (`⠋ Thinking… (Esc / Ctrl+C to cancel)`),
        // or streaming output (`[thought]`, `● tool`, `⎿ result`, etc.) while the submitted
        // `❯ <prompt>` remains echoed directly above. Never walk past a blank/output line!
        if cur.is_empty() || is_dsh_non_prompt_output_line(cur) {
            return None;
        }
    }
    // Walk up from cursor_y (up to 24 lines for multi-line pastes) without crossing a TUI rule.
    let min_up = cy.saturating_sub(24);
    let mut prompt_idx: Option<usize> = None;
    for i in (min_up..=cy).rev() {
        let line = lines[i];
        if is_tui_divider_line(line) {
            break;
        }
        let trimmed = line.trim();
        if agent == AgentKind::Dsh {
            if i < cy && trimmed.is_empty() {
                break;
            }
            if is_dsh_non_prompt_output_line(trimmed) {
                return None;
            }
        }
        let lower = trimmed.to_ascii_lowercase();
        if is_tui_footer_hint(&lower, trimmed) {
            return None;
        }
        if line_starts_with_agent_prompt(agent, line) {
            prompt_idx = Some(i);
            break;
        }
    }
    let start = prompt_idx?;
    let max_down = (cy + 3).min(lines.len().saturating_sub(1));
    let mut box_lines = Vec::new();
    for &raw in &lines[start..=max_down] {
        if is_tui_divider_line(raw) {
            break;
        }
        let trimmed = raw.trim();
        let lower = trimmed.to_ascii_lowercase();
        if !box_lines.is_empty() && is_tui_footer_hint(&lower, trimmed) {
            break;
        }
        box_lines.push(raw);
    }
    Some(box_lines.join("\n"))
}

/// Locate the framed TUI input box near the bottom of `screen` independently of `cursor_y`.
/// Requires at least one horizontal divider rule framing the prompt line so historical
/// transcript lines starting with `>` are never mistaken for the live input box.
fn extract_prompt_box_from_screen(agent: AgentKind, screen: &str) -> Option<String> {
    if agent == AgentKind::Shell || screen.trim().is_empty() {
        return None;
    }
    let lines: Vec<&str> = screen.lines().collect();
    if lines.is_empty() {
        return None;
    }
    let start_scan = lines.len().saturating_sub(28);
    let mut found_idx: Option<usize> = None;
    for i in (start_scan..lines.len()).rev() {
        if !line_starts_with_agent_prompt(agent, lines[i]) {
            continue;
        }
        let has_top_divider = (i.saturating_sub(2)..i).any(|k| is_tui_divider_line(lines[k]));
        let end_probe = (i + 18).min(lines.len());
        let has_bottom_divider = ((i + 1)..end_probe).any(|k| is_tui_divider_line(lines[k]));
        if has_top_divider || has_bottom_divider {
            found_idx = Some(i);
            break;
        }
    }
    let start = found_idx?;
    let mut box_lines = Vec::new();
    let max_end = (start + 24).min(lines.len());
    for &raw in &lines[start..max_end] {
        if is_tui_divider_line(raw) {
            break;
        }
        let trimmed = raw.trim();
        let lower = trimmed.to_ascii_lowercase();
        if !box_lines.is_empty() && is_tui_footer_hint(&lower, trimmed) {
            break;
        }
        box_lines.push(raw);
    }
    (!box_lines.is_empty()).then(|| box_lines.join("\n"))
}

fn screen_shows_active_turn_busy(screen: &str) -> bool {
    screen
        .lines()
        .rev()
        .filter(|l| !l.trim().is_empty())
        .take(12)
        .any(|l| {
            let lower = l.to_ascii_lowercase();
            lower.contains("esc to cancel")
                || lower.contains("esc to interrupt")
                || lower.contains("ctrl+c to interrupt")
                || lower.contains("running command...")
                || lower.contains("thinking...")
        })
}

/// Fallback when Ink/TUI temporarily parks `cursor_y` on a footer or divider line even though
/// the agent is idle with an empty framed input box (`────\n>\n────`).
fn visible_screen_has_clean_idle_prompt(
    agent: AgentKind,
    screen: &str,
    prompts: &[String],
) -> Option<bool> {
    if screen_shows_active_turn_busy(screen) {
        return None;
    }
    let box_text = extract_prompt_box_from_screen(agent, screen)?;
    let first = box_text.lines().next()?;
    let rest_blank = box_text.lines().skip(1).all(|l| l.trim().is_empty());
    let synth_pane = PaneInfo {
        pane_id: starfane_proto::PaneId::new("%0"),
        session_name: String::new(),
        window_id: String::new(),
        window_index: 0,
        pane_index: 0,
        pane_pid: 0,
        current_command: String::new(),
        current_path: String::new(),
        pane_active: true,
        window_active: true,
        session_attached: 0,
        in_mode: false,
        dead: false,
        synchronized: false,
        alternate_on: false,
        cursor_x: 2,
        cursor_y: 0,
        window_name: String::new(),
        session_group: String::new(),
        history_size: 0,
        pane_height: 24,
    };
    match input_area_is_empty(agent, &synth_pane, first, prompts) {
        Some(true) if rest_blank => Some(true),
        Some(_) => Some(false),
        None => None,
    }
}

/// Extract distinctive fragments (down to short CJK/ASCII commands >= 1 char) from `pasted_text`.
fn paste_needles(pasted_text: &str) -> Vec<String> {
    let mut needles = Vec::new();
    let mut push_slice = |s: &str| {
        let collapsed: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
        let chars: Vec<char> = collapsed.chars().collect();
        if !chars.is_empty() {
            let head: String = chars.iter().take(24).collect();
            if !needles.contains(&head) {
                needles.push(head);
            }
            if chars.len() > 24 {
                let tail: String = chars[chars.len().saturating_sub(24)..].iter().collect();
                if !needles.contains(&tail) {
                    needles.push(tail);
                }
            }
        }
    };
    let non_empty: Vec<&str> = pasted_text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if let Some(first) = non_empty.first() {
        push_slice(first);
    }
    if let Some(last) = non_empty.last() {
        push_slice(last);
    }
    needles
}

/// Detect whether `pasted_text` is still sitting unsubmitted in the TUI prompt input box
/// after `submit_enter` (e.g. because `C-m` was absorbed by a TUI paste-burst handler or
/// dropped during a Working UI redraw).
///
/// Conservative by design to avoid false-positive duplicate Enters:
/// - Always `false` for `Shell` or empty captures.
/// - Always `false` if no active prompt box exists or the box is empty.
/// - Compares `post_box` ONLY against `pre_box` (not full `pre_screen` transcript history),
///   preventing swallowed follow-ups that quote/reference prior assistant output from being missed.
pub fn is_paste_stuck_in_prompt(
    agent: AgentKind,
    pre_screen: &str,
    post_screen: &str,
    post_cursor_y: u32,
    pasted_text: &str,
) -> bool {
    if agent == AgentKind::Shell || post_screen.trim().is_empty() {
        return false;
    }
    let Some(post_box) = (if agent == AgentKind::Dsh {
        // DSH bridge (`starfane dsh-session` / `dsh-bridge.mjs`) is a cooked-mode line reader:
        // once submitted, the echoed `❯ <prompt>` line stays in scrollback above the cursor while
        // the active line at `post_cursor_y` is blank or streaming `[thought]`. Falling back to
        // `extract_prompt_box_from_screen` would falsely match the submitted echo above.
        extract_active_input_box_at_cursor(agent, post_screen, post_cursor_y)
    } else {
        extract_active_input_box_at_cursor(agent, post_screen, post_cursor_y)
            .or_else(|| extract_prompt_box_from_screen(agent, post_screen))
    }) else {
        return false;
    };
    let post_first = post_box.lines().next().unwrap_or("");
    let cfg = GateConfig::default();
    if let Some(prompts) = cfg.idle_prompts.get(&agent) {
        let probe_pane = PaneInfo {
            pane_id: starfane_proto::PaneId::new("%0"),
            session_name: String::new(),
            window_id: String::new(),
            window_index: 0,
            pane_index: 0,
            pane_pid: 0,
            current_command: String::new(),
            current_path: String::new(),
            pane_active: true,
            window_active: true,
            session_attached: 0,
            in_mode: false,
            dead: false,
            synchronized: false,
            alternate_on: false,
            cursor_x: 2,
            cursor_y: post_cursor_y,
            window_name: String::new(),
            session_group: String::new(),
            history_size: 0,
            pane_height: 24,
        };
        let rest_blank = post_box.lines().skip(1).all(|l| l.trim().is_empty());
        if rest_blank && input_area_is_empty(agent, &probe_pane, post_first, prompts) == Some(true)
        {
            return false;
        }
    }

    let pre_box = extract_prompt_box_from_screen(agent, pre_screen).unwrap_or_default();
    let post_box_lower = post_box
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase();
    let pre_box_lower = pre_box
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase();

    const PASTE_BADGES_LOWER: &[&str] = &["[pasted text", "[pasted content"];
    for badge in PASTE_BADGES_LOWER {
        if post_box_lower.contains(badge) && !pre_box_lower.contains(badge) {
            return true;
        }
    }

    let post_body = strip_prompt_prefix_body(agent, &post_box);
    if post_body.is_empty() {
        return false;
    }
    let pre_body = strip_prompt_prefix_body(agent, &pre_box);
    let post_body_compact: String = post_body.chars().filter(|c| !c.is_whitespace()).collect();
    let pre_body_compact: String = pre_body.chars().filter(|c| !c.is_whitespace()).collect();

    for needle in paste_needles(pasted_text) {
        if needle.chars().count() < 3 {
            if (post_body == needle || post_body.ends_with(&needle)) && pre_body != post_body {
                return true;
            }
        } else {
            if post_body.contains(&needle) && !pre_body.contains(&needle) {
                return true;
            }
            let needle_compact: String = needle.chars().filter(|c| !c.is_whitespace()).collect();
            if needle_compact.chars().count() >= 4
                && post_body_compact.contains(&needle_compact)
                && !pre_body_compact.contains(&needle_compact)
            {
                return true;
            }
        }
    }
    false
}

/// Pure injection gate (§4). Checks, in order: PaneAlive, NotInMode, NotSynchronized,
/// AgentIdle, UserInactive, InputEmpty. `Ack` is evaluated by the daemon, not here.
/// The seventh gate point (bare slash command) concerns the injected text and is enforced by
/// [`validate_pointer_text`], which `inject_pointer` always runs.
pub fn check_injection_gate(
    pane: &PaneInfo,
    clients: &[ClientInfo],
    state: SessionState,
    agent: AgentKind,
    cursor_line: &str,
    cfg: &GateConfig,
    now_s: u64,
) -> GateReport {
    check_injection_gate_with_screen(pane, clients, state, agent, cursor_line, None, cfg, now_s)
}

/// Variant of [`check_injection_gate`] that also inspects an optional visible-screen capture so
/// folder-trust dialogs (whose cursor may sit on a blank line or footer row) always fail
/// `InputEmpty` with an explicit trust-approval reason.
#[allow(clippy::too_many_arguments)]
pub fn check_injection_gate_with_screen(
    pane: &PaneInfo,
    clients: &[ClientInfo],
    state: SessionState,
    agent: AgentKind,
    cursor_line: &str,
    visible_screen: Option<&str>,
    cfg: &GateConfig,
    now_s: u64,
) -> GateReport {
    check_injection_gate_inner(
        pane,
        clients,
        state,
        agent,
        cursor_line,
        visible_screen,
        cfg,
        now_s,
        false,
    )
}

/// Recovery injection variant of [`check_injection_gate_with_screen`] that permits
/// [`SessionState::Error`] in addition to [`SessionState::Idle`] while still enforcing all
/// 6 tmux/screen checks (`PaneAlive`, `NotInMode`, `NotSynchronized`, `AgentIdle`,
/// `UserInactive`, `InputEmpty`).
#[allow(clippy::too_many_arguments)]
pub fn check_recovery_injection_gate_with_screen(
    pane: &PaneInfo,
    clients: &[ClientInfo],
    state: SessionState,
    agent: AgentKind,
    cursor_line: &str,
    visible_screen: Option<&str>,
    cfg: &GateConfig,
    now_s: u64,
) -> GateReport {
    check_injection_gate_inner(
        pane,
        clients,
        state,
        agent,
        cursor_line,
        visible_screen,
        cfg,
        now_s,
        true,
    )
}

#[allow(clippy::too_many_arguments)]
fn check_injection_gate_inner(
    pane: &PaneInfo,
    clients: &[ClientInfo],
    state: SessionState,
    agent: AgentKind,
    cursor_line: &str,
    visible_screen: Option<&str>,
    cfg: &GateConfig,
    now_s: u64,
    allow_error_state: bool,
) -> GateReport {
    let mut notes: Vec<String> = Vec::new();

    let alive = !pane.dead;
    let not_in_mode = !pane.in_mode;
    let not_sync = !pane.synchronized;
    let idle = state == SessionState::Idle || (allow_error_state && state == SessionState::Error);
    if !idle {
        if allow_error_state {
            notes.push(format!("agent state is {state:?}, not Idle/Error"));
        } else {
            notes.push(format!("agent state is {state:?}, not Idle"));
        }
    }

    let user_inactive = if !pane.pane_active && !pane.synchronized {
        // Typing/scrolling in another split pane of the same tmux window must not block
        // non-synchronized PTY injection into an idle sibling pane.
        true
    } else {
        match newest_activity_for_pane(clients, pane) {
            Some(act) => {
                let quiet = idle_for(now_s, act);
                if quiet <= cfg.user_inactive_secs {
                    notes.push(format!(
                        "client active {quiet}s ago (need > {}s)",
                        cfg.user_inactive_secs
                    ));
                }
                quiet > cfg.user_inactive_secs
            }
            None => true,
        }
    };

    let modal_block = visible_screen
        .and_then(|screen| detect_blocking_startup_prompt(agent, screen))
        .or_else(|| detect_blocking_startup_prompt(agent, cursor_line));

    let input_empty = if let Some(reason) = modal_block {
        notes.push(reason.to_string());
        false
    } else {
        match cfg.idle_prompts.get(&agent) {
            Some(prompts) => match input_area_is_empty(agent, pane, cursor_line, prompts) {
                Some(empty) => {
                    if !empty {
                        notes.push("input box holds a draft".to_string());
                    }
                    empty
                }
                None => match visible_screen
                    .and_then(|screen| visible_screen_has_clean_idle_prompt(agent, screen, prompts))
                {
                    Some(true) => true,
                    Some(false) => {
                        notes.push("input box holds a draft".to_string());
                        false
                    }
                    None => {
                        notes.push("cursor line is not a recognised idle prompt".to_string());
                        false
                    }
                },
            },
            None => {
                notes.push(format!("no idle prompts configured for {agent}"));
                false
            }
        }
    };

    let checks = vec![
        (GateCheck::PaneAlive, alive),
        (GateCheck::NotInMode, not_in_mode),
        (GateCheck::NotSynchronized, not_sync),
        (GateCheck::AgentIdle, idle),
        (GateCheck::UserInactive, user_inactive),
        (GateCheck::InputEmpty, input_empty),
    ];
    for (c, ok) in &checks {
        if !ok
            && !matches!(
                c,
                GateCheck::AgentIdle | GateCheck::UserInactive | GateCheck::InputEmpty
            )
        {
            notes.push(format!("{c:?} failed"));
        }
    }
    let detail = if notes.is_empty() {
        None
    } else {
        Some(notes.join("; "))
    };
    GateReport::from_checks(checks, detail)
}

/// Relaxed gate for explicit interactive sends from the Web UI: enforces ONLY the 3 hard
/// tmux safety checks (`PaneAlive`, `NotInMode`, `NotSynchronized`) and skips `AgentIdle`,
/// `UserInactive`, and `InputEmpty`.
pub fn check_interactive_gate(pane: &PaneInfo) -> GateReport {
    let alive = !pane.dead;
    let not_in_mode = !pane.in_mode;
    let not_sync = !pane.synchronized;
    let checks = vec![
        (GateCheck::PaneAlive, alive),
        (GateCheck::NotInMode, not_in_mode),
        (GateCheck::NotSynchronized, not_sync),
    ];
    let mut notes = Vec::new();
    if !alive {
        notes.push("pane is dead".to_string());
    }
    if !not_in_mode {
        notes.push("pane is in copy-mode".to_string());
    }
    if !not_sync {
        notes.push("window has synchronize-panes enabled".to_string());
    }
    let detail = if notes.is_empty() {
        None
    } else {
        Some(notes.join("; "))
    };
    GateReport::from_checks(checks, detail)
}

/// True when `text` is a slash command with no argument (e.g. `/swarm`, `/help `).
/// Injecting a bare slash command would open a TUI picker / run it without a task.
pub fn is_bare_slash_command(text: &str) -> bool {
    let t = text.trim();
    t.starts_with('/') && !t.contains(char::is_whitespace)
}

/// Validate pointer text for `inject_pointer`: non-empty, single line, no control characters
/// (an embedded ESC could terminate the bracketed paste early), within `max_pointer_len`,
/// and not a bare slash command.
pub fn validate_pointer_text(text: &str, cfg: &GateConfig) -> Result<(), TmuxError> {
    let bad = |m: String| Err(TmuxError::InvalidText(m));
    if text.trim().is_empty() {
        return bad("text is empty".into());
    }
    if text.contains(['\n', '\r']) {
        return bad("text must be a single line".into());
    }
    if text.chars().any(char::is_control) {
        return bad("text contains control characters".into());
    }
    let n = text.chars().count();
    if n > cfg.max_pointer_len {
        return bad(format!("text is {n} chars, max is {}", cfg.max_pointer_len));
    }
    if is_bare_slash_command(text) {
        return bad("bare slash command without arguments".into());
    }
    Ok(())
}

/// Validate explicit interactive user input before bracketed-paste injection: non-empty,
/// no dangerous control chars (like ESC that can break bracketed paste), capped at 4000 chars.
pub fn validate_interactive_text(text: &str) -> Result<(), TmuxError> {
    let bad = |m: String| Err(TmuxError::InvalidText(m));
    if text.trim().is_empty() {
        return bad("text is empty".into());
    }
    if text
        .chars()
        .any(|c| c.is_control() && c != '\n' && c != '\t')
    {
        return bad("text contains control characters".into());
    }
    let n = text.chars().count();
    if n > 4000 {
        return bad(format!("text is {n} chars, max interactive length is 4000"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use starfane_proto::PaneId;

    fn sample_pane() -> PaneInfo {
        PaneInfo {
            pane_id: PaneId::new("%5"),
            session_name: "prome".into(),
            window_id: "@1".into(),
            window_index: 0,
            pane_index: 0,
            pane_pid: 1000,
            current_command: "2.1.299".into(),
            current_path: "/tmp".into(),
            pane_active: true,
            window_active: true,
            session_attached: 1,
            in_mode: false,
            dead: false,
            synchronized: false,
            alternate_on: false,
            cursor_x: 0,
            cursor_y: 0,
            window_name: "code".into(),
            session_group: String::new(),
            history_size: 0,
            pane_height: 24,
        }
    }

    #[test]
    fn interactive_gate_checks_only_hard_safety_rules() {
        let p = sample_pane();
        let ok = check_interactive_gate(&p);
        assert!(ok.passed);
        assert_eq!(ok.checks.len(), 3);
        assert_eq!(
            ok.checks.iter().map(|(c, _)| *c).collect::<Vec<_>>(),
            vec![
                GateCheck::PaneAlive,
                GateCheck::NotInMode,
                GateCheck::NotSynchronized
            ]
        );

        let mut dead = sample_pane();
        dead.dead = true;
        assert_eq!(
            check_interactive_gate(&dead).failed_checks(),
            vec![GateCheck::PaneAlive]
        );

        let mut in_mode = sample_pane();
        in_mode.in_mode = true;
        assert_eq!(
            check_interactive_gate(&in_mode).failed_checks(),
            vec![GateCheck::NotInMode]
        );

        let mut sync = sample_pane();
        sync.synchronized = true;
        assert_eq!(
            check_interactive_gate(&sync).failed_checks(),
            vec![GateCheck::NotSynchronized]
        );
    }

    #[test]
    fn interactive_text_validation_allows_multiline_and_slash_rejects_esc() {
        assert!(validate_interactive_text("hello\nworld\t1").is_ok());
        assert!(validate_interactive_text("/compact").is_ok());
        assert!(validate_interactive_text("   \n  ").is_err());
        assert!(validate_interactive_text("bad\x1b[201~escape").is_err());
        assert!(validate_interactive_text(&"a".repeat(4001)).is_err());
    }

    #[test]
    fn parses_claude_permission_prompt() {
        let claude_perm = "\
Bash command

  git status --short
  Do you want to proceed?

❯ 1. Yes
  2. Yes, and don't ask again for git status commands in ~/Work/workflow
  3. No

Esc to cancel · Tab to amend
";
        let parsed = parse_interactive_prompt(AgentKind::Claude, claude_perm).unwrap();
        assert_eq!(parsed.kind, InteractivePromptKind::Permission);
        assert_eq!(parsed.header.as_deref(), Some("Bash command"));
        assert_eq!(parsed.title, "Do you want to proceed?");
        assert_eq!(parsed.reason, None);
        assert_eq!(
            parsed.command_preview.as_deref(),
            Some("git status --short")
        );
        assert!(!parsed.multi_select);
        assert!(!parsed.in_write_in_mode);
        assert_eq!(parsed.active_index, 0);
        assert_eq!(parsed.step_current, None);
        assert_eq!(parsed.step_total, None);
        assert!(!parsed.has_prev);
        assert!(!parsed.has_next);
        assert!(parsed.has_amend);
        assert!(!parsed.has_expand);
        assert_eq!(parsed.options.len(), 3);
        assert_eq!(parsed.options[0].number, 1);
        assert_eq!(parsed.options[0].label, "Yes");
        assert!(parsed.options[0].active);
        assert_eq!(
            parsed.options[1].label,
            "Yes, and don't ask again for git status commands in ~/Work/workflow"
        );
        assert!(!parsed.options[1].active);
        assert_eq!(parsed.options[2].label, "No");
    }

    #[test]
    fn parses_agy_permission_prompt_with_reason_command_amend_and_expand() {
        let agy_perm = "\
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
        let parsed = parse_interactive_prompt(AgentKind::Agy, agy_perm).unwrap();
        assert_eq!(parsed.kind, InteractivePromptKind::Permission);
        assert_eq!(parsed.header.as_deref(), Some("Command"));
        assert_eq!(parsed.title, "Run this command?");
        assert_eq!(
            parsed.reason.as_deref(),
            Some("Check the starfane API health and sessions endpoint cleanly without shell injection errors.")
        );
        assert_eq!(
            parsed.command_preview.as_deref(),
            Some("curl -s http://127.0.0.1:7878/api/sessions | python3 -c \"import sys, json; print(len(json.load(sys.stdin)))\"")
        );
        assert!(parsed.has_amend);
        assert!(parsed.has_expand);
        assert_eq!(parsed.active_index, 0);
        assert_eq!(parsed.options.len(), 4);
        assert_eq!(parsed.options[0].label, "Yes, run command");
        assert!(parsed.options[0].active);
        assert_eq!(parsed.options[3].label, "No, cancel");

        // JSON serialization uses snake_case enum tags cleanly.
        let json = serde_json::to_value(&parsed).unwrap();
        assert_eq!(json["kind"], "permission");
        let roundtrip: ParsedInteractivePrompt = serde_json::from_value(json).unwrap();
        assert_eq!(roundtrip, parsed);
    }

    #[test]
    fn parses_codex_single_choice_and_multi_select_prompts() {
        let codex_single = "\
Question 1/3
Where should we run integration tests?

› 1. Docker Compose (Recommended)
     Spin up full stack in containers
  2. Local native binaries
  3. None of the above

tab or esc to add notes · enter to submit
gpt-5.4 high · 88% context left · ~/Work/workflow
";
        let single = parse_interactive_prompt(AgentKind::Codex, codex_single).unwrap();
        assert_eq!(single.kind, InteractivePromptKind::Question);
        assert_eq!(single.header, None);
        assert_eq!(single.title, "Where should we run integration tests?");
        assert!(!single.multi_select);
        assert!(!single.in_write_in_mode);
        assert_eq!(single.active_index, 0);
        assert_eq!(single.step_current, Some(1));
        assert_eq!(single.step_total, Some(3));
        assert_eq!(single.options.len(), 3);
        assert_eq!(single.options[0].label, "Docker Compose");
        assert_eq!(
            single.options[0].description.as_deref(),
            Some("Spin up full stack in containers")
        );
        assert!(single.options[0].recommended);
        assert!(single.options[0].active);
        assert!(!single.options[0].checked);
        assert!(!single.options[0].is_write_in);
        assert_eq!(single.options[2].label, "None of the above");
        assert!(single.options[2].is_write_in);
        assert_eq!(single.options[2].write_in_trigger, WriteInTrigger::Tab);

        let codex_multi = "\
Select target platforms (推荐):
  1. [x] macOS arm64 (推荐)
› 2. [✓] Linux x86_64
  3. [✔] Linux arm64
  4. [X] FreeBSD
  5. ☑ Windows
  6. [ ] Something else

Space to toggle · ↑/↓ to navigate · Enter to confirm · Esc to cancel
";
        let multi = parse_interactive_prompt(AgentKind::Codex, codex_multi).unwrap();
        assert_eq!(multi.kind, InteractivePromptKind::Question);
        assert!(multi.multi_select);
        assert_eq!(multi.active_index, 1);
        assert_eq!(multi.options.len(), 6);
        assert!(multi.options[0].checked);
        assert!(multi.options[0].recommended);
        assert_eq!(multi.options[0].label, "macOS arm64");
        assert!(multi.options[1].active);
        assert!(multi.options[1].checked);
        assert!(multi.options[2].checked);
        assert!(multi.options[3].checked);
        assert!(multi.options[4].checked);
        assert!(!multi.options[5].checked);
        assert!(multi.options[5].is_write_in);
        assert_eq!(multi.options[5].write_in_trigger, WriteInTrigger::Enter);
    }

    #[test]
    fn parses_multistep_question_and_writein_variants() {
        let step_2_of_3 = "\
Question
────────────────────────────────────────────────────────────────────────────────

Question 2/3: Which release profile should CI build?

  1. Debug
> 2. Release Fast (Recommended)
     Parallel codegen without thin LTO
  3. Custom

  ↑/↓ Navigate · ← Prev · → Next · enter Submit · esc Skip
";
        let parsed = parse_interactive_prompt(AgentKind::Agy, step_2_of_3).unwrap();
        assert_eq!(parsed.kind, InteractivePromptKind::Question);
        assert_eq!(parsed.title, "Which release profile should CI build?");
        assert_eq!(parsed.step_current, Some(2));
        assert_eq!(parsed.step_total, Some(3));
        assert_eq!(parsed.active_index, 1);
        assert!(parsed.has_prev);
        assert!(parsed.has_next);
        assert!(!parsed.has_amend);
        assert!(!parsed.has_expand);
        assert_eq!(parsed.options[1].label, "Release Fast");
        assert_eq!(
            parsed.options[1].description.as_deref(),
            Some("Parallel codegen without thin LTO")
        );
        assert!(parsed.options[1].recommended);
        assert!(parsed.options[1].active);
        assert!(parsed.options[2].is_write_in);
        assert_eq!(parsed.options[2].write_in_trigger, WriteInTrigger::Enter);

        let claude_writein_opt = "\
\x1b[1mPick a framework\x1b[0m

❯ 1. Axum (Recommended)
     Ergonomic async web framework
  2. Other
  3. Type something.
  4. 自定义
  5. 输入其他

Enter to select · ↑/↓ to navigate · Esc to cancel
";
        let cl = parse_interactive_prompt(AgentKind::Claude, claude_writein_opt).unwrap();
        assert!(cl.options[1].is_write_in);
        assert_eq!(cl.options[1].write_in_trigger, WriteInTrigger::Enter);
        assert!(cl.options[2].is_write_in);
        assert_eq!(cl.options[2].write_in_trigger, WriteInTrigger::Direct);
        assert!(cl.options[3].is_write_in);
        assert!(cl.options[4].is_write_in);

        let agy_active_writein = "\
Question 1/4: 希望支持哪些传输方式？

Write-in:
> 优先 Wi-Fi + USB 备份

  enter Submit · esc Back
";
        let wi = parse_interactive_prompt(AgentKind::Agy, agy_active_writein).unwrap();
        assert_eq!(wi.kind, InteractivePromptKind::Question);
        assert!(wi.in_write_in_mode);
        assert!(wi.options.is_empty());
        assert_eq!(wi.step_current, Some(1));
        assert_eq!(wi.step_total, Some(4));
        assert_eq!(wi.title, "希望支持哪些传输方式？");

        // Negative guards: Shell, trust modal, normal composer chrome.
        assert_eq!(
            parse_interactive_prompt(AgentKind::Shell, step_2_of_3),
            None
        );
        assert_eq!(
            parse_interactive_prompt(
                AgentKind::Claude,
                "Do you trust the files in this folder?\n❯ 1. Yes, proceed\n  2. No, exit\nEnter to confirm · Esc to cancel\n"
            ),
            None
        );
    }

    #[test]
    fn recovery_injection_gate_accepts_error_state_and_enforces_safety_checks() {
        let cfg = GateConfig::default();
        let pane = PaneInfo {
            pane_id: starfane_proto::PaneId::new("%41"),
            session_name: "work".into(),
            window_id: "@1".into(),
            window_index: 0,
            pane_index: 0,
            pane_pid: 123,
            current_command: "agy".into(),
            current_path: "/tmp".into(),
            pane_active: true,
            window_active: true,
            session_attached: 1,
            in_mode: false,
            dead: false,
            synchronized: false,
            alternate_on: false,
            cursor_x: 2,
            cursor_y: 10,
            window_name: "w".into(),
            session_group: String::new(),
            history_size: 100,
            pane_height: 24,
        };
        let old_client = [ClientInfo {
            tty: "/dev/ttys001".into(),
            session_name: "work".into(),
            activity_s: 100,
            flags: String::new(),
            session_group: String::new(),
            window_id: "@1".into(),
        }];
        let active_client = [ClientInfo {
            tty: "/dev/ttys001".into(),
            session_name: "work".into(),
            activity_s: 195,
            flags: String::new(),
            session_group: String::new(),
            window_id: "@1".into(),
        }];

        // Normal gate rejects SessionState::Error; recovery gate accepts it when safe.
        assert!(
            !check_injection_gate_with_screen(
                &pane,
                &old_client,
                SessionState::Error,
                AgentKind::Agy,
                "> ",
                None,
                &cfg,
                200
            )
            .passed
        );
        assert!(
            check_recovery_injection_gate_with_screen(
                &pane,
                &old_client,
                SessionState::Error,
                AgentKind::Agy,
                "> ",
                None,
                &cfg,
                200
            )
            .passed
        );

        // Active human user fails UserInactive.
        let g_active = check_recovery_injection_gate_with_screen(
            &pane,
            &active_client,
            SessionState::Error,
            AgentKind::Agy,
            "> ",
            None,
            &cfg,
            200,
        );
        assert!(!g_active.passed);
        assert_eq!(g_active.failed_checks(), vec![GateCheck::UserInactive]);

        // User draft fails InputEmpty.
        let g_draft = check_recovery_injection_gate_with_screen(
            &pane,
            &old_client,
            SessionState::Error,
            AgentKind::Agy,
            "> fix something",
            None,
            &cfg,
            200,
        );
        assert!(!g_draft.passed);
        assert_eq!(g_draft.failed_checks(), vec![GateCheck::InputEmpty]);

        // copy-mode fails NotInMode; synchronized fails NotSynchronized.
        let copy_pane = PaneInfo {
            in_mode: true,
            ..pane.clone()
        };
        assert_eq!(
            check_recovery_injection_gate_with_screen(
                &copy_pane,
                &old_client,
                SessionState::Error,
                AgentKind::Agy,
                "> ",
                None,
                &cfg,
                200
            )
            .failed_checks(),
            vec![GateCheck::NotInMode]
        );
        let sync_pane = PaneInfo {
            synchronized: true,
            ..pane.clone()
        };
        assert_eq!(
            check_recovery_injection_gate_with_screen(
                &sync_pane,
                &old_client,
                SessionState::Error,
                AgentKind::Agy,
                "> ",
                None,
                &cfg,
                200
            )
            .failed_checks(),
            vec![GateCheck::NotSynchronized]
        );

        // AGY mode placeholder with cursor at start counts as empty InputEmpty.
        assert!(
            check_recovery_injection_gate_with_screen(
                &pane,
                &old_client,
                SessionState::Error,
                AgentKind::Agy,
                "> Auto mode: edits & safe commands auto-approved (shift+tab to cycle)",
                None,
                &cfg,
                200
            )
            .passed
        );

        // Blocking trust prompt fails InputEmpty.
        assert!(
            !check_recovery_injection_gate_with_screen(
                &pane,
                &old_client,
                SessionState::Error,
                AgentKind::Agy,
                "> ",
                Some("Do you trust the contents of this project?\n> Yes, I trust this folder"),
                &cfg,
                200
            )
            .passed
        );
    }

    #[test]
    fn agy_idle_gate_uses_visible_screen_fallback_when_cursor_y_drifts_to_footer_or_divider() {
        let mut pane = sample_pane();
        pane.pane_active = false;
        let cfg = GateConfig::default();

        // 1. Clean framed AGY idle prompt passes even when cursor_line returned footer/divider.
        let clean_agy = "\
已完成审查。\n\
────────────────────────────────────────\n\
>\n\
────────────────────────────────────────\n\
  ● Swarm(Test) Done · alt+s board\n\
────────────────────────────────────────\n\
? for shortcuts    auto · Gemini 4 Neon · high";
        let ok_footer = check_injection_gate_with_screen(
            &pane,
            &[],
            SessionState::Idle,
            AgentKind::Agy,
            "? for shortcuts    auto · Gemini 4 Neon · high",
            Some(clean_agy),
            &cfg,
            200,
        );
        assert!(ok_footer.passed, "expected fallback pass: {ok_footer:?}");

        let ok_divider = check_injection_gate_with_screen(
            &pane,
            &[],
            SessionState::Idle,
            AgentKind::Agy,
            "────────────────────────────────────────",
            Some(clean_agy),
            &cfg,
            200,
        );
        assert!(ok_divider.passed, "expected divider fallback pass");

        // 2. If the framed input box holds a draft, fallback blocks with InputEmpty.
        let draft_agy = "\
────────────────────────────────────────\n\
> unfinished draft here\n\
────────────────────────────────────────\n\
? for shortcuts";
        let g_draft = check_injection_gate_with_screen(
            &pane,
            &[],
            SessionState::Idle,
            AgentKind::Agy,
            "? for shortcuts",
            Some(draft_agy),
            &cfg,
            200,
        );
        assert!(!g_draft.passed);
        assert_eq!(g_draft.failed_checks(), vec![GateCheck::InputEmpty]);

        // 3. If screen shows active working indicator (`esc to cancel`), fallback refuses.
        let busy_agy = "\
────────────────────────────────────────\n\
>\n\
────────────────────────────────────────\n\
esc to cancel    auto · Gemini 4 Neon · high";
        let g_busy = check_injection_gate_with_screen(
            &pane,
            &[],
            SessionState::Idle,
            AgentKind::Agy,
            "esc to cancel",
            Some(busy_agy),
            &cfg,
            200,
        );
        assert!(!g_busy.passed);
        assert_eq!(g_busy.failed_checks(), vec![GateCheck::InputEmpty]);
    }

    #[test]
    fn stuck_in_prompt_detects_short_cjk_and_quoted_output_and_working_footer_and_tall_paste() {
        let pre_busy = "\
之前说过：可以先别改。\n\
Running command...\n\
────────────────────────────────────────\n\
>\n\
────────────────────────────────────────\n\
esc to cancel    auto · Gemini 4 Neon · high";

        // 1. Short (<6 chars) CJK follow-up stuck while working + cursor parked on esc footer.
        let post_short = "\
之前说过：可以先别改。\n\
Running command...\n\
────────────────────────────────────────\n\
> 继续\n\
────────────────────────────────────────\n\
esc to cancel    auto · Gemini 4 Neon · high";
        assert!(is_paste_stuck_in_prompt(
            AgentKind::Agy,
            pre_busy,
            post_short,
            5,
            "继续"
        ));

        // 2. Quoted text that already existed in pre_screen transcript output (not pre_box)
        // must STILL be detected as stuck inside post_box.
        let post_quoted = "\
之前说过：可以先别改。\n\
Running command...\n\
────────────────────────────────────────\n\
> 可以先别改。\n\
────────────────────────────────────────\n\
esc to cancel    auto · Gemini 4 Neon · high";
        assert!(is_paste_stuck_in_prompt(
            AgentKind::Agy,
            pre_busy,
            post_quoted,
            3,
            "可以先别改。"
        ));

        // 3. Multi-line >10 line paste with cursor on bottom line inside input box.
        let mut tall_lines = vec![
            "Running command...".to_string(),
            "────────────────────────────────────────".to_string(),
            "> 第1行".to_string(),
        ];
        for i in 2..=12 {
            tall_lines.push(format!("第{i}行"));
        }
        tall_lines.push("────────────────────────────────────────".to_string());
        tall_lines.push("esc to cancel".to_string());
        let tall_screen = tall_lines.join("\n");
        let tall_payload = (1..=12)
            .map(|i| format!("第{i}行"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(is_paste_stuck_in_prompt(
            AgentKind::Agy,
            pre_busy,
            &tall_screen,
            13,
            &tall_payload
        ));

        // 4. Submitted cleanly while still working (input box now empty) -> NOT stuck.
        assert!(!is_paste_stuck_in_prompt(
            AgentKind::Agy,
            pre_busy,
            pre_busy,
            3,
            "继续"
        ));
    }

    #[test]
    fn control_mode_client_never_triggers_user_watching_or_blocks_gate() {
        let mut pane = sample_pane();
        pane.session_name = "Baai".to_string();
        pane.window_id = "@0".to_string();
        pane.session_attached = 1;
        pane.window_active = true;
        pane.pane_active = true;

        let cm_client = crate::model::parse_client_line(
            "\tBaai\t1000\tattached,focused,control-mode,ignore-size,pause-after=2,UTF-8\t\t@0",
        )
        .unwrap();
        assert!(cm_client.is_control_mode());
        assert!(cm_client.tty.is_empty());

        // Control-mode watcher alone must NOT mark the pane as watched or fail UserInactive.
        assert!(!is_user_watching(
            &pane,
            std::slice::from_ref(&cm_client),
            1001,
            15
        ));
        let g = check_injection_gate(
            &pane,
            std::slice::from_ref(&cm_client),
            SessionState::Idle,
            AgentKind::Agy,
            "> ",
            &GateConfig::default(),
            1001,
        );
        assert!(g.passed, "control-mode client should not block gate: {g:?}");

        // Adding a real interactive client on the same window MUST still be detected.
        let human =
            crate::model::parse_client_line("/dev/ttys001\tBaai\t1000\tattached,focused\t\t@0")
                .unwrap();
        assert!(!human.is_control_mode());
        assert!(is_user_watching(&pane, &[cm_client, human], 1001, 15));
    }
}
